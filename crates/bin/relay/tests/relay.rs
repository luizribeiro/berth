//! A relay on 127.0.0.1 that follows the files berthd writes for it.
#![allow(clippy::unwrap_used)]

use std::{
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    sync::Arc,
    time::Duration,
};

use berth_api::{RelayLimits, RelayServerSpec, RelayTls};
use berth_fleet_core::{RelayRecord, Removed};
use berth_transport::{
    Connection, DialError, Incoming, NoHello, PathInfo, is_not_a_member, refusals_log,
    write_relay_files,
};
use berth_transport_iroh::{
    IrohConfig, IrohTransport,
    PathPolicy::{self, RelayOnly},
    endpoint_key,
};
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::oneshot,
    task::JoinHandle,
    time::{sleep, timeout},
};

#[path = "../../../platform/transport/tests/fleet/mod.rs"]
mod fleet;

use fleet::{Fleet, addr, device, relay};

const HOME: u8 = 1;
const ATTIC: u8 = 2;
const LAPTOP: u8 = 20;
const DESKTOP: u8 = 21;

fn new_fleet() -> Fleet {
    let fleet = Fleet::new(HOME, endpoint_key(&[HOME; 32]));
    fleet.add_device(LAPTOP);
    fleet.add_device(DESKTOP);
    fleet
}

/// A port that is free now. The URL of a relay must be known before it starts.
fn free_address() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

fn plain(bind: SocketAddr) -> RelayServerSpec {
    RelayServerSpec {
        bind,
        url: format!("http://{bind}"),
        tls: RelayTls::None,
        limits: RelayLimits::default(),
    }
}

struct Running {
    task: JoinHandle<anyhow::Result<()>>,
    stop: oneshot::Sender<()>,
}

impl Running {
    async fn start(directory: &Path) -> Self {
        let config = directory.join("config.toml");
        let (stop, stopped) = oneshot::channel::<()>();
        let (ready, is_ready) = oneshot::channel();
        let task = tokio::spawn(async move {
            let ready = |_: &_| ready.send(()).unwrap();
            let stopped = async {
                let _ = stopped.await;
            };
            berth_relay::run(&config, ready, stopped).await
        });
        is_ready.await.unwrap();
        Self { task, stop }
    }

    async fn stop(self) {
        self.stop.send(()).unwrap();
        self.task.await.unwrap().unwrap();
    }
}

/// Home, which sends back whatever it gets.
async fn node(fleet: &Fleet, relays: &[RelayRecord], paths: PathPolicy) -> IrohTransport {
    start(fleet, HOME, relays, paths, None).await
}

async fn start(
    fleet: &Fleet,
    n: u8,
    relays: &[RelayRecord],
    paths: PathPolicy,
    bind: Option<SocketAddr>,
) -> IrohTransport {
    let config = IrohConfig {
        key: [n; 32].into(),
        relays: relays.to_vec(),
        paths,
        bind,
    };
    let node = IrohTransport::bind(config, Arc::new(NoHello), Some(fleet.admission()))
        .await
        .unwrap();
    let listener = node.listener();
    tokio::spawn(async move {
        while let Some(Incoming { io, .. }) = listener.accept().await {
            tokio::spawn(async move {
                let (mut read, mut write) = tokio::io::split(io);
                let _ = tokio::io::copy(&mut read, &mut write).await;
            });
        }
    });
    node
}

/// The endpoint of device `n`.
async fn client(fleet: &Fleet, n: u8, relays: &[RelayRecord], paths: PathPolicy) -> IrohTransport {
    let config = IrohConfig {
        key: [100 + n; 32].into(),
        relays: relays.to_vec(),
        paths,
        bind: None,
    };
    IrohTransport::bind(config, Arc::new(fleet.device(n)), None)
        .await
        .unwrap()
}

async fn dial(
    from: &IrohTransport,
    relays: &[RelayRecord],
) -> Result<Arc<dyn Connection>, DialError> {
    let home = addr(HOME, endpoint_key(&[HOME; 32]), relays);
    from.dialer().dial(&home).await
}

async fn echo(connection: &dyn Connection) -> std::io::Result<()> {
    let mut io = connection.open().await?;
    io.write_all(b"x").await?;
    io.read_u8().await.map(drop)
}

/// Whether the relay, and not only the node behind it, turns the lost laptop away.
async fn relay_refuses(fleet: &Fleet, relays: &[RelayRecord]) -> bool {
    let config = IrohConfig {
        // Two endpoints with one key would displace each other.
        key: [200; 32].into(),
        relays: relays.to_vec(),
        paths: RelayOnly,
        bind: None,
    };
    let laptop = IrohTransport::bind(config, Arc::new(fleet.device(LAPTOP)), None)
        .await
        .unwrap();
    let dialed = dial(&laptop, relays).await;
    matches!(dialed, Err(DialError::NotAdmitted(reason)) if reason.contains(&relays[0].url))
}

async fn until(is_so: impl AsyncFn() -> bool) {
    let wait = async {
        while !is_so().await {
            sleep(Duration::from_millis(100)).await;
        }
    };
    timeout(Duration::from_secs(60), wait).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_relay_follows_the_fleet() {
    let fleet = new_fleet();
    let directory = tempfile::tempdir().unwrap();
    let spec = plain(free_address());
    let relays = [relay("rack", &spec.url)];
    write_relay_files(directory.path(), &spec, &fleet.chain()).unwrap();
    let running = Running::start(directory.path()).await;
    let _home = node(&fleet, &relays, RelayOnly).await;

    let laptop = client(&fleet, LAPTOP, &relays, RelayOnly).await;
    let connection = dial(&laptop, &relays).await.unwrap();
    echo(&*connection).await.unwrap();
    let url = format!("{}/", spec.url);
    assert_eq!(connection.path(), PathInfo::Relay { url });

    // A rolled back roster would let the laptop in again.
    let old = fleet.chain();
    fleet.bury(Removed::Key(device(LAPTOP)));
    write_relay_files(directory.path(), &spec, &fleet.chain()).unwrap();
    until(async || relay_refuses(&fleet, &relays).await).await;
    write_relay_files(directory.path(), &spec, &old).unwrap();
    sleep(Duration::from_secs(3)).await;
    assert!(relay_refuses(&fleet, &relays).await);
    let log = std::fs::read_to_string(refusals_log(directory.path())).unwrap();
    assert!(!log.is_empty());

    let desktop = client(&fleet, DESKTOP, &relays, RelayOnly).await;
    echo(&*dial(&desktop, &relays).await.unwrap())
        .await
        .unwrap();
    running.stop().await;
}

/// Otherwise a node that only has a relay cannot leave a fleet that removed it while it was off.
#[tokio::test(flavor = "multi_thread")]
async fn a_removed_node_hears_that_from_the_relay() {
    let fleet = new_fleet();
    let directory = tempfile::tempdir().unwrap();
    let spec = plain(free_address());
    let relays = [relay("rack", &spec.url)];
    fleet.add_node(ATTIC, endpoint_key(&[ATTIC; 32]), 60);
    fleet.bury(Removed::Node(fleet::node(ATTIC)));
    write_relay_files(directory.path(), &spec, &fleet.chain()).unwrap();
    let running = Running::start(directory.path()).await;
    let _home = node(&fleet, &relays, RelayOnly).await;
    let attic = start(&fleet, ATTIC, &relays, RelayOnly, None).await;
    let Err(DialError::NotAdmitted(reason)) = dial(&attic, &relays).await else {
        panic!("a removed node has to hear that it is removed");
    };
    assert!(reason.contains(&relays[0].url), "{reason}");
    assert!(is_not_a_member(&reason), "{reason}");
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_without_an_address_is_reached_through_its_relay() {
    let fleet = new_fleet();
    let directory = tempfile::tempdir().unwrap();
    let spec = plain(free_address());
    let relays = [relay("rack", &spec.url)];
    write_relay_files(directory.path(), &spec, &fleet.chain()).unwrap();
    let running = Running::start(directory.path()).await;
    let home = node(&fleet, &relays, PathPolicy::Any).await;

    // Whoever knows a port of the node tries that one and the relay at the same time.
    let ports = home.bound().await;
    let port = ports.iter().find(|address| address.is_ipv4()).unwrap();
    let mut to = addr(HOME, endpoint_key(&[HOME; 32]), &relays);
    to.direct = vec![(Ipv4Addr::LOCALHOST, port.port()).into()];
    let laptop = client(&fleet, LAPTOP, &relays, PathPolicy::Any).await;
    let connection = laptop.dialer().dial(&to).await.unwrap();
    echo(&*connection).await.unwrap();
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nodes_that_found_a_direct_path_reach_each_other_both_ways() {
    let fleet = new_fleet();
    fleet.add_node(ATTIC, endpoint_key(&[ATTIC; 32]), 40);
    let directory = tempfile::tempdir().unwrap();
    let spec = plain(free_address());
    let relays = [relay("rack", &spec.url)];
    write_relay_files(directory.path(), &spec, &fleet.chain()).unwrap();
    let running = Running::start(directory.path()).await;
    let bind = Some((Ipv4Addr::UNSPECIFIED, 0).into());
    let home = start(&fleet, HOME, &relays, PathPolicy::Any, bind).await;
    let attic = start(&fleet, ATTIC, &relays, PathPolicy::Any, None).await;

    let to_home = dial(&attic, &relays).await.unwrap();
    until(async || to_home.path() == PathInfo::Direct).await;
    let to = addr(ATTIC, endpoint_key(&[ATTIC; 32]), &relays);
    let to_attic = home.dialer().dial(&to).await.unwrap();
    echo(&*to_attic).await.unwrap();
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn new_settings_apply_and_bad_ones_do_not() {
    let fleet = new_fleet();
    let directory = tempfile::tempdir().unwrap();
    let first = plain(free_address());
    write_relay_files(directory.path(), &first, &fleet.chain()).unwrap();
    let running = Running::start(directory.path()).await;

    let answers = async |address: SocketAddr| {
        let mut stream = TcpStream::connect(address).await?;
        stream
            .write_all(b"GET /healthz HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
            .await?;
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await?;
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        std::io::Result::Ok(())
    };
    answers(first.bind).await.unwrap();

    // The certificate is not there yet, and the old settings hold until it is.
    let (cert, key) = (directory.path().join("cert"), directory.path().join("key"));
    let mut early = plain(free_address());
    early.tls = RelayTls::Files {
        cert: cert.to_str().unwrap().into(),
        key: key.to_str().unwrap().into(),
    };
    write_relay_files(directory.path(), &early, &fleet.chain()).unwrap();
    sleep(Duration::from_secs(3)).await;
    answers(first.bind).await.unwrap();
    let made = rcgen::generate_simple_self_signed(vec!["relay.example".to_owned()]).unwrap();
    std::fs::write(&key, made.signing_key.serialize_pem()).unwrap();
    std::fs::write(&cert, made.cert.pem()).unwrap();
    until(async || TcpStream::connect(early.bind).await.is_ok()).await;
    assert!(answers(first.bind).await.is_err());

    let second = plain(free_address());
    write_relay_files(directory.path(), &second, &fleet.chain()).unwrap();
    until(async || answers(second.bind).await.is_ok()).await;
    assert!(TcpStream::connect(early.bind).await.is_err());
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn it_serves_tls_with_the_certificate_from_the_files() {
    let fleet = new_fleet();
    let directory = tempfile::tempdir().unwrap();
    let made = rcgen::generate_simple_self_signed(vec!["relay.example".to_owned()]).unwrap();
    let (cert, key) = (
        directory.path().join("cert.pem"),
        directory.path().join("key.pem"),
    );
    std::fs::write(&cert, made.cert.pem()).unwrap();
    std::fs::write(&key, made.signing_key.serialize_pem()).unwrap();
    let spec = RelayServerSpec {
        bind: "127.0.0.1:0".parse().unwrap(),
        url: "https://relay.example".into(),
        tls: RelayTls::Files {
            cert: cert.to_str().unwrap().into(),
            key: key.to_str().unwrap().into(),
        },
        limits: RelayLimits::default(),
    };
    let relay = berth_relay::serve(&spec, fleet.admission(), None)
        .await
        .unwrap();

    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from(made.cert)).unwrap();
    let provider = iroh_relay::tls::default_provider();
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let stream = TcpStream::connect(relay.bound()).await.unwrap();
    let name = ServerName::try_from("relay.example").unwrap();
    let mut stream = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, stream)
        .await
        .unwrap();
    stream
        .write_all(b"GET /healthz HTTP/1.1\r\nhost: relay.example\r\n\r\n")
        .await
        .unwrap();
    let mut reply = [0; 12];
    stream.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"HTTP/1.1 200");
    relay.shutdown().await.unwrap();
}
