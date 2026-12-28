//! Nodes and devices that reach each other directly and through the real relay program.
//! fixtures: none
#![allow(clippy::unwrap_used)]

use std::{
    collections::BTreeSet,
    fs,
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::future::join_all;
use roost_api::{RelayLimits, RelayServerSpec, RelayTls};
use roost_auth::Signer as _;
use roost_e2e::bin;
use roost_fleet_core::{
    HelloAudience, HelloSigner, InviteGrant, InviteKind, NodeAddr, RelayRecord, Removed,
};
use roost_transport::{
    BoxIo, Connection, DialError, HelloSource, Incoming, NoHello, PathInfo, refusals_log,
    write_relay_files,
};
use roost_transport_iroh::{IrohConfig, IrohTransport, PathPolicy, endpoint_key};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::{sleep, timeout},
};

#[path = "../../../platform/transport/tests/fleet/mod.rs"]
mod fleet;

use fleet::{Fleet, HOUR, addr, device, key};

const HOME: u8 = 1;
const ATTIC: u8 = 2;
const LAPTOP: u8 = 20;
const LOST: u8 = 21;
const NOBODY: u8 = 77;

/// Exists nowhere, so whoever finds the relay has used the address in the roster.
const RELAY_HOST: &str = "relay.test";

struct Relay {
    directory: TempDir,
    spec: RelayServerSpec,
    process: Child,
}

impl Relay {
    async fn start(fleet: &Fleet) -> Self {
        // The URL has the port in it, so the port is chosen here.
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        let bind = free.local_addr().unwrap();
        drop(free);
        let spec = RelayServerSpec {
            bind,
            url: format!("http://{RELAY_HOST}:{}", bind.port()),
            tls: RelayTls::None,
            limits: RelayLimits::default(),
        };
        let directory = tempfile::Builder::new()
            .prefix("roost-test-relay-")
            .tempdir()
            .unwrap();
        write_relay_files(directory.path(), &spec, &fleet.chain()).unwrap();
        let process = Self::spawn(directory.path(), bind).await;
        Self {
            directory,
            spec,
            process,
        }
    }

    async fn spawn(directory: &Path, bind: SocketAddr) -> Child {
        let mut process = Command::new(bin("roost-relay"))
            .arg("--config")
            .arg(directory.join("config.toml"))
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        while TcpStream::connect(bind).is_err() {
            assert_eq!(process.try_wait().unwrap(), None, "the relay has ended");
            sleep(Duration::from_millis(20)).await;
        }
        process
    }

    fn record(&self) -> RelayRecord {
        RelayRecord {
            host_hints: vec![self.spec.bind.ip()],
            ..fleet::relay("rack", &self.spec.url)
        }
    }

    /// The relay reads it within seconds.
    fn describe(&self, fleet: &Fleet) {
        write_relay_files(self.directory.path(), &self.spec, &fleet.chain()).unwrap();
    }

    fn kill(&mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }

    async fn restart(&mut self) {
        self.process = Self::spawn(self.directory.path(), self.spec.bind).await;
    }

    fn refusals(&self) -> String {
        fs::read_to_string(refusals_log(self.directory.path())).unwrap()
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// The most memory a process has had, in MiB.
fn peak_memory(process: &str) -> u64 {
    let status = fs::read_to_string(PathBuf::from("/proc").join(process).join("status")).unwrap();
    let peak = status.lines().find_map(|line| line.strip_prefix("VmHWM:"));
    let kib = peak.unwrap().trim().trim_end_matches(" kB");
    kib.parse::<u64>().unwrap() / 1024
}

async fn endpoint(
    n: u8,
    paths: PathPolicy,
    relays: &[RelayRecord],
    hello: impl HelloSource + 'static,
) -> IrohTransport {
    let config = IrohConfig {
        key: [n; 32].into(),
        relays: relays.to_vec(),
        paths,
        bind: match paths {
            PathPolicy::Any => Some("127.0.0.1:0".parse().unwrap()),
            PathPolicy::RelayOnly => None,
        },
    };
    IrohTransport::bind(config, Arc::new(hello), None)
        .await
        .unwrap()
}

struct Node {
    transport: IrohTransport,
    addr: NodeAddr,
}

impl Node {
    /// Answers every stream with what it gets.
    async fn start(fleet: &Fleet, n: u8, relays: &[RelayRecord]) -> Self {
        let config = IrohConfig {
            key: [n; 32].into(),
            relays: relays.to_vec(),
            paths: PathPolicy::Any,
            bind: Some("127.0.0.1:0".parse().unwrap()),
        };
        let transport = IrohTransport::bind(config, Arc::new(NoHello), Some(fleet.admission()))
            .await
            .unwrap();
        let listener = transport.listener();
        tokio::spawn(async move {
            while let Some(Incoming { io, .. }) = listener.accept().await {
                tokio::spawn(async move {
                    let (mut read, mut write) = tokio::io::split(io);
                    let _ = tokio::io::copy(&mut read, &mut write).await;
                    let _ = write.shutdown().await;
                });
            }
        });
        let addr = addr(n, endpoint_key(&[n; 32]), relays);
        Self { transport, addr }
    }

    /// Its address on this machine and nothing else.
    async fn direct(&self) -> NodeAddr {
        NodeAddr {
            direct: self.transport.bound().await,
            relays: Vec::new(),
            ..self.addr.clone()
        }
    }
}

fn new_fleet() -> Fleet {
    let fleet = Fleet::new(HOME, endpoint_key(&[HOME; 32]));
    fleet.add_node(ATTIC, endpoint_key(&[ATTIC; 32]), 40);
    fleet.add_device(LAPTOP);
    fleet.add_device(LOST);
    fleet
}

async fn dial(from: &IrohTransport, to: &NodeAddr) -> Result<Arc<dyn Connection>, DialError> {
    from.dialer().dial(to).await
}

fn refusal(what: &str, dialed: Result<Arc<dyn Connection>, DialError>) -> String {
    match dialed {
        Err(DialError::NotAdmitted(reason)) => reason,
        Err(other) => panic!("{what}: {other:?}"),
        Ok(_) => panic!("{what}: it was admitted"),
    }
}

async fn echo(io: &mut BoxIo) -> std::io::Result<()> {
    io.write_all(b"hello").await?;
    let mut reply = [0; 5];
    io.read_exact(&mut reply).await?;
    assert_eq!(&reply, b"hello");
    Ok(())
}

async fn works(connection: &dyn Connection) {
    echo(&mut connection.open().await.unwrap()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows fleet.transport fleet.relay on any"]
async fn nodes_and_devices_need_no_name_but_the_relays() {
    let fleet = new_fleet();
    let relay = Relay::start(&fleet).await;
    let relays = [relay.record()];
    let home = Node::start(&fleet, HOME, &relays).await;
    let attic = Node::start(&fleet, ATTIC, &relays).await;

    let direct = dial(&attic.transport, &home.direct().await).await.unwrap();
    works(&*direct).await;
    assert_eq!(direct.path(), PathInfo::Direct);

    let laptop = endpoint(99, PathPolicy::RelayOnly, &relays, fleet.device(LAPTOP)).await;
    for node in [&home, &attic] {
        let relayed = dial(&laptop, &node.addr).await.unwrap();
        works(&*relayed).await;
        let url = format!("{}/", relay.spec.url);
        assert_eq!(relayed.path(), PathInfo::Relay { url });
    }

    // Long enough for whatever iroh does in the background after its start.
    sleep(Duration::from_secs(10)).await;
    let asked: BTreeSet<String> = [&home.transport, &attic.transport, &laptop]
        .iter()
        .flat_map(|transport| transport.names_asked())
        .collect();
    assert_eq!(asked, BTreeSet::from([RELAY_HOST.to_owned()]));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows fleet.relay on any; refuses fleet.relay on any"]
async fn the_relay_lets_in_only_the_fleet() {
    let fleet = new_fleet();
    let relay = Relay::start(&fleet).await;
    let relays = [relay.record()];
    let home = Node::start(&fleet, HOME, &relays).await;

    let lost = endpoint(98, PathPolicy::RelayOnly, &relays, fleet.device(LOST)).await;
    let mut open = (dial(&lost, &home.addr).await.unwrap().open().await).unwrap();
    echo(&mut open).await.unwrap();

    let revoked_invite = fleet.invited(51, HOUR);
    fleet.bury(Removed::Invite(InviteGrant::id_of(&key(51).public())));
    fleet.bury(Removed::Key(device(LOST)));
    relay.describe(&fleet);
    // The node ends the console, and the relay the session under it.
    let end = async { while echo(&mut open).await.is_ok() {} };
    let end = timeout(Duration::from_secs(40), end).await;
    end.expect("a revoked device kept its console");
    let is_refused = async {
        loop {
            let again = endpoint(71, PathPolicy::RelayOnly, &relays, fleet.device(LOST)).await;
            match dial(&again, &home.addr).await {
                Err(DialError::NotAdmitted(reason)) if reason.contains(RELAY_HOST) => break,
                _ => sleep(Duration::from_millis(200)).await,
            }
        }
    };
    let is_refused = timeout(Duration::from_secs(60), is_refused).await;
    is_refused.expect("the relay does not follow the fleet");

    let kind = InviteKind::Device {
        user: fleet.alice(),
        roles_ceiling: None,
    };
    let forged = fleet.invite(52, kind, NOBODY, HOUR);
    let mut elsewhere = fleet.device(LAPTOP);
    elsewhere.audience = Some(HelloAudience::Relay("https://other.example/".into()));
    let mut late = fleet.device(LAPTOP);
    late.clock = -300_000;
    let strangers = [
        ("an unknown key", fleet.device(NOBODY), "unknown"),
        ("a hello for another relay", elsewhere, "not a member"),
        ("an expired hello", late, "clock"),
        ("a revoked device", fleet.device(LOST), "revoked"),
        (
            "a forged invite",
            fleet.hello(52, HelloSigner::Invite(forged)),
            "neither an authority",
        ),
        ("a revoked invite", revoked_invite, "invite"),
    ];
    let attempts = (60..).zip(strangers).map(|(n, (what, hello, said))| {
        let (relays, home) = (&relays, &home.addr);
        async move {
            let stranger = endpoint(n, PathPolicy::RelayOnly, relays, hello).await;
            (what, said, dial(&stranger, home).await)
        }
    });
    for (what, said, dialed) in join_all(attempts).await {
        let reason = refusal(what, dialed);
        assert!(reason.contains("relay.test"), "{what}: {reason}");
        assert!(reason.contains(said), "{what}: {reason}");
    }
    let nameless = endpoint(70, PathPolicy::RelayOnly, &relays, NoHello).await;
    refusal("no hello", dial(&nameless, &home.addr).await);
    assert!(
        relay.refusals().lines().count() >= 7,
        "{}",
        relay.refusals()
    );

    let laptop = endpoint(99, PathPolicy::RelayOnly, &relays, fleet.device(LAPTOP)).await;
    works(&*dial(&laptop, &home.addr).await.unwrap()).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows fleet.transport on any; refuses fleet.transport on any"]
async fn an_invite_leads_to_the_home_node_only() {
    let fleet = new_fleet();
    let relay = Relay::start(&fleet).await;
    let relays = [relay.record()];
    let home = Node::start(&fleet, HOME, &relays).await;
    let attic = Node::start(&fleet, ATTIC, &relays).await;
    let guest = endpoint(97, PathPolicy::RelayOnly, &relays, fleet.invited(50, HOUR)).await;
    refusal("the other node", dial(&guest, &attic.addr).await);
    works(&*dial(&guest, &home.addr).await.unwrap()).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; refuses fleet.transport on any"]
async fn a_node_refuses_an_endpoint_that_does_not_introduce_itself() {
    let fleet = new_fleet();
    let home = Node::start(&fleet, HOME, &[]).await;
    let stranger = endpoint(96, PathPolicy::Any, &[], NoHello).await;
    let reason = refusal("a stranger", dial(&stranger, &home.direct().await).await);
    assert!(reason.contains("endpoint key"), "{reason}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows fleet.relay on any"]
async fn a_console_never_hangs_when_the_relay_restarts() {
    let fleet = new_fleet();
    let mut relay = Relay::start(&fleet).await;
    let relays = [relay.record()];
    let home = Node::start(&fleet, HOME, &relays).await;
    // The laptop's introduction is good for 8 more seconds, so the relay refuses it afterwards.
    let mut hello = fleet.device(LAPTOP);
    hello.clock = -52_000;
    let laptop = endpoint(95, PathPolicy::RelayOnly, &relays, hello).await;
    let mut console = (dial(&laptop, &home.addr).await.unwrap().open().await).unwrap();
    echo(&mut console).await.unwrap();

    sleep(Duration::from_secs(9)).await;
    relay.kill();
    sleep(Duration::from_secs(2)).await;
    relay.restart().await;

    // Whether it goes on or ends depends on how long the relay was away.
    let console = timeout(Duration::from_secs(60), echo(&mut console)).await;
    let went_on = console.expect("the console neither works nor ends").is_ok();
    eprintln!("the console went on: {went_on}");

    let again = async {
        loop {
            match dial(&laptop, &home.addr).await {
                Ok(connection) => break connection,
                Err(error) => eprintln!("not yet: {error}"),
            }
            sleep(Duration::from_millis(200)).await;
        }
    };
    let connection = timeout(Duration::from_secs(60), again).await.unwrap();
    works(&*connection).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows fleet.relay on any"]
async fn a_large_transfer_through_the_relay_needs_little_memory() {
    const SIZE: u64 = 200 << 20;
    let fleet = new_fleet();
    let relay = Relay::start(&fleet).await;
    let relays = [relay.record()];
    let home = Node::start(&fleet, HOME, &relays).await;
    let laptop = endpoint(94, PathPolicy::RelayOnly, &relays, fleet.device(LAPTOP)).await;
    let connection = dial(&laptop, &home.addr).await.unwrap();
    works(&*connection).await;
    let before = peak_memory("self");

    // The echo makes it 200 MiB each way.
    let (mut read, mut write) = tokio::io::split(connection.open().await.unwrap());
    let send = tokio::spawn(async move {
        let chunk = vec![7; 1 << 20];
        for _ in 0..SIZE >> 20 {
            write.write_all(&chunk).await.unwrap();
        }
        write.shutdown().await.unwrap();
    });
    // The reader stops for a while, and what is on its way must not pile up anywhere.
    sleep(Duration::from_secs(3)).await;
    let began = Instant::now();
    let mut received = 0;
    let mut chunk = vec![0; 1 << 20];
    loop {
        let read = timeout(Duration::from_secs(20), read.read(&mut chunk))
            .await
            .expect("the transfer stalled")
            .unwrap();
        if read == 0 {
            break;
        }
        assert!(chunk[..read].iter().all(|byte| *byte == 7));
        received += read as u64;
    }
    send.await.unwrap();
    assert_eq!(received, SIZE);
    let rate = (SIZE >> 20) as f64 / began.elapsed().as_secs_f64();
    eprintln!("{rate:.1} MiB/s each way");

    let relay_peak = peak_memory(&relay.process.id().to_string());
    assert!(relay_peak < 96, "the relay needed {relay_peak} MiB");
    // Both ends live in this process, each with one window for either direction.
    let grown = peak_memory("self") - before;
    assert!(grown < 128, "the endpoints needed {grown} MiB");
}
