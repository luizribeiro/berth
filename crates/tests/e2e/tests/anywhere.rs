//! A laptop that has the CLI and nothing else uses a fleet through its relay.
//! fixtures: roost-guest-image
#![allow(clippy::unwrap_used)]

use std::{
    ffi::OsString,
    io,
    path::Path,
    pin::Pin,
    process::{Output, Stdio},
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use futures_util::future::BoxFuture;
use roost_api::{NoBody, NoPath, NoQuery, Vm, ops::WHOAMI_GET};
use roost_client::{Client, ConnectOptions, ContextStore, Destination, RequestSigner};
use roost_e2e::{ClientEnv, Instance, InstanceOptions, Target, bin, fixture, run};
use roost_fleet_core::NodeAddr;
use roost_spec::VmPhase;
use roost_transport::{BoxIo, Connection, DialError, Dialer, PathInfo, PeerIdentity};
use roost_transport_iroh::{IrohConfig, IrohTransport, PathPolicy};
use serde::de::DeserializeOwned;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    process::Command,
    time::{Instant, sleep, timeout},
};

/// Long enough for a guest to boot while the machine is busy.
const BOOT: Duration = Duration::from_secs(180);

/// The CLI on another machine. It is told to use only the relay.
struct Laptop(ClientEnv);

impl Laptop {
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(bin("roost"));
        command
            .args(["--relay-only"])
            .args(args)
            .env_clear()
            .env("HOME", self.0.home())
            // `roost vm ssh` runs the ssh of the machine.
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .kill_on_drop(true);
        command
    }

    async fn run(&self, args: &[&str]) -> Output {
        let run = run(self.command(&[]), args);
        timeout(Duration::from_secs(300), run)
            .await
            .unwrap()
            .unwrap()
    }

    async fn ok(&self, args: &[&str]) -> String {
        success(args, self.run(args).await)
    }

    async fn read<T: DeserializeOwned>(&self, args: &[&str]) -> T {
        let args = [&["--output", "json"], args].concat();
        serde_json::from_str(&self.ok(&args).await).unwrap()
    }

    async fn fails(&self, args: &[&str]) -> String {
        let output = self.run(args).await;
        assert!(!output.status.success(), "{args:?} worked");
        String::from_utf8(output.stderr).unwrap()
    }

    /// Another device of the same user, which logs in through the relay.
    async fn invite(&self, device: &str) -> Laptop {
        let invite: serde_json::Value = self.read(&["fleet", "invite", "device"]).await;
        let other = Laptop(ClientEnv::new().unwrap());
        let token = invite["token"].as_str().unwrap();
        other.ok(&["login", token, "--device", device]).await;
        other.ok(&["context", "use", "home"]).await;
        other
    }
}

fn success(args: &[&str], output: Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{args:?}: {stderr}");
    String::from_utf8(output.stdout).unwrap()
}

/// The home node, which also runs the relay, and a device of its administrator.
async fn home(target: Target) -> (Instance, Laptop) {
    let options = InstanceOptions {
        target,
        listen: true,
        relay: true,
        node_name: Some("home".into()),
    };
    let home = Instance::start(options).await.unwrap();
    let admin = home.invite_client("alice", "admin").await.unwrap();
    (home, Laptop(admin))
}

/// A second node of the fleet.
async fn attic(home: &Instance) -> Instance {
    let options = InstanceOptions {
        target: Target::Fake,
        listen: true,
        relay: false,
        node_name: Some("attic".into()),
    };
    let attic = Instance::start(options).await.unwrap();
    home.add_node(&attic).await.unwrap();
    attic
}

#[tokio::test]
#[ignore = "e2e; shows fleet.relay fleet.invite.device login whoami image.import vm.create vm.console vm.ssh vm.stop vm.start vm.delete on kvm-x86_64"]
async fn a_laptop_runs_a_vm_through_the_relay() {
    let (_home, admin) = home(Target::Qemu).await;
    let laptop = admin.invite("travel-laptop").await;
    let who = laptop.ok(&["whoami"]).await;
    assert!(who.contains("alice"), "{who}");

    let image = fixture("roost-guest-image");
    let image = image.to_str().unwrap();
    let args = ["image", "import", "nixos", image, "--format", "qcow2"];
    laptop.ok(&args).await;
    let key = laptop.0.home().join("id");
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .status();
    assert!(made.await.unwrap().success());
    let public = key.with_extension("pub");
    let public = public.to_str().unwrap();
    let args = [
        "vm",
        "create",
        "web",
        "--image",
        "nixos",
        "--ssh-key",
        public,
    ];
    let size = ["--cpus", "1", "--memory", "1G"];
    let vm: Vm = laptop.read(&[&args[..], &size].concat()).await;
    assert_eq!(vm.status.phase, VmPhase::Running);
    console_shows(&laptop, "web", "login:").await;
    let deadline = Instant::now() + BOOT;
    while let Err(stderr) = ssh(&laptop, &key, "web").await {
        assert!(Instant::now() < deadline, "ssh never worked: {stderr}");
        sleep(Duration::from_secs(2)).await;
    }

    let stopped: Vm = laptop.read(&["vm", "stop", "web"]).await;
    assert_eq!(stopped.status.phase, VmPhase::Stopped);
    let started: Vm = laptop.read(&["vm", "start", "web"]).await;
    assert_eq!(started.status.phase, VmPhase::Running);
    // The guest has no keys of its own, and its ssh server answers before its agent gives it some.
    ssh(&laptop, &key, "web").await.unwrap();
    laptop.ok(&["vm", "set", "web", "--protected", "off"]).await;
    laptop.ok(&["vm", "delete", "web", "--force"]).await;
    let gone = laptop.run(&["vm", "show", "web"]).await;
    // The exit code of the CLI for something that does not exist.
    assert_eq!(gone.status.code(), Some(4), "{gone:?}");
}

/// The first node that somebody has, and at home behind a router.
#[tokio::test]
#[ignore = "e2e; shows fleet.relay whoami on fake-x86_64"]
async fn a_node_alone_is_reached_through_its_relay() {
    let options = InstanceOptions {
        target: Target::Fake,
        listen: false,
        relay: true,
        node_name: Some("home".into()),
    };
    let home = Instance::start(options).await.unwrap();
    let laptop = Laptop(home.invite_client("alice", "admin").await.unwrap());
    let who = laptop.ok(&["whoami"]).await;
    assert!(who.contains("alice"), "{who}");
}

async fn console_shows(laptop: &Laptop, vm: &str, text: &str) {
    let mut console = laptop
        .command(&["vm", "console", vm, "--replay", "65536"])
        // An open input keeps the console open.
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = console.stdout.take().unwrap();
    let mut seen = Vec::new();
    let found = async {
        while !String::from_utf8_lossy(&seen).contains(text) {
            let mut chunk = [0; 4096];
            let read = output.read(&mut chunk).await.unwrap();
            assert_ne!(read, 0, "it closed: {}", String::from_utf8_lossy(&seen));
            seen.extend_from_slice(&chunk[..read]);
        }
    };
    timeout(BOOT, found).await.unwrap();
    console.kill().await.unwrap();
}

/// One try. The error is what it said.
async fn ssh(laptop: &Laptop, key: &Path, vm: &str) -> Result<(), String> {
    let mut identity = OsString::from("--ssh-arg=-i");
    identity.push(key);
    let identity = identity.to_str().unwrap();
    let args = [
        "vm",
        "ssh",
        vm,
        identity,
        // Whatever HOME says, ssh would read the configuration of whoever runs this test.
        "--ssh-arg=-F/dev/null",
        "--ssh-arg=-oBatchMode=yes",
        "--",
        "echo",
        "it",
        "works",
    ];
    let output = laptop.run(&args).await;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    assert_eq!(output.stdout, b"it works\n");
    Ok(())
}

#[tokio::test]
#[ignore = "e2e; shows fleet.revoke access.authorization on fake-x86_64; refuses vm.list on fake-x86_64"]
async fn a_lost_device_is_refused_by_every_node() {
    let (home, admin) = home(Target::Fake).await;
    let _attic = attic(&home).await;
    let phone = admin.invite("phone").await;
    let nodes = ["home", "attic"];
    for node in nodes {
        phone.ok(&["--via", node, "vm", "list"]).await;
    }

    admin.ok(&["fleet", "revoke", "phone"]).await;
    let deadline = Instant::now() + Duration::from_secs(15);
    for node in nodes {
        let args = ["--via", node, "vm", "list"];
        // The news needs a moment to get everywhere.
        while phone.run(&args).await.status.success() {
            assert!(Instant::now() < deadline, "{node} still lets the phone in");
            sleep(Duration::from_millis(200)).await;
        }
        let error = phone.fails(&args).await;
        assert!(error.contains("revoked"), "{node}: {error}");
        admin.ok(&args).await;
    }
}

/// From the first command of a new fleet on, with what `roost fleet init` leaves on the device.
#[tokio::test]
#[ignore = "e2e; shows fleet.init fleet.invite.node fleet.join fleet.status fleet.authority.add fleet.authority.remove on fake-x86_64"]
async fn every_node_hears_who_decides_for_the_fleet() {
    let options = |called: &str| InstanceOptions {
        target: Target::Fake,
        listen: true,
        relay: false,
        node_name: Some(called.into()),
    };
    let home = Instance::start(options("home")).await.unwrap();
    let mut attic = Instance::start(options("attic")).await.unwrap();
    let ok = async |at: &Instance, args: &[&str]| success(args, at.roost(args).await.unwrap());
    let init = ["fleet", "init", "--user", "alice", "--device", "desk"];
    ok(&home, &init).await;
    let desk = async |args: &[&str]| {
        let args = [&["--context", "home", "--output", "json"], args].concat();
        serde_json::from_str::<serde_json::Value>(&ok(&home, &args).await).unwrap()
    };
    let invite = desk(&["fleet", "invite", "node"]).await;
    let token = invite["token"].as_str().unwrap();
    ok(&attic, &["fleet", "join", token]).await;
    let authorities = async |node: &str| {
        let fleet = desk(&["--via", node, "fleet", "status"]).await;
        fleet["authorities"].as_array().unwrap().len()
    };

    let spare = home.state_dir().join("spare.pem");
    let spare = spare.to_str().unwrap();
    let add = ["fleet", "authority", "add", "spare", "--key-file", spare];
    let added = desk(&add).await;
    assert_eq!(added["refused"], serde_json::json!([]), "{added}");
    assert_eq!(added["unreachable"], serde_json::json!([]), "{added}");
    for node in ["home", "attic"] {
        assert_eq!(authorities(node).await, 2, "{node}");
    }

    // Whoever takes a power away has to know which node may not have heard of it.
    attic.stop_daemon().await.unwrap();
    let remove = ["fleet", "authority", "remove", "spare"];
    let removed = desk(&remove).await;
    assert_eq!(removed["unreachable"][0]["name"], "attic", "{removed}");
    assert_eq!(authorities("home").await, 1);
}

#[tokio::test]
#[ignore = "e2e; shows access.authorization on fake-x86_64; refuses whoami.get on fake-x86_64"]
async fn a_request_for_one_node_is_worth_nothing_at_another() {
    let (home, admin) = home(Target::Fake).await;
    let _attic = attic(&home).await;

    // The admin's own keys, in a client whose streams this test can read.
    let contexts = ContextStore::new(admin.0.home().join(".config/roost"));
    let Some(Destination::Fleet(current)) = contexts.current().unwrap() else {
        panic!("the administrator has no selected fleet")
    };
    let mut context = contexts.get(&current).unwrap();
    let signer: RequestSigner = context.signer().unwrap();
    let config = IrohConfig {
        key: [77; 32].into(),
        relays: context.relays.clone(),
        paths: PathPolicy::RelayOnly,
        bind: None,
    };
    let transport = IrohTransport::bind(config, Arc::new(signer.clone()), None)
        .await
        .unwrap();
    let probe = client(transport.dialer(), &signer, &context, None);
    let roster = probe.roster().await.unwrap();
    context.update(&roster).unwrap();
    let address = |name: &str| -> NodeAddr {
        let node = roster.nodes().find(|node| node.name.as_str() == name);
        let id = node.unwrap().id;
        let mut nodes = context.nodes.iter();
        nodes.find(|address| address.node == id).unwrap().clone()
    };
    let (home, attic) = (address("home"), address("attic"));

    let tap = Arc::new(Tap {
        inner: transport.dialer(),
        sent: Arc::default(),
    });
    let watched = client(tap.clone(), &signer, &context, Some(&attic));
    let who = watched.call(&WHOAMI_GET, NoPath {}, NoQuery {}, NoBody);
    who.await.unwrap();
    let captured = tap.sent.lock().unwrap().clone();
    assert!(captured.starts_with(b"GET /v1/whoami"));

    for (node, why) in [(&home, "another node"), (&attic, "already used")] {
        let connection = transport.dialer().dial(node).await.unwrap();
        let mut stream = connection.open().await.unwrap();
        stream.write_all(&captured).await.unwrap();
        let mut reply = Vec::new();
        // The server may keep the stream open for another request.
        let _ = timeout(Duration::from_secs(3), stream.read_to_end(&mut reply)).await;
        let reply = String::from_utf8_lossy(&reply);
        assert!(reply.starts_with("HTTP/1.1 401"), "{reply}");
        assert!(reply.contains(why), "{reply}");
    }
}

fn client(
    dialer: Arc<dyn Dialer>,
    signer: &RequestSigner,
    context: &roost_client::Context,
    node: Option<&NodeAddr>,
) -> Client {
    let options = ConnectOptions {
        node: node.map(|address| address.node),
        ..ConnectOptions::default()
    };
    Client::with_dialer(dialer, signer.clone(), context.clone(), options)
}

/// Copies what is sent, as somebody who broke into a node could.
struct Tap {
    inner: Arc<dyn Dialer>,
    sent: Arc<Mutex<Vec<u8>>>,
}

struct Tapped<T> {
    inner: T,
    sent: Arc<Mutex<Vec<u8>>>,
}

impl Dialer for Tap {
    // Written out as `async_trait` would.
    fn dial<'s: 'f, 'a: 'f, 'f>(
        &'s self,
        to: &'a NodeAddr,
    ) -> BoxFuture<'f, Result<Arc<dyn Connection>, DialError>> {
        Box::pin(async {
            Ok(Arc::new(Tapped {
                inner: self.inner.dial(to).await?,
                sent: self.sent.clone(),
            }) as Arc<dyn Connection>)
        })
    }
}

impl Connection for Tapped<Arc<dyn Connection>> {
    fn peer(&self) -> &PeerIdentity {
        self.inner.peer()
    }

    fn open<'s: 'f, 'f>(&'s self) -> BoxFuture<'f, io::Result<BoxIo>> {
        Box::pin(async {
            Ok(Box::new(Tapped {
                inner: self.inner.open().await?,
                sent: self.sent.clone(),
            }) as BoxIo)
        })
    }

    fn path(&self) -> PathInfo {
        self.inner.path()
    }

    fn refusal(&self) -> Option<String> {
        self.inner.refusal()
    }
}

impl AsyncRead for Tapped<BoxIo> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for Tapped<BoxIo> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(length)) = written {
            self.sent.lock().unwrap().extend_from_slice(&buf[..length]);
        }
        written
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[tokio::test]
#[ignore = "e2e; shows fleet.transport on fake-x86_64; refuses vm.list on fake-x86_64"]
async fn a_wrong_clock_is_named_and_not_guessed_at() {
    let (_home, admin) = home(Target::Fake).await;
    for offset in ["-300000", "300000"] {
        let output = admin
            .command(&["vm", "list"])
            .env("ROOST_CLOCK_OFFSET_MS", offset)
            .output();
        let output = timeout(Duration::from_secs(60), output)
            .await
            .unwrap()
            .unwrap();
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success(), "{offset}: it worked");
        assert!(error.contains("clock"), "{offset}: {error}");
    }
    admin.ok(&["vm", "list"]).await;
}
