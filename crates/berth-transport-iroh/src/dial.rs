use std::{
    collections::HashMap,
    io,
    net::SocketAddr,
    sync::{Arc, Mutex, PoisonError, Weak},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use berth_fleet_core::{Admitted, HelloAudience, NodeAddr};
use berth_transport::{ALPN, BoxIo, Connection, DialError, Dialer, PathInfo, PeerIdentity};
use berth_types::NodeId;
use futures_util::{FutureExt as _, future::Shared};
use iroh::{
    EndpointAddr, PublicKey, RelayUrl, TransportAddr,
    endpoint::{
        ConnectError, ConnectOptions, ConnectWithOptsError, ConnectingError, ConnectionError,
        VarInt,
    },
};
use tokio::{
    sync::oneshot,
    task::JoinSet,
    time::{interval, sleep},
};

use crate::{
    DONE, PathPolicy, REFUSED, greeting,
    link::{Link, Links, Settings, refused_by_relays, relay_trouble, transport_config, usable},
    listen::Host,
    stream::{Stream, Usage},
};

/// iroh tries every path at once, and gives up by itself later than any caller would.
const DIAL_TIMEOUT: Duration = Duration::from_secs(15);

const RELAY_PATIENCE: Duration = Duration::from_secs(4);

/// How long a dial goes on after the node has dialed this one. That node then knows that it was
/// admitted. Two nodes that dial each other at once would otherwise both give up.
const CROSSING: Duration = Duration::from_secs(2);

/// Longer than the pauses of somebody who types commands.
const IDLE: Duration = Duration::from_secs(120);
const SWEEP: Duration = Duration::from_secs(15);

/// Codes of a TLS alert that this end raised, because the other one could not prove the key.
const TLS_ALERTS: std::ops::Range<u64> = 0x100..0x200;

/// The alert of a peer that speaks none of the protocols that it was offered.
const NO_COMMON_PROTOCOL: u64 = 0x100 + 120;

pub(crate) fn closed(error: &ConnectionError) -> DialError {
    match error {
        ConnectionError::ApplicationClosed(close) if close.error_code == REFUSED => {
            DialError::NotAdmitted(String::from_utf8_lossy(&close.reason).into_owned())
        }
        ConnectionError::ConnectionClosed(close)
            if u64::from(close.error_code) == NO_COMMON_PROTOCOL =>
        {
            DialError::Unreachable("it runs another version of berth".into())
        }
        ConnectionError::TransportError(error) if TLS_ALERTS.contains(&error.code.into()) => {
            DialError::WrongPeer
        }
        ConnectionError::TimedOut => DialError::Timeout,
        other => DialError::Unreachable(other.to_string()),
    }
}

fn failed(error: &ConnectError) -> DialError {
    match error {
        ConnectError::Connection { source, .. }
        | ConnectError::Connecting {
            source: ConnectingError::ConnectionError { source, .. },
            ..
        } => closed(source),
        other => DialError::Unreachable(format!("{other:#}")),
    }
}

/// Everybody who waits for a connection gets the same one, or the same error.
type Outcome = Result<Arc<Peer>, Arc<DialError>>;

enum Slot {
    Dialing {
        to: NodeAddr,
        outcome: Shared<oneshot::Receiver<Outcome>>,
    },
    Open(Arc<Peer>),
}

/// By endpoint key.
#[derive(Default)]
struct Slots(Mutex<HashMap<[u8; 32], Slot>>);

impl Peer {
    fn is_open(&self) -> bool {
        self.connection.close_reason().is_none()
    }

    /// Whether nobody needs the connection any more, which is then closed.
    fn ends(&self, idle: Duration) -> bool {
        // Only the node that dialed knows whether both use it.
        let is_idle = !self.is_theirs && self.usage.retire(idle);
        if is_idle {
            self.connection.close(DONE, b"idle");
        }
        is_idle || !self.is_open()
    }
}

impl Slots {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<[u8; 32], Slot>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(crate) struct Pool {
    links: Arc<Links>,
    /// Absent if this endpoint accepts nothing. The listener ends with the last owner of its host.
    host: Option<Weak<Host>>,
    slots: Arc<Slots>,
    /// Connections that this end opened, to nodes that have dialed it since.
    replaced: Mutex<Vec<Arc<Peer>>>,
    /// A dial goes on when the caller who began it gives up, and then takes the streams that the
    /// peer opens. It ends with the pool.
    dials: Mutex<JoinSet<()>>,
}

impl Pool {
    pub(crate) fn new(links: Arc<Links>, host: Option<Weak<Host>>) -> Self {
        Self {
            links,
            host,
            slots: Arc::default(),
            replaced: Mutex::default(),
            dials: Mutex::default(),
        }
    }

    pub(crate) async fn close_idle(&self) {
        let mut ticks = interval(SWEEP);
        loop {
            ticks.tick().await;
            self.sweep(IDLE);
        }
    }

    pub(crate) fn sweep(&self, idle: Duration) {
        self.slots.lock().retain(|_, slot| {
            let Slot::Open(peer) = slot else { return true };
            !peer.ends(idle)
        });
        self.replaced().retain(|peer| !peer.ends(idle));
    }

    fn replaced(&self) -> std::sync::MutexGuard<'_, Vec<Arc<Peer>>> {
        self.replaced.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_outdated(&self, peer: &Peer, to: &NodeAddr) -> bool {
        let host = self.host.as_ref().and_then(Weak::upgrade);
        host.is_some_and(|host| host.has_dialed_since(to.node, &to.transport_key, peer.since))
    }

    fn dials(&self) -> std::sync::MutexGuard<'_, JoinSet<()>> {
        self.dials.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn close(&self) {
        self.dials().abort_all();
        for (_, slot) in self.slots.lock().drain() {
            if let Slot::Open(peer) = slot {
                peer.connection.close(DONE, b"");
            }
        }
        for peer in self.replaced().drain(..) {
            peer.connection.close(DONE, b"");
        }
    }

    /// Whoever calls this puts the result in the node's slot before it unlocks the slots.
    fn start(&self, to: &NodeAddr) -> Shared<oneshot::Receiver<Outcome>> {
        let (tell, outcome) = oneshot::channel();
        let (links, slots, to) = (self.links.clone(), self.slots.clone(), to.clone());
        let host = self.host.as_ref().and_then(Weak::upgrade);
        let mut dials = self.dials();
        while dials.try_join_next().is_some() {}
        dials.spawn(async move {
            let outcome = reach(&links, host.as_ref(), &to).await;
            let outcome = outcome.map(Arc::new).map_err(Arc::new);
            match &outcome {
                Ok(peer) => {
                    let slot = Slot::Open(peer.clone());
                    slots.lock().insert(to.transport_key, slot);
                }
                Err(_) => drop(slots.lock().remove(&to.transport_key)),
            }
            // Nobody may be waiting any more.
            let _ = tell.send(outcome.clone());
            if let (Some(host), Ok(peer)) = (host, outcome)
                && !peer.is_theirs
            {
                host.receive_dialed(&peer.connection, &peer.usage).await;
            }
        });
        outcome.shared()
    }
}

#[async_trait]
impl Dialer for Pool {
    async fn dial(&self, to: &NodeAddr) -> Result<Arc<dyn Connection>, DialError> {
        loop {
            let (is_same, outcome) = {
                let mut slots = self.slots.lock();
                match slots.get(&to.transport_key) {
                    Some(Slot::Open(peer)) if peer.is_open() && !self.is_outdated(peer, to) => {
                        return Ok(peer.clone());
                    }
                    // A dial that panicked left its slot behind.
                    Some(Slot::Dialing { to: other, outcome })
                        if !matches!(outcome.peek(), Some(Err(_))) =>
                    {
                        (other == to, outcome.clone())
                    }
                    slot => {
                        if let Some(Slot::Open(peer)) = slot
                            && !peer.is_theirs
                        {
                            self.replaced().push(peer.clone());
                        }
                        let outcome = self.start(to);
                        let slot = Slot::Dialing {
                            to: to.clone(),
                            outcome: outcome.clone(),
                        };
                        slots.insert(to.transport_key, slot);
                        (true, outcome)
                    }
                }
            };
            match outcome.await {
                Ok(Ok(peer)) => return Ok(peer),
                Ok(Err(error)) if is_same => return Err(copy(&error)),
                // The addresses that this caller knows may work.
                Ok(Err(_)) => {}
                Err(_) => return Err(DialError::Unreachable("the transport is closed".into())),
            }
        }
    }
}

/// `io::Error` cannot be cloned.
fn copy(error: &DialError) -> DialError {
    match error {
        DialError::Unreachable(why) => DialError::Unreachable(why.clone()),
        DialError::WrongPeer => DialError::WrongPeer,
        DialError::NotAdmitted(why) => DialError::NotAdmitted(why.clone()),
        DialError::Timeout => DialError::Timeout,
        DialError::Config(why) => DialError::Config(why.clone()),
        DialError::Io(error) => io::Error::new(error.kind(), error.to_string()).into(),
    }
}

/// The ways to a node that may be used from here.
fn ways(links: &Links, to: &NodeAddr) -> Result<(Vec<RelayUrl>, Vec<SocketAddr>), DialError> {
    let settings = links.settings();
    let relays = if to.relays.is_empty() {
        usable(&links.configured())
    } else {
        settings.names.add(&to.relays);
        usable(&to.relays)
    };
    let (direct, why) = match settings.paths {
        PathPolicy::Any => (
            to.direct.clone(),
            "neither an address nor a relay is known for it",
        ),
        PathPolicy::RelayOnly => (Vec::new(), "no relay is known, and only relays may be used"),
    };
    if relays.is_empty() && direct.is_empty() {
        return Err(DialError::Unreachable(why.into()));
    }
    Ok((relays, direct))
}

/// Dials the node, unless it has dialed this one: a node without an address may have no other way.
/// And iroh begins a second connection to a peer only on the path that it chose for the first one,
/// but from whichever of this node's addresses the kernel picks.
async fn reach(links: &Links, host: Option<&Arc<Host>>, to: &NodeAddr) -> Result<Peer, DialError> {
    let Some(host) = host else {
        return connect(links, None, to).await;
    };
    let from_it = || host.connection_from(to.node, &to.transport_key);
    let theirs = async |(connection, since)| Peer {
        connection,
        since,
        is_theirs: true,
        identity: identity(to),
        host: Some(Arc::downgrade(host)),
        usage: Usage::new(),
        _link: links.current().await,
    };
    let mut arrivals = host.arrivals();
    if let Some(connection) = from_it() {
        return Ok(theirs(connection).await);
    }
    let dialed_us = async {
        while arrivals.changed().await.is_ok() {
            if from_it().is_some() {
                sleep(CROSSING).await;
            }
            if let Some(connection) = from_it() {
                return connection;
            }
        }
        std::future::pending().await
    };
    tokio::select! {
        dialed = connect(links, Some(host), to) => dialed,
        connection = dialed_us => Ok(theirs(connection).await),
    }
}

fn identity(to: &NodeAddr) -> PeerIdentity {
    PeerIdentity::Endpoint {
        key: to.transport_key,
        admitted: Admitted::Node(to.node),
    }
}

async fn connect(
    links: &Links,
    host: Option<&Arc<Host>>,
    to: &NodeAddr,
) -> Result<Peer, DialError> {
    let (relays, direct) = ways(links, to)?;
    let key = PublicKey::from_bytes(&to.transport_key)
        .map_err(|_| DialError::Config("the node's endpoint key is not a key".into()))?;
    let link = links.ready(&relays).await;
    let only_relays = direct.is_empty();
    let addresses = relays
        .iter()
        .cloned()
        .map(TransportAddr::Relay)
        .chain(direct.into_iter().map(TransportAddr::Ip));
    let address = EndpointAddr::from_parts(key, addresses);
    let dialed = tokio::select! {
        dialed = greet(links.settings(), &link, address, to.node) => dialed,
        // Waiting longer helps only if there is another way.
        reason = refused_by_relays(&link, RELAY_PATIENCE), if only_relays => {
            Err(DialError::NotAdmitted(reason))
        }
        () = sleep(DIAL_TIMEOUT) => Err(DialError::Timeout),
    };
    let connection = dialed.map_err(|error| match (error, relay_trouble(&link, &relays)) {
        (DialError::Timeout, Some(trouble)) => DialError::Unreachable(trouble),
        (error, _) => error,
    })?;
    Ok(Peer {
        connection,
        since: Instant::now(),
        is_theirs: false,
        identity: identity(to),
        host: host.map(Arc::downgrade),
        usage: Usage::new(),
        _link: link,
    })
}

async fn greet(
    settings: &Settings,
    link: &Link,
    address: EndpointAddr,
    node: NodeId,
) -> Result<iroh::endpoint::Connection, DialError> {
    let options =
        ConnectOptions::new().with_transport_config(transport_config(VarInt::from_u32(0)));
    let connecting = link.endpoint().connect_with_opts(address, ALPN, options);
    let connecting = connecting.await.map_err(|error| match error {
        ConnectWithOptsError::SelfConnect { .. } => {
            DialError::Config("a node does not dial itself".into())
        }
        other => DialError::Unreachable(format!("{other:#}")),
    })?;
    let connection = connecting.await.map_err(|error| failed(&error.into()))?;
    let hello = (settings.hello).hello(&settings.id(), HelloAudience::Node(node));
    greeting::introduce(&connection, hello.as_ref()).await?;
    Ok(connection)
}

struct Peer {
    connection: iroh::endpoint::Connection,
    since: Instant,
    /// Whether the node dialed this one. It closes the connection when neither uses it.
    is_theirs: bool,
    identity: PeerIdentity,
    /// See [`Pool::host`].
    host: Option<Weak<Host>>,
    usage: Usage,
    /// Closing the endpoint would close the connection.
    _link: Arc<Link>,
}

#[async_trait]
impl Connection for Peer {
    fn peer(&self) -> &PeerIdentity {
        &self.identity
    }

    async fn open(&self) -> io::Result<BoxIo> {
        let in_use = self.usage.enter().ok_or(io::ErrorKind::NotConnected)?;
        let (send, receive) = self.connection.open_bi().await?;
        Ok(Box::new(Stream {
            send,
            receive,
            _in_use: Some(in_use),
        }))
    }

    async fn replaced(&self) {
        let host = || self.host.as_ref().and_then(Weak::upgrade);
        let (Some(node), Some(mut arrivals)) =
            (self.identity.node(), host().map(|host| host.arrivals()))
        else {
            return std::future::pending().await;
        };
        let key = self.connection.remote_id();
        while !host().is_some_and(|host| host.has_dialed_since(node, key.as_bytes(), self.since)) {
            if arrivals.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }

    fn refusal(&self) -> Option<String> {
        match closed(&self.connection.close_reason()?) {
            DialError::NotAdmitted(why) => Some(why),
            _ => None,
        }
    }

    fn path(&self) -> PathInfo {
        let paths = self.connection.paths();
        let path = paths.iter().find(|path| path.is_selected());
        match path
            .or_else(|| paths.iter().next())
            .as_ref()
            .map(|path| path.remote_addr())
        {
            Some(TransportAddr::Relay(url)) => PathInfo::Relay {
                url: url.to_string(),
            },
            _ => PathInfo::Direct,
        }
    }
}
