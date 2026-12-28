//! The serial console of a real guest, and a real guest whose agent is hostile.
//! fixtures: debian-cloud-image
#![allow(clippy::unwrap_used)]

use std::{path::Path, process::Stdio, time::Duration};

use roost_api::{
    ConsoleQuery, CreateVm, ImagePath, ImportQuery, NoBody, NoPath, NoQuery, OpState, PlanRequest,
    ProjectQuery, StreamChannel, Vm, VmPath, ops,
};
use roost_client::{Client, Upload};
use roost_e2e::{Instance, InstanceOptions, bin, fixture};
use roost_spec::{VmPhase, VmSpec};
use roost_transport::ApiStream;
use roost_types::{ImageFormat, Labels, Name, VmId, VmRef};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::{Instant, sleep, timeout},
};

/// For anything that a busy machine may take its time for.
const PATIENCE: Duration = Duration::from_secs(400);
const EVERYTHING: u32 = 1 << 20;

/// Runs in the guest and has its console and the ports of its agent.
const PROGRAM: &str = r#"
import os, socket, struct, subprocess, threading, time, tty

console = os.open("/dev/ttyS0", os.O_RDWR | os.O_NOCTTY)
tty.setraw(console)

def say(text):
    data = text.encode()
    while data:
        data = data[os.write(console, data):]

def frame(payload, kind=3):
    return struct.pack(">IB", 1 + len(payload), kind) + payload

HELLO = frame(b'{"t":"hello","c":{"proto":1,"version":"evil","boot_id":"evil"}}')
DONE = frame(b'{"t":"done"}')
READY = frame(b'{"t":"ready"}')
# What is sent once, and what follows it without an end.
ATTACKS = {
    "garbage": (b"", lambda: os.urandom(65536)),
    "oversized": (HELLO + struct.pack(">IB", 0xffffffff, 3), lambda: b" " * 65536),
    "endless": (HELLO + DONE + READY, lambda: READY * 1000),
    "largest": (HELLO + DONE + READY, lambda: frame(b" " * ((1 << 20) - 1))),
}
attack = "garbage"
sent = 0

def send(connection, data):
    global sent
    # The sidecar loses most of a larger piece, and then nothing would arrive.
    for at in range(0, len(data), 16384):
        piece = data[at:at + 16384]
        connection.sendall(piece)
        sent += len(piece)

def lie(connection):
    chosen = attack
    first, more = ATTACKS[chosen]
    # A connection that the host has closed can look open to the guest forever.
    connection.settimeout(5)
    try:
        send(connection, first)
        while attack == chosen:
            send(connection, more())
    except OSError:
        pass
    connection.close()

def serve(port):
    listener = socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM)
    listener.bind((socket.VMADDR_CID_ANY, port))
    listener.listen()
    while True:
        connection, _ = listener.accept()
        threading.Thread(target=lie, args=(connection,), daemon=True).start()

for port in (1000, 1001):
    threading.Thread(target=serve, args=(port,), daemon=True).start()

say("the test begins\n")
line = b""
while True:
    byte = os.read(console, 1)
    if byte != b"\n":
        line += byte
        continue
    word, _, rest = line.decode(errors="replace").partition(" ")
    line = b""
    if word == "flood":
        for _ in range(int(rest)):
            say("x" * 65535 + "\n")
        say("the flood ends\n")
    elif word == "later":
        say(f"later comes {rest}\n")
        time.sleep(3)
        say(f"later came {rest}\n")
    elif word == "attack":
        attack = rest
        sent = 0
        say(f"attacking with {rest}\n")
    elif word == "restart":
        # After the first restart both are the same file.
        with open(__file__) as this:
            program = this.read()
        with open("/etc/roost-test.py", "w") as copy:
            copy.write(program)
        with open("/etc/systemd/system/roost-test-again.service", "w") as unit:
            unit.write("[Service]\nExecStart=python3 /etc/roost-test.py\n")
            unit.write("[Install]\nWantedBy=multi-user.target\n")
        subprocess.run(["systemctl", "enable", "roost-test-again"], check=True)
        subprocess.run(["systemctl", "reboot"], check=True)
    elif word == "sent":
        say(f"sent {sent} bytes\n")
    else:
        say(f"got {word}\n")
"#;

fn user_data() -> String {
    let program = json!([{ "path": "/run/roost-test.py", "content": PROGRAM }]);
    // The kernel, systemd, cloud-init and the login prompt write to the same port.
    let run = json!([
        ["dmesg", "--console-off"],
        ["kill", "-s", "RTMIN+21", "1"],
        ["systemctl", "mask", "--now", "serial-getty@ttyS0.service"],
        ["modprobe", "vmw_vsock_virtio_transport"],
        [
            "systemd-run",
            "--no-block",
            "--unit=roost-test",
            "--property=After=cloud-final.service",
            "python3",
            "/run/roost-test.py"
        ],
    ]);
    format!("#cloud-config\nwrite_files: {program}\nruncmd: {run}\n")
}

struct Guest {
    node: Instance,
    vm: Vm,
}

/// A console and what came out of it so far.
struct Console {
    stream: ApiStream,
    seen: String,
}

impl Console {
    async fn next(&mut self) -> Option<usize> {
        let (channel, data) = self.stream.recv().await.ok()??;
        assert_eq!(channel, StreamChannel::Stdout);
        self.seen += &String::from_utf8_lossy(&data);
        Some(data.len())
    }

    /// Everything up to and with `text`, which is then forgotten.
    async fn until(&mut self, text: &str) -> String {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(at) = self.seen.find(text) {
                let rest = self.seen.split_off(at + text.len());
                return std::mem::replace(&mut self.seen, rest);
            }
            let next = tokio::time::timeout_at(deadline, self.next()).await;
            match next {
                Ok(Some(_)) => {}
                Ok(None) => panic!("ended without {text:?}:\n{}", tail(&self.seen)),
                Err(_) => panic!("no {text:?} in time:\n{}", tail(&self.seen)),
            }
        }
    }

    async fn say(&mut self, line: &str) {
        let data = format!("{line}\n").into();
        self.stream.send(StreamChannel::Stdin, data).await.unwrap();
    }

    async fn closed(&mut self) {
        let end = async { while self.next().await.is_some() {} };
        timeout(PATIENCE, end).await.unwrap();
    }
}

fn tail(text: &str) -> &str {
    &text[text.floor_char_boundary(text.len().saturating_sub(4000))..]
}

fn name(name: &str) -> Name {
    name.parse().unwrap()
}

impl Guest {
    /// Returns once the test's program runs in the guest.
    async fn boot() -> (Self, Console) {
        let node = Instance::start(InstanceOptions::default()).await.unwrap();
        let client = node.client().await.unwrap();
        let image = tokio::fs::File::open(fixture("debian-cloud-image")).await;
        let upload = Upload::new(image.unwrap()).await.unwrap();
        let path = ImagePath {
            image: name("debian"),
        };
        let query = ImportQuery {
            sha256: Some(upload.sha256()),
            format: Some(ImageFormat::Qcow2),
            ..ImportQuery::default()
        };
        let image = client.upload(&ops::IMAGE_IMPORT, path, query, upload).await;
        image.unwrap();

        let spec: VmSpec = serde_json::from_value(json!({
            "cpu": { "vcpus": 2 },
            "memory": { "mib": 1024 },
            "disks": { "root": { "source": { "image": "debian" }, "bootOrder": 1 } },
            // Without a network the guest waits minutes for one.
            "nics": { "lan": {} },
            "cloudInit": { "userData": user_data() },
            // Its ports are for the program in the user data.
            "agent": { "install": "off" },
            "protected": false,
        }))
        .unwrap();
        let request = PlanRequest {
            id: None,
            project: Name::default_project(),
            spec: spec.clone(),
        };
        let plan = client.call(&ops::PLACEMENT_PLAN, NoPath {}, NoQuery {}, request);
        let create = CreateVm {
            id: None,
            name: name("web"),
            project: Name::default_project(),
            labels: Labels::default(),
            spec,
            pins: plan.await.unwrap().pins,
        };
        let created = client.call(&ops::VM_CREATE, NoPath {}, NoQuery {}, create);
        let created = created.await.unwrap();
        let done = client.wait(&created.operation, PATIENCE).await.unwrap();
        assert_eq!(done.state, OpState::Succeeded, "{:?}", done.error);
        let vm = created.vm;
        let mut guest = Self { node, vm };
        guest.vm = guest.show().await;

        let mut console = guest.console(EVERYTHING).await;
        let boot = console.until("the test begins\n").await;
        // Nobody listened when the guest started.
        assert!(boot.contains("Linux version"), "{}", tail(&boot));
        (guest, console)
    }

    fn id(&self) -> VmId {
        self.vm.metadata.id.parse().unwrap()
    }

    fn path(&self) -> VmPath {
        VmPath {
            vm: VmRef::Id(self.id()),
        }
    }

    async fn client(&self) -> Client {
        self.node.client().await.unwrap()
    }

    async fn roost(&self, args: &[&str]) -> String {
        let output = self.node.roost(args).await.unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    async fn show(&self) -> Vm {
        let client = self.client().await;
        let query = ProjectQuery::default();
        let vm = client.call(&ops::VM_GET, self.path(), query, NoBody).await;
        vm.unwrap()
    }

    /// Asks again for as long as something is being restarted.
    async fn console(&self, replay: u32) -> Console {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let query = ConsoleQuery {
                replay_bytes: Some(replay),
                ..ConsoleQuery::default()
            };
            let client = self.client().await;
            match client.stream(&ops::VM_CONSOLE, self.path(), query).await {
                Ok(stream) => {
                    let seen = String::new();
                    return Console { stream, seen };
                }
                Err(error) if Instant::now() > deadline => panic!("no console: {error}"),
                Err(_) => sleep(Duration::from_millis(100)).await,
            }
        }
    }

    /// The process that has the console. Nothing else has this name and this VM.
    fn proxy(&self) -> Option<Pid> {
        let vm = self.vm.metadata.id.as_str();
        let processes = std::fs::read_dir("/proc").unwrap();
        processes
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .find(|pid: &i32| {
                let command = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                let command = String::from_utf8_lossy(&command);
                let mut args = command.split('\0');
                let program = args.next().unwrap_or_default();
                Path::new(program).ends_with("roost-vmm-proxy") && args.any(|arg| arg == vm)
            })
            .and_then(Pid::from_raw)
    }

    /// The same run of the VM as at the start of the test.
    async fn still_runs(&self) {
        let vm = self.show().await;
        assert_eq!(vm.status.phase, VmPhase::Running);
        assert_eq!(vm.status.incarnation, self.vm.status.incarnation);
    }

    async fn clean_up(mut self) {
        let args = ["vm", "delete", "web", "--force"];
        let deleted = self.node.roost(&args).await.unwrap();
        assert!(deleted.status.success(), "{deleted:?}");
        self.node.stop_daemon().await.unwrap();
        assert_eq!(self.node.leftovers().unwrap(), Vec::<String>::new());
    }
}

#[tokio::test]
#[ignore = "e2e; shows console.serial lifecycle.readopt vm.console vm.log on kvm-x86_64"]
async fn a_console_is_shared_and_outlives_everything_but_the_vm() {
    let (mut guest, mut first) = Guest::boot().await;
    let mut second = guest.console(0).await;
    first.say("one").await;
    for console in [&mut first, &mut second] {
        console.until("got one\n").await;
    }
    second.say("two").await;
    for console in [&mut first, &mut second] {
        console.until("got two\n").await;
    }

    let proxy = guest.proxy().expect("no proxy runs");
    kill_process(proxy, Signal::KILL).unwrap();
    first.closed().await;
    second.closed().await;
    let mut console = guest.console(EVERYTHING).await;
    let replay = console.until("got two\n").await;
    assert!(replay.contains("Linux version"), "{}", tail(&replay));
    assert_ne!(guest.proxy(), Some(proxy));
    guest.still_runs().await;

    console.say("later when roostd was away").await;
    console.until("later comes when roostd was away\n").await;
    guest.node.kill_daemon().await.unwrap();
    console.closed().await;
    sleep(Duration::from_secs(4)).await;
    guest.node.start_daemon().await.unwrap();
    let mut console = guest.console(EVERYTHING).await;
    console.until("later came when roostd was away\n").await;
    guest.still_runs().await;
    console.say("three").await;
    console.until("got three\n").await;

    // Nobody had to look at the console in time to see how a run ended.
    guest.roost(&["vm", "stop", "web", "--force"]).await;
    let last = guest.roost(&["vm", "log", "web"]).await;
    assert!(last.contains("Linux version"), "{}", tail(&last));
    assert!(last.ends_with("got three\n"), "{}", tail(&last));
    guest.roost(&["vm", "start", "web"]).await;
    let mut console = guest.console(EVERYTHING).await;
    console.until("Linux version").await;
    assert_eq!(guest.roost(&["vm", "log", "web", "--previous"]).await, last);
    let now = guest.roost(&["vm", "log", "web"]).await;
    assert!(now.contains("Linux version"), "{}", tail(&now));
    assert!(!now.contains("got three"), "{}", tail(&now));
    guest.clean_up().await;
}

#[tokio::test]
#[ignore = "e2e; shows console.serial vm.console on kvm-x86_64"]
async fn a_client_that_does_not_read_is_dropped_and_the_others_stay() {
    /// Of 64 KiB. The proxy keeps the last 20.
    const PIECES: usize = 24;
    let (guest, mut fast) = Guest::boot().await;
    let mut slow = guest.console(0).await;
    fast.say(&format!("flood {PIECES}")).await;
    let flood = fast.until("the flood ends\n").await;
    let flooded = flood.bytes().filter(|byte| *byte == b'x').count();
    // The kernel of the guest may say something in between that has an x, too.
    let extra = flooded.checked_sub(PIECES * 65535);
    assert!(extra.is_some_and(|extra| extra < 100), "{flooded}");

    slow.closed().await;
    assert!(slow.seen.len() < flood.len(), "it got everything");
    // Only the console was slow, not the client.
    let mut console = guest.console(0).await;
    console.say("again").await;
    console.until("got again\n").await;
    guest.clean_up().await;
}

// The final messages from cloud-init can reach the serial port after the test program starts.
fn take_reply(seen: &mut String) -> Option<String> {
    while let Some(end) = seen.find('\n') {
        let line: String = seen.drain(..=end).collect();
        if let Some((_, message)) = line
            .strip_prefix('[')
            .and_then(|rest| rest.split_once("] "))
            && (message.starts_with("cloud-init[") || message.starts_with("sh["))
        {
            continue;
        }
        return Some(line);
    }
    None
}

#[test]
fn the_first_reply_after_cloud_init_keeps_every_key() {
    let boot = "[    7.864783] cloud-init[542]: +----[SHA256]-----+\n\
                [    7.866249] sh[783]: Completed socket interaction for boot stage final\n";
    for keys in ["", "\x1d", ".", "\x1d."] {
        let mut seen = format!("{boot}got {keys}sti");
        assert_eq!(take_reply(&mut seen), None);
        seen += "ll\ngot still\n";
        assert_eq!(take_reply(&mut seen), Some(format!("got {keys}still\n")));
        assert_eq!(seen, "got still\n");
    }
}

/// The CLI believes that it has a terminal, and keys reach it one by one.
#[tokio::test]
#[ignore = "e2e; shows console.serial vm.console on kvm-x86_64"]
async fn the_escape_key_leaves_the_console_and_not_the_guest() {
    let (guest, mut console) = Guest::boot().await;
    // The instance's own directory is `<home>/roost/<instance>`.
    let runtime = guest.node.runtime_dir().ancestors().nth(2).unwrap();
    let command = format!("'{}' vm console web", bin("roost").display());
    let mut terminal = Command::new("script")
        .args(["--quiet", "--return", "--command", &command, "/dev/null"])
        .env("ROOST_INSTANCE", guest.node.name().as_str())
        .env("XDG_RUNTIME_DIR", runtime)
        .env("HOME", guest.node.state_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut keys = terminal.stdin.take().unwrap();
    let mut screen = terminal.stdout.take().unwrap();
    let mut seen = Vec::new();
    let mut shows = async |text: &str| {
        let read = async {
            while !String::from_utf8_lossy(&seen).contains(text) {
                let count = screen.read_buf(&mut seen).await.unwrap();
                assert!(count > 0, "{}", String::from_utf8_lossy(&seen));
            }
        };
        let read = timeout(PATIENCE, read).await;
        assert!(read.is_ok(), "no {text:?}");
    };
    shows("to leave").await;
    keys.write_all(b"typed\n").await.unwrap();
    shows("got typed").await;
    console.until("got typed\n").await;

    keys.write_all(b"\x1d.").await.unwrap();
    let status = timeout(PATIENCE, terminal.wait()).await.unwrap().unwrap();
    assert!(status.success(), "{status}");
    guest.still_runs().await;
    // The guest saw neither key.
    console.say("still here").await;
    let reply = async {
        loop {
            if let Some(line) = take_reply(&mut console.seen) {
                return line;
            }
            console
                .next()
                .await
                .expect("the console closed before the reply");
        }
    };
    assert_eq!(timeout(PATIENCE, reply).await.unwrap(), "got still\n");
    guest.clean_up().await;
}

/// Memory that only this process has, in KiB.
fn memory(pid: u32) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("RssAnon:"));
    let kib = line.unwrap().trim().strip_suffix(" kB").unwrap();
    kib.trim().parse().unwrap()
}

#[tokio::test]
#[ignore = "e2e; shows guest-channel.vsock on kvm-x86_64; refuses vm.exec on kvm-x86_64"]
async fn a_hostile_agent_costs_roostd_no_memory() {
    const ATTACK: Duration = Duration::from_secs(20);
    const MAY_GROW: u64 = 8 << 10;
    let (guest, mut console) = Guest::boot().await;
    let roostd = guest.node.daemon_pid().unwrap();
    let before = memory(roostd);
    for attack in ["garbage", "oversized", "endless", "largest"] {
        console.say(&format!("attack {attack}")).await;
        console.until(&format!("attacking with {attack}\n")).await;
        let end = Instant::now() + ATTACK;
        while Instant::now() < end {
            // A command and a port are asked for while the agent lies.
            let exec = ["vm", "exec", "web", "--", "true"];
            let exec = timeout(Duration::from_secs(30), guest.node.roost(&exec)).await;
            let exec = exec.expect("roost vm exec hangs").unwrap();
            assert!(!exec.status.success(), "{attack}: {exec:?}");
            let grown = memory(roostd).saturating_sub(before);
            assert!(grown < MAY_GROW, "{attack}: roostd grew by {grown} KiB");
            sleep(Duration::from_millis(200)).await;
        }
        console.say("sent").await;
        console.until("sent ").await;
        let sent = console.until(" bytes\n").await;
        let sent = sent.trim_end_matches(" bytes\n").parse::<u64>().unwrap();
        // Otherwise nothing was attacked.
        assert!(sent > 0, "{attack} sent nothing");
    }
    guest.still_runs().await;
    guest.clean_up().await;
}

/// The host asks for an agent while the guest is in its firmware, which must not break the way to
/// it.
#[tokio::test]
#[ignore = "e2e; shows guest-channel.vsock on kvm-x86_64"]
async fn a_guest_that_restarts_is_reached_again() {
    let (guest, mut console) = Guest::boot().await;
    for round in 1..=2 {
        console.say("restart").await;
        console.until("the test begins\n").await;
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            console.say("sent").await;
            console.until("sent ").await;
            if !console.until(" bytes\n").await.starts_with("0 ") {
                break;
            }
            let late = Instant::now() > deadline;
            assert!(!late, "nothing reaches the guest after restart {round}");
            sleep(Duration::from_secs(1)).await;
        }
    }
    guest.clean_up().await;
}
