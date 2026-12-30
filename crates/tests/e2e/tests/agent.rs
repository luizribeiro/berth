//! The agent of the NixOS guest image, spoken to as the host's proxy does.
//!
//! fixtures: roost-guest-image
#![allow(clippy::unwrap_used)]

use std::{
    fs::File,
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

use roost_api::{AgentState, StopReason, Vm};
use roost_e2e::{Instance, InstanceOptions, bundle, fixture};
use roost_types::{
    ExecRequest, GuestActivity, GuestMetadata, GuestReport, Incarnation, MiB, PtySize,
    StreamControl, UnixMillis, VmId,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    process::{Child, Command},
    time::{Instant, sleep, timeout},
};

const CONTROL_PORT: u32 = 1000;
const STREAM_PORT: u32 = 1001;
/// Only the agent hears it, and says it on each connection to the host's API.
const API_KEY: [u8; 32] = [7; 32];
const STDIN: u8 = 0;
const STDOUT: u8 = 1;
const STDERR: u8 = 2;
const JSON: u8 = 3;

/// For anything that a busy machine may take its time for.
const PATIENCE: Duration = Duration::from_secs(240);

const CPUS: u16 = 2;
const MEMORY: MiB = MiB(1024);
const DISK_GIB: u64 = 6;
const DISK_SERIAL: &str = "roost-root";
const SMBIOS_UUID: &str = "0190f5fe-7c00-7a00-8000-0123456789ab";
const NOBODY: GuestActivity = GuestActivity {
    logged_in: false,
    inhibited: false,
};

/// A VM without a network card. Dropping it kills its processes.
struct Guest {
    qemu: Child,
    _sidecar: Child,
    root: TempDir,
}

fn new_root() -> TempDir {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let next = NEXT.fetch_add(1, Ordering::Relaxed);
    // Under /tmp for the length of socket paths, and with the names that `just e2e-gc` expects.
    let root = tempfile::Builder::new()
        .prefix(&format!(
            "roost-test-agent{:x}{next:02x}",
            std::process::id()
        ))
        .rand_bytes(0)
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::create_dir(root.path().join("state")).unwrap();
    let owner = root.path().join("state/owner.pid");
    std::fs::write(owner, std::process::id().to_string()).unwrap();
    root
}

/// The path of a program or firmware in the bundle.
fn bundled(name: &str) -> String {
    let bundle = std::fs::read_to_string(bundle()).unwrap();
    let paths = bundle.lines().filter_map(|line| line.split_once(" = "));
    let mut named = paths.filter(|(key, _)| *key == name);
    let (_, path) = named
        .next()
        .unwrap_or_else(|| panic!("no {name} in {bundle}"));
    path.trim_matches('"').into()
}

impl Guest {
    /// Returns once the guest has booted.
    async fn boot() -> Self {
        let root = new_root();
        let file = |name: &str| root.path().join(name).display().to_string();
        let log = |name: &str| File::create(root.path().join(name)).unwrap();

        let image = fixture("roost-guest-image").canonicalize().unwrap();
        let created = Command::new("qemu-img")
            .args(["create", "-q", "-f", "qcow2", "-F", "qcow2", "-b"])
            .arg(image)
            .args([file("disk.qcow2"), format!("{DISK_GIB}G")])
            .status()
            .await
            .unwrap();
        assert!(created.success());
        let mut vars = File::create(root.path().join("vars.fd")).unwrap();
        std::io::copy(&mut File::open(bundled("ovmf-vars")).unwrap(), &mut vars).unwrap();

        let vsock = format!(
            "guest-cid=3,socket={},uds-path={}",
            file("vhost.sock"),
            file("vsock")
        );
        let sidecar = Command::new(bundled("vhost-device-vsock"))
            .args(["--vm", &vsock])
            .stdin(Stdio::null())
            .stdout(log("vsock.log"))
            .stderr(log("vsock.err"))
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        wait_for("the vsock sidecar", async || {
            root.path().join("vhost.sock").exists().then_some(())
        })
        .await;

        let firmware = bundled("ovmf-code");
        let memory = MEMORY.0;
        let qemu = Command::new(bundled("qemu"))
            .args(["-nodefaults", "-no-user-config", "-display", "none"])
            // A test that is killed cannot clean up.
            .args(["-run-with", "exit-with-parent=on"])
            .args(["-machine", "q35,accel=kvm,memory-backend=ram"])
            .args(["-cpu", "host", "-smp", &CPUS.to_string()])
            .args(["-m", &format!("{memory}M"), "-uuid", SMBIOS_UUID])
            .args([
                "-object",
                &format!("memory-backend-memfd,id=ram,size={memory}M,share=on"),
            ])
            .args([
                "-drive",
                &format!("if=pflash,format=raw,readonly=on,file={firmware}"),
            ])
            .args([
                "-drive",
                &format!("if=pflash,format=raw,file={}", file("vars.fd")),
            ])
            .args([
                "-drive",
                &format!("if=none,id=disk,format=qcow2,file={}", file("disk.qcow2")),
            ])
            .args([
                "-device",
                &format!("virtio-blk-pci,drive=disk,serial={DISK_SERIAL}"),
            ])
            .args([
                "-chardev",
                &format!("socket,id=vsock,path={}", file("vhost.sock")),
            ])
            .args(["-device", "vhost-user-vsock-pci,chardev=vsock"])
            .args(["-serial", &format!("file:{}", file("serial.log"))])
            .args([
                "-qmp",
                &format!("unix:{},server=on,wait=off", file("qmp.sock")),
            ])
            .stdin(Stdio::null())
            .stdout(log("qemu.log"))
            .stderr(log("qemu.err"))
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let guest = Self {
            qemu,
            _sidecar: sidecar,
            root,
        };
        guest.control().await.wait_ready().await;
        guest
    }

    fn console(&self) -> String {
        let console = std::fs::read(self.path("serial.log")).unwrap_or_default();
        String::from_utf8_lossy(&console).into()
    }

    /// While a guest goes down, its ports still accept, and nobody answers there.
    async fn wait_for_restart(&self) {
        wait_for("the guest to go down", async || {
            let console = self.console();
            console.contains("reboot: Restarting system").then_some(())
        })
        .await;
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    /// `None` while nothing in the guest listens.
    async fn dial(&self, port: u32) -> Option<Connection> {
        let stream = UnixStream::connect(self.path("vsock")).await.ok()?;
        let mut stream = BufReader::new(stream);
        let connect = format!("CONNECT {port}\n");
        stream.write_all(connect.as_bytes()).await.ok()?;
        let mut answer = String::new();
        let answered = timeout(Duration::from_secs(5), stream.read_line(&mut answer)).await;
        (matches!(answered, Ok(Ok(_))) && answer.starts_with("OK ")).then_some(Connection(stream))
    }

    async fn control(&self) -> Control {
        let (connection, hello) = wait_for("the agent", async || {
            let mut connection = self.dial(CONTROL_PORT).await?;
            // The port of an agent that is about to go away accepts, too.
            let (JSON, hello) = connection.try_receive().await? else {
                return None;
            };
            Some((connection, serde_json::from_slice(&hello).unwrap()))
        })
        .await;
        let hello: Value = hello;
        assert_eq!(hello["t"], "hello", "{hello}");
        assert_eq!(hello["c"]["proto"], 1);
        let mut control = Control {
            connection,
            boot_id: hello["c"]["boot_id"].as_str().unwrap().into(),
        };
        let incarnation = Incarnation::new(UnixMillis(1), [1; 10]);
        let hello = json!({ "t": "hello", "c": {
            "proto": 1, "incarnation": incarnation, "api_key": API_KEY,
        } });
        control.connection.send_json(&hello).await;
        let done: Value = control.connection.receive_json().await;
        assert_eq!(done, json!({ "t": "done" }));
        control
    }

    async fn open(&self, open: Value) -> (Connection, Value) {
        let mut stream = self.dial(STREAM_PORT).await.unwrap();
        stream.send_json(&open).await;
        let answer = stream.receive_json().await;
        (stream, answer)
    }

    async fn exec(&self, request: &ExecRequest) -> Connection {
        let (mut stream, answer) = self.open(json!({ "t": "exec", "c": request })).await;
        assert_eq!(answer, json!({ "t": "open" }), "{request:?}");
        match stream.receive_json().await {
            StreamControl::Started { pid } => assert!(pid > 1),
            other => panic!("{other:?}"),
        }
        stream
    }

    async fn sh(&self, script: &str) -> Ended {
        self.exec(&command(script)).await.end().await
    }

    /// The output of a script that must succeed.
    async fn ok(&self, script: &str) -> String {
        let ended = self.sh(script).await;
        assert_eq!(ended.code, Some(0), "{script}: {}", ended.stderr());
        String::from_utf8(ended.stdout).unwrap().trim_end().into()
    }

    async fn qmp(&self, command: &str) {
        let mut qmp = BufReader::new(UnixStream::connect(self.path("qmp.sock")).await.unwrap());
        for command in ["qmp_capabilities", command] {
            let command = json!({ "execute": command }).to_string();
            qmp.write_all(command.as_bytes()).await.unwrap();
            let mut line = String::new();
            while !line.contains("\"return\"") {
                line.clear();
                assert!(qmp.read_line(&mut line).await.unwrap() > 0);
                assert!(!line.contains("\"error\""), "{line}");
            }
        }
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        if std::thread::panicking() {
            for name in ["qemu.err", "vsock.err", "serial.log"] {
                let log = std::fs::read(self.path(name)).unwrap_or_default();
                let tail = &log[log.len().saturating_sub(4000)..];
                eprintln!("{name}:\n{}", String::from_utf8_lossy(tail));
            }
        }
    }
}

async fn wait_for<T>(what: &str, mut attempt: impl AsyncFnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(done) = attempt().await {
            return done;
        }
        assert!(Instant::now() < deadline, "gave up waiting for {what}");
        sleep(Duration::from_millis(100)).await;
    }
}

/// The frames of the agent's protocol, written out here so that a change of their form shows.
struct Connection(BufReader<UnixStream>);

impl Connection {
    async fn send(&mut self, kind: u8, payload: &[u8]) {
        let length = u32::try_from(payload.len() + 1).unwrap();
        self.0.write_all(&length.to_be_bytes()).await.unwrap();
        self.0.write_all(&[kind]).await.unwrap();
        self.0.write_all(payload).await.unwrap();
    }

    async fn send_json(&mut self, message: &impl Serialize) {
        self.send(JSON, &serde_json::to_vec(message).unwrap()).await;
    }

    async fn try_receive(&mut self) -> Option<(u8, Vec<u8>)> {
        let receive = async {
            let length = self.0.read_u32().await.ok()?;
            assert!((1..=1 << 20).contains(&length), "{length}");
            let kind = self.0.read_u8().await.ok()?;
            let mut payload = vec![0; length as usize - 1];
            self.0.read_exact(&mut payload).await.ok()?;
            Some((kind, payload))
        };
        timeout(PATIENCE, receive)
            .await
            .expect("the agent is silent")
    }

    async fn receive(&mut self) -> (u8, Vec<u8>) {
        self.try_receive().await.expect("the agent hung up")
    }

    async fn receive_json<T: DeserializeOwned>(&mut self) -> T {
        let (kind, payload) = self.receive().await;
        let text = String::from_utf8_lossy(&payload);
        assert_eq!(kind, JSON, "{text}");
        serde_json::from_str(&text).unwrap_or_else(|error| panic!("{error}: {text}"))
    }

    async fn end(mut self) -> Ended {
        let mut ended = Ended::default();
        loop {
            let (kind, payload) = self.receive().await;
            match kind {
                STDOUT => ended.stdout.extend(payload),
                STDERR => ended.stderr.extend(payload),
                _ => {
                    let StreamControl::Exited { code, signal } =
                        serde_json::from_slice(&payload).unwrap()
                    else {
                        panic!("{}", String::from_utf8_lossy(&payload));
                    };
                    (ended.code, ended.signal) = (code, signal);
                    return ended;
                }
            }
        }
    }

    async fn read_until(&mut self, text: &str) -> String {
        let mut seen = String::new();
        while !seen.contains(text) {
            let (kind, payload) = self.receive().await;
            assert_eq!(kind, STDOUT, "after {seen}");
            seen += &String::from_utf8_lossy(&payload);
        }
        seen
    }
}

struct Control {
    connection: Connection,
    boot_id: String,
}

impl Control {
    async fn wait_ready(&mut self) {
        let ready: Value = self.connection.receive_json().await;
        assert_eq!(ready, json!({ "t": "ready" }));
    }

    async fn ask(&mut self, request: Value) -> Value {
        self.connection.send_json(&request).await;
        loop {
            let answer: Value = self.connection.receive_json().await;
            if answer["t"] != "ready" {
                return answer;
            }
        }
    }

    async fn activity(&mut self) -> Option<GuestActivity> {
        let answer = self.ask(json!({ "t": "report" })).await;
        let report: GuestReport = serde_json::from_value(answer["c"].clone()).unwrap();
        report.activity
    }

    async fn waits_for(&mut self, expected: GuestActivity) {
        wait_for(&format!("{expected:?}"), async || {
            (self.activity().await == Some(expected)).then_some(())
        })
        .await;
    }
}

#[derive(Debug, Default)]
struct Ended {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    code: Option<i32>,
    signal: Option<i32>,
}

impl Ended {
    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into()
    }
}

fn command(script: &str) -> ExecRequest {
    ExecRequest {
        argv: ["sh", "-c", script].map(Into::into).into(),
        env: [].into(),
        cwd: None,
        user: None,
        pty: None,
    }
}

fn as_user(user: &str, script: &str) -> ExecRequest {
    ExecRequest {
        user: Some(user.into()),
        cwd: Some("/".into()),
        ..command(script)
    }
}

#[tokio::test]
#[ignore = "e2e; shows agent.exec on kvm-x86_64 when direct-qemu"]
async fn commands_run_as_asked_and_their_output_is_whole() {
    let guest = Guest::boot().await;

    let ended = guest.sh("echo out; echo err >&2; exit 7").await;
    assert_eq!(
        (ended.stdout, ended.stderr),
        (b"out\n".into(), b"err\n".into())
    );
    assert_eq!((ended.code, ended.signal), (Some(7), None));
    assert_eq!(guest.sh("kill -KILL $$").await.signal, Some(9));

    let who = guest
        .exec(&as_user("nobody", "id -un; id -G; cat /etc/shadow"))
        .await;
    let ended = who.end().await;
    let nobody = String::from_utf8_lossy(&ended.stdout);
    assert_eq!(nobody, "nobody\n65534\n");
    assert!(
        ended.stderr().contains("Permission denied"),
        "{}",
        ended.stderr()
    );

    let (_, answer) = guest
        .open(json!({ "t": "exec", "c": { "argv": ["no-such-command"] } }))
        .await;
    assert_eq!(answer["c"]["code"], "not_found", "{answer}");

    // Numbers, so that lost, repeated or swapped pieces show.
    let size = 10 << 20;
    let numbers = guest.sh(&format!("seq 1 2000000 | head -c {size}")).await;
    let expected: Vec<u8> = (1..=2_000_000)
        .flat_map(|number| format!("{number}\n").into_bytes())
        .take(size)
        .collect();
    assert_eq!(numbers.stdout.len(), size);
    assert!(numbers.stdout == expected);

    // And the other way, up to the end of the input.
    let mut count = guest
        .exec(&command("sha256sum | cut -d ' ' -f 1; echo rest >&2"))
        .await;
    for part in expected.chunks(64 << 10) {
        count.send(STDIN, part).await;
    }
    count.send_json(&StreamControl::StdinEof).await;
    let there = count.end().await;
    let sum = format!("seq 1 2000000 | head -c {size} | sha256sum | cut -d ' ' -f 1");
    let here = guest.ok(&sum).await;
    assert_eq!(String::from_utf8(there.stdout).unwrap().trim_end(), here);
    assert_eq!(there.stderr, b"rest\n");
}

#[tokio::test]
#[ignore = "e2e; shows agent.exec on kvm-x86_64 when direct-qemu"]
async fn a_terminal_is_resized_and_interrupted() {
    let guest = Guest::boot().await;
    // While it waits for a program that then ends normally, a shell ignores an interrupt. So it
    // has become the last program itself when it says that it was resized.
    let script = "tty; stty size; trap 'stty size; echo resized; exec sleep 600' WINCH; \
                  echo ready; while :; do sleep 0.1; done";
    let request = ExecRequest {
        pty: Some(PtySize { cols: 80, rows: 24 }),
        ..command(script)
    };
    let mut shell = guest.exec(&request).await;
    let seen = shell.read_until("ready").await;
    assert!(
        seen.contains("/dev/pts/") && seen.contains("24 80"),
        "{seen}"
    );
    let size = PtySize {
        cols: 200,
        rows: 60,
    };
    shell.send_json(&StreamControl::Resize(size)).await;
    let seen = shell.read_until("resized").await;
    assert!(seen.contains("60 200"), "{seen}");
    shell.send(STDIN, &[3]).await;
    assert_eq!(shell.end().await.signal, Some(2));

    let request = ExecRequest {
        pty: Some(size),
        ..command("cat; echo finished")
    };
    let mut cat = guest.exec(&request).await;
    cat.send(STDIN, b"typed\n").await;
    cat.read_until("typed\r\ntyped").await;
    cat.send_json(&StreamControl::StdinEof).await;
    cat.read_until("finished").await;
}

#[tokio::test]
#[ignore = "e2e; shows agent.exec on kvm-x86_64 when direct-qemu"]
async fn a_command_ends_when_the_host_hangs_up() {
    let guest = Guest::boot().await;
    // One host has read everything, the other has output waiting that it will never read.
    for (pid, output) in [("/run/quiet", "sleep 600"), ("/run/loud", "yes")] {
        let script = format!("echo $$ >{pid}; echo begins; exec {output}");
        let mut command = guest.exec(&command(&script)).await;
        command.read_until("begins").await;
        drop(command);
        let ended = format!("! kill -0 $(cat {pid})");
        wait_for(output, async || {
            (guest.sh(&ended).await.code == Some(0)).then_some(())
        })
        .await;
    }
}

#[tokio::test]
#[ignore = "e2e; shows agent.connect guest-channel.vsock on kvm-x86_64 when direct-qemu; refuses agent.connect on kvm-x86_64 when direct-qemu"]
async fn ports_and_the_hosts_api_are_reached_without_a_network_card() {
    let guest = Guest::boot().await;
    assert_eq!(guest.ok("ls /sys/class/net").await, "lo");

    let (mut ssh, answer) = guest
        .open(json!({ "t": "connect", "c": { "port": 22 } }))
        .await;
    assert_eq!(answer, json!({ "t": "open" }));
    let banner = ssh.read_until("\n").await;
    assert!(banner.starts_with("SSH-2.0-"), "{banner}");
    let (_, answer) = guest
        .open(json!({ "t": "connect", "c": { "port": 1 } }))
        .await;
    assert_eq!(answer["c"]["code"], "connection_refused", "{answer}");

    // The host's side of the guest API: vsock port 1083 is this socket.
    let api = UnixListener::bind(guest.path("vsock_1083")).unwrap();
    let serve = async {
        let (client, _) = api.accept().await.unwrap();
        let mut client = BufReader::new(client);
        let mut key = [0; 32];
        client.read_exact(&mut key).await.unwrap();
        assert_eq!(key, API_KEY);
        let mut request = String::new();
        while !request.ends_with("\r\n\r\n") {
            assert!(
                client.read_line(&mut request).await.unwrap() > 0,
                "{request}"
            );
        }
        let answer = "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nroost\n";
        client.write_all(answer.as_bytes()).await.unwrap();
        request
    };
    let ask = "curl -sS --max-time 20 --unix-socket /run/roost-guest/api.sock http://roost/v1/self";
    let (request, answer) = tokio::join!(serve, guest.ok(ask));
    assert!(
        request.starts_with("GET /v1/self HTTP/1.1\r\n"),
        "{request}"
    );
    assert_eq!(answer, "roost");

    let mode = guest
        .ok("stat -c '%U:%G %a' /run/roost-guest/api.sock")
        .await;
    assert_eq!(mode, "root:roost-guest 660");
    let stranger = guest.exec(&as_user("nobody", ask)).await.end().await;
    assert_ne!(stranger.code, Some(0));
    assert!(stranger.stdout.is_empty());

    // Someone in the guest who dials the agent gets through to its port, and is hung up on.
    let dial = |port| {
        format!(
            "modprobe vsock_loopback; ssh -F none -o ProxyUseFdpass=yes -o ProxyCommand=\
             '/run/current-system/systemd/lib/systemd/systemd-ssh-proxy vsock/1 {port}' x"
        )
    };
    let nobody = guest.sh(&dial(999)).await.stderr();
    assert!(nobody.contains("Failed to connect"), "{nobody}");
    for port in [CONTROL_PORT, STREAM_PORT] {
        let ssh = timeout(PATIENCE, guest.sh(&dial(port))).await.unwrap();
        let refused = ssh.stderr();
        assert!(!refused.contains("Failed to connect"), "{refused}");
    }
    let log = guest.ok("journalctl --unit roost-agent --output cat").await;
    let refused = log.matches("refused a connection from vsock address 1");
    assert_eq!(refused.count(), 2, "{log}");
}

#[tokio::test]
#[ignore = "e2e; shows agent.metadata abi.disk-serial abi.smbios on kvm-x86_64 when direct-qemu"]
async fn the_guest_is_what_the_host_made_it() {
    let guest = Guest::boot().await;
    let mut control = guest.control().await;
    let answer = control.ask(json!({ "t": "report" })).await;
    assert_eq!(answer["t"], "report", "{answer}");
    let report: GuestReport = serde_json::from_value(answer["c"].clone()).unwrap();
    assert_eq!(report.cpus, CPUS);
    assert!(
        (MEMORY.0 * 3 / 4..=MEMORY.0).contains(&report.memory.0),
        "{report:?}"
    );
    assert_eq!(report.disk_serials, [DISK_SERIAL]);
    assert_eq!(report.smbios_uuid.as_deref(), Some(SMBIOS_UUID));
    assert_eq!(report.nics, []);
    assert_eq!(report.agent.boot_id, control.boot_id);
    assert_eq!(report.machine_id.len(), 32);
    assert_eq!(report.kernel, guest.ok("uname -r").await);

    // The image's file system has grown to the disk's size.
    let size: u64 = guest
        .ok("df --output=size -B1 / | tail -n 1")
        .await
        .trim()
        .parse()
        .unwrap();
    assert!(size > (DISK_GIB - 1) << 30, "{size}");
    assert_eq!(guest.ok("systemctl is-system-running").await, "running");
    assert!(
        guest
            .ok("systemctl list-units 'serial-getty@*'")
            .await
            .contains("ttyS0")
    );

    guest
        .ok("ssh-keygen -q -t ed25519 -N '' -f /root/key")
        .await;
    let key = guest.ok("cat /root/key.pub").await;
    let login =
        "ssh -o StrictHostKeyChecking=no -o BatchMode=yes -i /root/key root@127.0.0.1 hostname";
    assert_ne!(guest.sh(login).await.code, Some(0), "nobody has a key yet");
    let mut metadata = GuestMetadata {
        vm: VmId::new(UnixMillis(1), [7; 10]),
        name: "web-1".parse().unwrap(),
        hostname: None,
        ssh_authorized_keys: vec![key],
        user: None,
    };
    let done = json!({ "t": "done" });
    let set = |metadata: &GuestMetadata| json!({ "t": "metadata", "c": metadata });
    assert_eq!(control.ask(set(&metadata)).await, done);
    assert_eq!(guest.ok(login).await, "web-1");
    metadata.ssh_authorized_keys.clear();
    metadata.hostname = Some("web.example.org".into());
    assert_eq!(control.ask(set(&metadata)).await, done);
    assert_ne!(guest.sh(login).await.code, Some(0), "the key was withdrawn");
    assert_eq!(guest.ok("hostname").await, "web.example.org");
}

#[tokio::test]
#[ignore = "e2e; shows agent.activity on kvm-x86_64 when direct-qemu"]
async fn the_agent_tells_whether_somebody_needs_the_guest() {
    let guest = Guest::boot().await;
    let mut control = guest.control().await;
    control.waits_for(NOBODY).await;

    let inhibit = "systemd-inhibit --what=idle sh -c 'echo holds; sleep 600'";
    let mut inhibits = guest.exec(&command(inhibit)).await;
    inhibits.read_until("holds").await;
    let inhibited = GuestActivity {
        inhibited: true,
        ..NOBODY
    };
    control.waits_for(inhibited).await;
    drop(inhibits);
    control.waits_for(NOBODY).await;

    // A login on the console stays there after the person has gone.
    guest.ok("systemctl stop serial-getty@ttyS0").await;
    guest
        .ok(
            "systemd-run --unit on-console --property User=root --property PAMName=login \
             --property StandardInput=tty --property TTYPath=/dev/ttyS0 sleep 600",
        )
        .await;
    let sessions = "loginctl list-sessions --no-legend | while read id rest; do \
                    loginctl show-session --property TTY --property Class $id; done";
    let sessions = wait_for("a session on the console", async || {
        let sessions = guest.ok(sessions).await;
        sessions.contains("TTY=ttyS0").then_some(sessions)
    })
    .await;
    assert!(sessions.contains("Class=user"), "{sessions}");
    assert_eq!(control.activity().await, Some(NOBODY));
    guest.ok("systemctl stop on-console").await;

    // Root, whose sessions are in a class of their own.
    guest
        .ok("ssh-keygen -q -t ed25519 -N '' -f /root/key")
        .await;
    let metadata = GuestMetadata {
        vm: VmId::new(UnixMillis(1), [7; 10]),
        name: "web-1".parse().unwrap(),
        hostname: None,
        ssh_authorized_keys: vec![guest.ok("cat /root/key.pub").await],
        user: None,
    };
    let done = control.ask(json!({ "t": "metadata", "c": metadata })).await;
    assert_eq!(done, json!({ "t": "done" }));
    let login = "ssh -o StrictHostKeyChecking=no -o LogLevel=ERROR -o BatchMode=yes -i /root/key \
                 root@127.0.0.1 'echo inside; sleep 600'";
    let mut person = guest.exec(&command(login)).await;
    person.read_until("inside").await;
    let logged_in = GuestActivity {
        logged_in: true,
        ..NOBODY
    };
    control.waits_for(logged_in).await;
    drop(person);
    control.waits_for(NOBODY).await;

    let signal = |signal| format!("systemctl kill --signal {signal} systemd-logind");
    guest.ok(&signal("STOP")).await;
    let asked = Instant::now();
    assert_eq!(control.activity().await, None);
    // The proxy takes an agent for dead after ten.
    assert!(asked.elapsed() < Duration::from_secs(8));
    guest.ok(&signal("CONT")).await;
    control.waits_for(NOBODY).await;
}

#[tokio::test]
#[ignore = "e2e; shows agent.recovery on kvm-x86_64 when direct-qemu"]
async fn an_agent_that_dies_comes_back_and_the_guest_stays_up() {
    let guest = Guest::boot().await;
    let mut before = guest.control().await;
    before.wait_ready().await;
    let agent = "systemctl show --property MainPID --value roost-agent";
    let first = guest.ok(agent).await;

    let mut kill = guest
        .exec(&command(&format!("read go; kill -KILL {first}; sleep 60")))
        .await;
    kill.send(STDIN, b"go\n").await;
    // The command dies with the agent, so nobody reports its end.
    while kill.try_receive().await.is_some() {}
    while before.connection.try_receive().await.is_some() {}

    let mut after = guest.control().await;
    after.wait_ready().await;
    assert_eq!(after.boot_id, before.boot_id);
    assert_ne!(guest.ok(agent).await, first);
}

#[tokio::test]
#[ignore = "e2e; shows agent.shutdown on kvm-x86_64 when direct-qemu"]
async fn a_guest_that_ignores_the_power_button_stops_through_its_agent() {
    let mut guest = Guest::boot().await;
    guest
        .ok("mkdir -p /run/systemd/logind.conf.d && \
             printf '[Login]\\nHandlePowerKey=ignore\\n' > /run/systemd/logind.conf.d/key.conf && \
             systemctl restart systemd-logind")
        .await;
    guest.qmp("system_powerdown").await;
    let ignored = timeout(Duration::from_secs(10), guest.qemu.wait()).await;
    assert!(ignored.is_err(), "the guest obeyed the power button");
    assert_eq!(guest.ok("systemctl is-system-running").await, "running");

    // Only an orderly shutdown stops the units.
    guest
        .ok("systemd-run --quiet --service-type=exec \
             --property='ExecStop=/bin/sh -c \"echo stopped in order > /dev/console\"' \
             sleep infinity")
        .await;
    let mut control = guest.control().await;
    let answer = control
        .ask(json!({ "t": "shutdown", "c": { "reboot": false } }))
        .await;
    assert_eq!(answer, json!({ "t": "done" }));
    let status = timeout(PATIENCE, guest.qemu.wait()).await.unwrap().unwrap();
    assert!(status.success(), "{status}");
    let console = guest.console();
    for line in ["stopped in order", "reboot: Power down"] {
        assert!(console.contains(line), "{line}: {console}");
    }
}

#[tokio::test]
#[ignore = "e2e; shows agent.reboot on kvm-x86_64 when direct-qemu"]
async fn a_guest_reboots_through_its_agent() {
    let guest = Guest::boot().await;
    let mut control = guest.control().await;
    let answer = control
        .ask(json!({ "t": "shutdown", "c": { "reboot": true } }))
        .await;
    assert_eq!(answer, json!({ "t": "done" }));
    guest.wait_for_restart().await;
    let mut after = guest.control().await;
    after.wait_ready().await;
    assert_ne!(after.boot_id, control.boot_id);
}

#[tokio::test]
#[ignore = "e2e; shows guest-channel.vsock vm.exec vm.show vm.stop on kvm-x86_64 kvm-arm64; refuses vm.exec on kvm-x86_64 kvm-arm64"]
async fn roost_shows_when_a_guest_is_ready() {
    async fn roost(node: &Instance, args: &[&str]) -> Vec<u8> {
        let output = node.roost(args).await.unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {stderr}");
        output.stdout
    }
    async fn show(node: &Instance) -> Vm {
        let vm = roost(node, &["--output", "json", "vm", "show", "guest"]).await;
        serde_json::from_slice(&vm).unwrap()
    }

    let mut node = Instance::start(InstanceOptions::default()).await.unwrap();
    let image: PathBuf = fixture("roost-guest-image").canonicalize().unwrap();
    let image: &Path = &image;
    let import = ["image", "import", "nixos", image.to_str().unwrap()];
    roost(&node, &[&import[..], &["--format", "qcow2"]].concat()).await;
    let root = json!({ "source": { "image": "nixos" }, "size": DISK_GIB, "bootOrder": 1 });
    let spec = json!({
        "memory": { "mib": MEMORY.0 },
        "disks": { "root": root },
        "protected": false,
    });
    let file = node.state_dir().join("spec.json");
    std::fs::write(&file, spec.to_string()).unwrap();
    roost(
        &node,
        &["vm", "create", "guest", "--file", file.to_str().unwrap()],
    )
    .await;

    let vm = wait_for("the guest to be ready", async || {
        let vm = show(&node).await;
        (vm.status.agent.state == AgentState::Ready).then_some(vm)
    })
    .await;
    assert_eq!(
        vm.status.agent.version.as_deref(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(
        roost(&node, &["vm", "exec", "guest", "--", "id", "-un"]).await,
        b"root\n"
    );
    let refused = async |program| {
        let output = node.roost(&["vm", "exec", "guest", "--", program]).await;
        let output = output.unwrap();
        let said = String::from_utf8(output.stderr).unwrap();
        (output.status.code().unwrap(), said)
    };
    let (code, said) = refused("no-such-program").await;
    assert_eq!(code, 127, "{said}");
    assert!(said.contains("The guest does not have this"), "{said}");
    let rules =
        "rm /etc/roost/agent.toml && printf '[exec]\nenable = false\n' >/etc/roost/agent.toml";
    roost(&node, &["vm", "exec", "guest", "--", "sh", "-c", rules]).await;
    let (code, said) = refused("id").await;
    assert_eq!(code, 126, "{said}");
    assert!(said.contains("The guest does not allow this"), "{said}");

    roost(&node, &["vm", "stop", "guest"]).await;
    let stopped = show(&node).await;
    assert_eq!(stopped.status.agent.state, AgentState::Absent);
    assert_eq!(
        stopped.status.last_stop.unwrap().reason,
        StopReason::Requested
    );
    roost(&node, &["vm", "delete", "guest"]).await;
    node.stop_daemon().await.unwrap();
    assert_eq!(node.leftovers().unwrap(), Vec::<String>::new());
}
