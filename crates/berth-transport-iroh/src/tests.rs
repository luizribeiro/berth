//! Endpoints on 127.0.0.1, without relays.
#![allow(clippy::unwrap_used)]

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use berth_auth::Signer as _;
use berth_fleet_core::{Admitted, HelloAudience, InviteGrant, NodeAddr, Removed};
use berth_transport::{
    ALPN, Connection, DialError, HelloSource, Incoming, NoHello, PathInfo, PeerIdentity,
    is_not_a_member,
};
use futures_util::FutureExt as _;
use iroh::{Endpoint, EndpointAddr, RelayMode, TransportAddr, endpoint::presets};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::{sleep, timeout},
};

use crate::{
    IrohConfig, IrohTransport, PathPolicy, endpoint_key, greeting,
    link::relay_trouble,
    listen::{Door, Host, STRANGERS, Source, Strangers},
};

#[path = "../../berth-transport/tests/fleet/mod.rs"]
mod fleet;

use fleet::{Fleet, HOUR, addr, device, key, node};

const HOME: u8 = 1;
const ATTIC: u8 = 2;
const LAPTOP: u8 = 20;

/// The endpoint of node or client `n`.
fn config(n: u8) -> IrohConfig {
    IrohConfig {
        key: [n; 32].into(),
        relays: Vec::new(),
        paths: PathPolicy::Any,
        bind: Some("127.0.0.1:0".parse().unwrap()),
    }
}

fn transport_key(n: u8) -> [u8; 32] {
    endpoint_key(&[n; 32])
}

fn new_fleet() -> Fleet {
    let fleet = Fleet::new(HOME, transport_key(HOME));
    fleet.add_node(ATTIC, transport_key(ATTIC), 40);
    fleet.add_device(LAPTOP);
    fleet
}

struct Node {
    transport: IrohTransport,
    addr: NodeAddr,
}

/// A node that sends back whatever it gets.
async fn start(fleet: &Fleet, n: u8) -> Node {
    let transport = IrohTransport::bind(config(n), Arc::new(NoHello), Some(fleet.admission()))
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
    let mut addr = addr(n, transport_key(n), &[]);
    addr.direct = transport.bound().await;
    Node { transport, addr }
}

async fn client(hello: impl HelloSource + 'static) -> IrohTransport {
    IrohTransport::bind(config(99), Arc::new(hello), None)
        .await
        .unwrap()
}

async fn echo(connection: &dyn Connection) -> std::io::Result<()> {
    let mut io = connection.open().await?;
    io.write_all(b"hello").await?;
    io.shutdown().await?;
    let mut reply = Vec::new();
    io.read_to_end(&mut reply).await?;
    assert_eq!(reply, b"hello");
    Ok(())
}

async fn dial(from: &IrohTransport, to: &NodeAddr) -> Result<Arc<dyn Connection>, DialError> {
    from.dialer().dial(to).await
}

fn refusal(dialed: Result<Arc<dyn Connection>, DialError>) -> String {
    match dialed {
        Err(DialError::NotAdmitted(reason)) => reason,
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("it was admitted"),
    }
}

#[tokio::test]
async fn nodes_know_each_other_by_their_endpoint_keys() {
    let fleet = new_fleet();
    let home = start(&fleet, HOME).await;
    let attic = start(&fleet, ATTIC).await;

    let connection = dial(&attic.transport, &home.addr).await.unwrap();
    assert_eq!(connection.peer().node(), Some(node(HOME)));
    echo(&*connection).await.unwrap();
    assert_eq!(connection.path(), PathInfo::Direct);

    let again = dial(&attic.transport, &home.addr).await.unwrap();
    assert!(Arc::ptr_eq(&connection, &again));
}

/// What others know of a node that has neither an address nor a relay.
fn nowhere(n: u8) -> NodeAddr {
    addr(n, transport_key(n), &[])
}

#[tokio::test]
async fn a_node_is_reached_by_the_connection_that_it_opened() {
    let fleet = new_fleet();
    let home = start(&fleet, HOME).await;
    let attic = IrohTransport::bind(config(ATTIC), Arc::new(NoHello), Some(fleet.admission()))
        .await
        .unwrap();
    assert!(dial(&home.transport, &nowhere(ATTIC)).await.is_err());

    let to_home = dial(&attic, &home.addr).await.unwrap();
    let to_attic = dial(&home.transport, &nowhere(ATTIC)).await.unwrap();
    assert_eq!(to_attic.peer().node(), Some(node(ATTIC)));
    let mut stream = to_attic.open().await.unwrap();
    stream.write_all(b"x").await.unwrap();
    let incoming = attic.listener().accept().await.unwrap();
    assert_eq!(incoming.peer.node(), Some(node(HOME)));
    echo(&*to_home).await.unwrap();
}

#[tokio::test]
async fn a_connection_stays_open_while_either_node_uses_it() {
    let fleet = new_fleet();
    let home = start(&fleet, HOME).await;
    let attic = start(&fleet, ATTIC).await;
    let to_home = dial(&attic.transport, &home.addr).await.unwrap();
    let to_attic = dial(&home.transport, &nowhere(ATTIC)).await.unwrap();
    let mut stream = to_attic.open().await.unwrap();
    stream.write_all(b"x").await.unwrap();
    assert_eq!(stream.read_u8().await.unwrap(), b'x');

    home.transport.pool.sweep(Duration::ZERO);
    attic.transport.pool.sweep(Duration::ZERO);
    echo(&*to_attic).await.unwrap();
    echo(&*to_home).await.unwrap();

    drop(stream);
    let mut stream = to_home.open().await.unwrap();
    // Home does not know what the attic uses the connection for.
    home.transport.pool.sweep(Duration::ZERO);
    stream.write_all(b"y").await.unwrap();
    assert_eq!(stream.read_u8().await.unwrap(), b'y');
    drop(stream);
    let closed = async {
        while to_home.open().await.is_ok() {
            attic.transport.pool.sweep(Duration::ZERO);
            sleep(Duration::from_millis(50)).await;
        }
    };
    timeout(Duration::from_secs(5), closed).await.unwrap();
    ends(&*to_attic).await;
    assert!(dial(&home.transport, &nowhere(ATTIC)).await.is_err());
    echo(&*dial(&home.transport, &attic.addr).await.unwrap())
        .await
        .unwrap();
}

/// A node that lost its power says goodbye to nobody, so its old connections look alive.
#[tokio::test]
async fn a_node_that_was_restarted_is_reached_by_its_new_connection() {
    let fleet = new_fleet();
    for home_dialed in [false, true] {
        let home = start(&fleet, HOME).await;
        // Takes streams and never answers.
        let before = IrohTransport::bind(config(ATTIC), Arc::new(NoHello), Some(fleet.admission()))
            .await
            .unwrap();
        let mut its = nowhere(ATTIC);
        if home_dialed {
            its.direct = before.bound().await;
        } else {
            dial(&before, &home.addr).await.unwrap();
        }
        let old = dial(&home.transport, &its).await.unwrap();
        assert!(old.replaced().now_or_never().is_none());
        let waits = {
            let old = old.clone();
            tokio::spawn(async move { old.replaced().await })
        };

        let after = start(&fleet, ATTIC).await;
        dial(&after.transport, &home.addr).await.unwrap();
        let heard = timeout(Duration::from_secs(5), waits).await;
        heard.expect("whoever waits hears of it").unwrap();
        let found = async {
            loop {
                let connection = dial(&home.transport, &its).await.unwrap();
                if !Arc::ptr_eq(&connection, &old) {
                    return connection;
                }
                sleep(Duration::from_millis(20)).await;
            }
        };
        let new = timeout(Duration::from_secs(5), found).await.unwrap();
        timeout(Duration::from_secs(5), echo(&*new))
            .await
            .unwrap()
            .unwrap();
        let again = dial(&home.transport, &its).await.unwrap();
        assert!(Arc::ptr_eq(&new, &again));
        assert!(new.replaced().now_or_never().is_none());

        home.transport.pool.sweep(Duration::ZERO);
        // Whoever dialed closes what it does not use.
        assert_eq!(old.open().await.is_err(), home_dialed);
    }
}

#[tokio::test]
async fn a_removed_node_is_heard_no_more_on_a_connection_that_others_opened() {
    let of_home = new_fleet();
    let home = start(&of_home, HOME).await;
    // Home has not heard yet that the attic is gone.
    let of_attic = new_fleet();
    let attic = start(&of_attic, ATTIC).await;
    let to_attic = dial(&home.transport, &attic.addr).await.unwrap();
    let to_home = dial(&attic.transport, &nowhere(HOME)).await.unwrap();
    echo(&*to_attic).await.unwrap();
    echo(&*to_home).await.unwrap();

    of_home.bury(Removed::Node(node(ATTIC)));
    ends(&*to_home).await;
    assert!(dial(&attic.transport, &nowhere(HOME)).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn nodes_that_dial_each_other_at_once_both_get_through() {
    let fleet = new_fleet();
    for _ in 0..10 {
        let home = start(&fleet, HOME).await;
        let attic = start(&fleet, ATTIC).await;
        let (to_attic, to_home) = tokio::join!(
            dial(&home.transport, &attic.addr),
            dial(&attic.transport, &home.addr),
        );
        echo(&*to_attic.unwrap()).await.unwrap();
        echo(&*to_home.unwrap()).await.unwrap();
    }
}

#[tokio::test]
async fn a_node_without_an_address_takes_no_direct_connection() {
    let fleet = new_fleet();
    let closed = IrohConfig {
        bind: None,
        ..config(HOME)
    };
    let home = IrohTransport::bind(closed, Arc::new(NoHello), Some(fleet.admission()))
        .await
        .unwrap();
    let mut to = addr(HOME, transport_key(HOME), &[]);
    let ports = home.bound().await;
    let port = ports.iter().find(|address| address.is_ipv4()).unwrap();
    to.direct = vec![([127, 0, 0, 1], port.port()).into()];
    let attic = start(&fleet, ATTIC).await;
    let dialed = timeout(Duration::from_secs(1), dial(&attic.transport, &to)).await;
    assert!(dialed.is_err(), "it got an answer");
    // It can still dial out.
    dial(&home, &attic.addr).await.unwrap();
}

#[tokio::test]
async fn the_listener_says_who_opened_a_stream() {
    let fleet = new_fleet();
    let home = IrohTransport::bind(config(HOME), Arc::new(NoHello), Some(fleet.admission()))
        .await
        .unwrap();
    let mut to = addr(HOME, transport_key(HOME), &[]);
    to.direct = home.bound().await;
    let laptop = client(fleet.device(LAPTOP)).await;
    let connection = dial(&laptop, &to).await.unwrap();
    let mut stream = connection.open().await.unwrap();
    stream.write_all(b"x").await.unwrap();

    let listener = home.listener();
    let incoming = listener.accept().await.unwrap();
    assert_eq!(
        incoming.peer,
        PeerIdentity::Endpoint {
            key: transport_key(99),
            admitted: Admitted::Signer(device(LAPTOP)),
        }
    );
    home.close().await;
    assert!(listener.accept().await.is_none());
}

/// A command of a person ends with this, also while one of the nodes is off.
#[tokio::test]
async fn a_peer_that_does_not_answer_holds_up_no_end() {
    let fleet = new_fleet();
    let home = start(&fleet, HOME).await;
    let off = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut attic = addr(ATTIC, transport_key(ATTIC), &[]);
    attic.direct = vec![off.local_addr().unwrap()];
    let laptop = client(fleet.device(LAPTOP)).await;
    dial(&laptop, &home.addr).await.unwrap();
    let dialer = laptop.dialer();
    let dialing = tokio::spawn(async move { dialer.dial(&attic).await.map(drop) });
    sleep(Duration::from_millis(200)).await;
    assert!(!dialing.is_finished());
    let began = Instant::now();
    laptop.close().await;
    let took = began.elapsed();
    assert!(took < Duration::from_secs(1), "{took:?}");
}

#[tokio::test]
async fn strangers_are_told_why_they_may_not_enter() {
    let fleet = new_fleet();
    let home = start(&fleet, HOME).await;

    let stranger = client(NoHello).await;
    let reason = refusal(dial(&stranger, &home.addr).await);
    assert!(reason.contains("endpoint key"), "{reason}");

    let mut late = fleet.device(LAPTOP);
    late.clock = -300_000;
    let reason = refusal(dial(&client(late).await, &home.addr).await);
    assert!(reason.contains("clock"), "{reason}");

    let mut elsewhere = fleet.device(LAPTOP);
    elsewhere.audience = Some(HelloAudience::Node(node(ATTIC)));
    refusal(dial(&client(elsewhere).await, &home.addr).await);

    // A device that nobody added.
    refusal(dial(&client(fleet.device(77)).await, &home.addr).await);
}

async fn endpoint(n: u8) -> Endpoint {
    let builder = Endpoint::builder(presets::Minimal)
        .secret_key([n; 32].into())
        .relay_mode(RelayMode::Disabled)
        .alpns(vec![ALPN.to_vec()])
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0");
    builder.unwrap().bind().await.unwrap()
}

fn address(of: &Endpoint) -> EndpointAddr {
    let direct = of.bound_sockets().into_iter().map(TransportAddr::Ip);
    EndpointAddr::from_parts(of.id(), direct)
}

/// The end of the stream would tell the peer nothing if it came first. Which one does is a race if
/// `receive` leaves the order to chance, so one try shows little.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_comes_before_the_end_of_the_greeting() {
    let fleet = new_fleet();
    let (home, stranger) = (endpoint(HOME).await, endpoint(99).await);
    let to = address(&home);
    let (admission, me) = (fleet.admission(), transport_key(HOME));
    for _ in 0..100 {
        let (accepted, connection) = tokio::join!(
            async { home.accept().await.unwrap().await.unwrap() },
            async { stranger.connect(to.clone(), ALPN).await.unwrap() },
        );
        let (told, refused) = tokio::join!(
            greeting::introduce(&connection, None),
            greeting::receive(&accepted, &me, &*admission),
        );
        let said = refused.map(|_| ()).unwrap_err();
        let told = told.unwrap_err();
        assert!(
            matches!(&told, DialError::NotAdmitted(reason) if *reason == said),
            "{told:?}"
        );
    }
}

/// Dropping the stream ends it, so `receive` has to say why before that.
#[tokio::test(flavor = "multi_thread")]
async fn a_removed_peer_hears_why_on_a_stream_that_nobody_took() {
    let fleet = new_fleet();
    let (home, attic) = (endpoint(HOME).await, endpoint(ATTIC).await);
    let to = address(&home);
    let (admission, me) = (fleet.admission(), transport_key(HOME));
    let (accepted, connection) = tokio::join!(
        async { home.accept().await.unwrap().await.unwrap() },
        async { attic.connect(to, ALPN).await.unwrap() },
    );
    let (told, visit) = tokio::join!(
        greeting::introduce(&connection, None),
        greeting::receive(&accepted, &me, &*admission),
    );
    told.unwrap();
    let visit = visit.map_err(|reason| panic!("{reason}")).unwrap();

    let (_door, sender) = Door::new();
    let mut streams = Vec::new();
    for _ in 0..=sender.max_capacity() {
        let (mut send, receive) = connection.open_bi().await.unwrap();
        send.write_all(b"x").await.unwrap();
        streams.push((send, receive));
    }
    let host = Host::new(me, admission, sender.clone());
    let remove = async {
        while sender.capacity() > 0 {
            sleep(Duration::from_millis(10)).await;
        }
        // For the last stream, which finds the door full.
        sleep(Duration::from_millis(100)).await;
        fleet.bury(Removed::Node(node(ATTIC)));
    };
    let (gone, ()) = tokio::join!(host.receive(&accepted, &visit), remove);
    assert!(gone.is_err());
    let (_, last) = streams.last_mut().unwrap();
    let end = timeout(Duration::from_secs(5), last.read_to_end(1)).await;
    let end = format!("{:?}", end.unwrap());
    assert!(end.contains("no longer a member"), "{end}");
}

#[tokio::test]
async fn an_invite_reaches_only_the_home_node() {
    let fleet = new_fleet();
    let home = start(&fleet, HOME).await;
    let attic = start(&fleet, ATTIC).await;
    let guest = client(fleet.invited(50, HOUR)).await;
    refusal(dial(&guest, &attic.addr).await);
    let connection = dial(&guest, &home.addr).await.unwrap();
    echo(&*connection).await.unwrap();

    let invite = Removed::Invite(InviteGrant::id_of(&key(50).public()));
    fleet.bury(invite);
    ends(&*connection).await;
}

#[tokio::test]
async fn an_invited_peer_leaves_when_its_invite_ends() {
    let fleet = new_fleet();
    let home = start(&fleet, HOME).await;
    let guest = client(fleet.invited(51, berth_types::Millis(2_000))).await;
    let connection = dial(&guest, &home.addr).await.unwrap();
    echo(&*connection).await.unwrap();
    ends(&*connection).await;
}

async fn ends(connection: &dyn Connection) {
    let end = async {
        while echo(connection).await.is_ok() {
            sleep(Duration::from_millis(50)).await;
        }
    };
    timeout(Duration::from_secs(5), end).await.unwrap();
}

#[tokio::test]
async fn a_revoked_device_loses_its_connection_and_gets_no_other() {
    let fleet = new_fleet();
    let home = start(&fleet, HOME).await;
    let laptop = client(fleet.device(LAPTOP)).await;
    let connection = dial(&laptop, &home.addr).await.unwrap();
    let mut open = connection.open().await.unwrap();
    open.write_all(b"x").await.unwrap();
    assert_eq!(open.read_u8().await.unwrap(), b'x');

    fleet.bury(Removed::Key(device(LAPTOP)));
    let end = timeout(Duration::from_secs(5), open.read_u8()).await;
    let end = format!("{:?}", end.unwrap().unwrap_err());
    assert!(end.contains("no longer a member"), "{end}");
    let why = connection.refusal().unwrap();
    assert!(is_not_a_member(&why), "{why}");
    refusal(dial(&laptop, &home.addr).await);
}

#[tokio::test]
async fn another_node_at_the_address_is_not_taken_for_the_right_one() {
    let fleet = new_fleet();
    let home = start(&fleet, HOME).await;
    let laptop = client(fleet.device(LAPTOP)).await;
    let mut to = addr(ATTIC, transport_key(ATTIC), &[]);
    to.direct = home.addr.direct.clone();
    let dialed = dial(&laptop, &to).await.map(|_| ());
    assert!(matches!(dialed, Err(DialError::WrongPeer)), "{dialed:?}");
}

#[tokio::test]
async fn a_node_with_another_protocol_is_not_taken_for_another_node() {
    let fleet = new_fleet();
    let foreign = Endpoint::builder(presets::Minimal)
        .secret_key([ATTIC; 32].into())
        .relay_mode(RelayMode::Disabled)
        .alpns(vec![b"berth/2".to_vec()])
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .bind()
        .await
        .unwrap();
    let accepting = foreign.clone();
    tokio::spawn(async move {
        while let Some(incoming) = accepting.accept().await {
            let _ = incoming.await;
        }
    });
    let mut to = addr(ATTIC, transport_key(ATTIC), &[]);
    to.direct = foreign.bound_sockets();
    let laptop = client(fleet.device(LAPTOP)).await;
    let error = dial(&laptop, &to).await.map(|_| ()).unwrap_err();
    assert!(error.to_string().contains("another version"), "{error:?}");
    foreign.close().await;
}

#[tokio::test]
async fn callers_of_a_node_that_is_gone_do_not_wait_in_line() {
    let fleet = new_fleet();
    let laptop = client(fleet.device(LAPTOP)).await;
    // The socket stays open and never answers.
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut to = addr(ATTIC, transport_key(ATTIC), &[]);
    to.direct = vec![silent.local_addr().unwrap()];

    let began = Instant::now();
    let hasty = timeout(Duration::from_secs(10), dial(&laptop, &to));
    let (hasty, patient) = tokio::join!(hasty, dial(&laptop, &to));
    assert!(hasty.is_err());
    let patient = patient.map(|_| ());
    assert!(matches!(patient, Err(DialError::Timeout)), "{patient:?}");
    // Twice in a row, or once more after the hasty one, would take 25 s and more.
    assert!(began.elapsed() < Duration::from_secs(24));

    // The next caller tries again, and with an address that works.
    let attic = start(&fleet, ATTIC).await;
    let (wrong, right) = tokio::join!(dial(&laptop, &to), dial(&laptop, &attic.addr));
    assert!(wrong.is_ok() || matches!(wrong, Err(DialError::Timeout)));
    echo(&*right.unwrap()).await.unwrap();
}

#[tokio::test]
async fn a_relay_that_is_off_is_named() {
    let off = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", off.local_addr().unwrap());
    drop(off);
    let relays = [url.parse().unwrap()];
    let laptop = client(NoHello).await;
    let link = laptop.links.ready(&relays).await;
    sleep(Duration::from_secs(1)).await;
    let trouble = relay_trouble(&link, &relays).unwrap();
    assert!(trouble.contains(&url), "{trouble}");
}

#[tokio::test]
async fn relay_only_uses_no_address_of_the_node() {
    let fleet = new_fleet();
    let home = start(&fleet, HOME).await;
    let mut config = config(99);
    config.paths = PathPolicy::RelayOnly;
    let laptop = IrohTransport::bind(config, Arc::new(fleet.device(LAPTOP)), None)
        .await
        .unwrap();
    assert!(laptop.bound().await.is_empty());
    let dialed = dial(&laptop, &home.addr).await.map(|_| ());
    assert!(
        matches!(dialed, Err(DialError::Unreachable(_))),
        "{dialed:?}"
    );
}

#[test]
fn the_source_with_most_strangers_makes_room() {
    let strangers = Arc::<Strangers>::default();
    let first = strangers.enter(Source::V4([10, 0, 0, 1]));
    let mut flood: Vec<_> = (1..STRANGERS)
        .map(|_| strangers.enter(Source::V6([1; 8])))
        .collect();
    let is_gone = |stranger: &mut crate::listen::Stranger| stranger.gone().now_or_never().is_some();
    assert!(!flood.iter_mut().any(is_gone));
    let mut late: Vec<_> = (0..3)
        .map(|n| strangers.enter(Source::V4([10, 0, 1, n])))
        .collect();
    let gone: Vec<_> = flood.iter_mut().map(is_gone).collect();
    assert_eq!(gone.iter().position(|gone| !gone), Some(3), "the oldest go");
    assert_eq!(gone.iter().filter(|gone| **gone).count(), 3);
    late.push(first);
    assert!(!late.iter_mut().any(is_gone));

    // Whoever has introduced itself takes no room.
    drop(flood);
    let mut more: Vec<_> = (0..STRANGERS - 4)
        .map(|_| strangers.enter(Source::V6([2; 8])))
        .collect();
    assert!(!more.iter_mut().chain(&mut late).any(is_gone));
}

#[tokio::test(flavor = "multi_thread")]
async fn connections_that_never_say_who_they_are_keep_nobody_out() {
    let fleet = new_fleet();
    let home = start(&fleet, HOME).await;
    let direct = home.addr.direct.iter().copied().map(TransportAddr::Ip);
    let key = iroh::PublicKey::from_bytes(&home.addr.transport_key).unwrap();
    let to = EndpointAddr::from_parts(key, direct);
    let flood = endpoint(98).await;
    let mut mute = Vec::new();
    for _ in 0..STRANGERS + 20 {
        mute.push(flood.connect(to.clone(), ALPN).await.unwrap());
    }
    let laptop = client(fleet.device(LAPTOP)).await;
    echo(&*dial(&laptop, &home.addr).await.unwrap())
        .await
        .unwrap();
    let left = (mute.iter()).filter(|connection| connection.close_reason().is_none());
    assert!(left.count() < STRANGERS);
}

#[tokio::test]
async fn an_idle_connection_is_closed_and_one_in_use_is_not() {
    let fleet = new_fleet();
    let home = start(&fleet, HOME).await;
    let laptop = client(fleet.device(LAPTOP)).await;
    let connection = dial(&laptop, &home.addr).await.unwrap();
    let stream = connection.open().await.unwrap();
    laptop.pool.sweep(Duration::ZERO);
    echo(&*connection).await.unwrap();

    drop(stream);
    laptop.pool.sweep(Duration::from_secs(60));
    echo(&*connection).await.unwrap();
    laptop.pool.sweep(Duration::ZERO);
    assert!(connection.open().await.is_err());

    let again = dial(&laptop, &home.addr).await.unwrap();
    assert!(!Arc::ptr_eq(&connection, &again));
    echo(&*again).await.unwrap();
}

#[tokio::test]
async fn a_peer_that_speaks_something_else_is_refused_at_once() {
    let fleet = new_fleet();
    let home = start(&fleet, HOME).await;
    let endpoint = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .unwrap();
    let direct = home.addr.direct.iter().copied();
    let to = EndpointAddr::from_parts(
        iroh::PublicKey::from_bytes(&home.addr.transport_key).unwrap(),
        direct.map(TransportAddr::Ip),
    );
    let connection = endpoint.connect(to, ALPN).await.unwrap();
    let (mut send, _receive) = connection.open_bi().await.unwrap();
    send.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
    let reason = timeout(Duration::from_secs(2), connection.closed())
        .await
        .unwrap()
        .to_string();
    assert!(reason.contains("not a greeting"), "{reason}");
    endpoint.close().await;
}
