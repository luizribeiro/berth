use std::{
    collections::{BTreeMap, HashMap},
    net::IpAddr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use berth_fleet_core::Admitted;
use berth_transport::{Incoming, Listener, PeerAdmission, PeerIdentity, Visit};
use berth_types::NodeId;
use iroh::{
    Endpoint,
    endpoint::{Connection, IncomingAddr, WeakConnectionHandle},
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time::{MissedTickBehavior, interval, timeout},
};

use crate::{
    DONE, REFUSED, greeting,
    link::MAX_STREAMS,
    stream::{Stream, Usage},
};

/// Connections whose peer has not introduced itself yet. A flood of them must not take much.
pub(crate) const STRANGERS: usize = 256;

/// From here on a peer first has to show that it receives at the address it claims.
const CROWDED: usize = STRANGERS / 4;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Enough for a script that starts a command every second and never says goodbye.
const CONNECTIONS_PER_PEER: usize = 256;

/// Streams that nobody has taken yet. The peers of the others wait.
const WAITING: usize = 64;

/// How long a removed peer may go on.
const RECHECK: Duration = Duration::from_secs(1);

/// Where admitted streams arrive.
pub(crate) struct Door(tokio::sync::Mutex<mpsc::Receiver<Incoming>>);

impl Door {
    pub(crate) fn new() -> (Self, mpsc::Sender<Incoming>) {
        let (sender, receiver) = mpsc::channel(WAITING);
        (Self(receiver.into()), sender)
    }
}

#[async_trait]
impl Listener for Door {
    async fn accept(&self) -> Option<Incoming> {
        self.0.lock().await.recv().await
    }
}

/// Where a peer can have any number of endpoint keys for nothing.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum Source {
    V4([u8; 4]),
    /// The part of an address that a host does not choose by itself.
    V6([u8; 8]),
    Relay(String),
    Other,
}

impl From<&IncomingAddr> for Source {
    fn from(address: &IncomingAddr) -> Self {
        match address {
            IncomingAddr::Ip(address) => match address.ip().to_canonical() {
                IpAddr::V4(ip) => Self::V4(ip.octets()),
                IpAddr::V6(ip) => {
                    let [a, b, c, d, e, f, g, h, ..] = ip.octets();
                    Self::V6([a, b, c, d, e, f, g, h])
                }
            },
            IncomingAddr::Relay { url, .. } => Self::Relay(url.to_string()),
            _ => Self::Other,
        }
    }
}

/// The peers that have not said who they are, in the order in which they came.
#[derive(Default)]
pub(crate) struct Strangers(Mutex<Waiting>);

#[derive(Default)]
struct Waiting {
    next: u64,
    /// Dropping the sender sends the peer away.
    peers: BTreeMap<u64, (Source, oneshot::Sender<()>)>,
}

impl Strangers {
    fn waiting(&self) -> MutexGuard<'_, Waiting> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn len(&self) -> usize {
        self.waiting().peers.len()
    }

    /// If there are too many, the oldest one of the source that has most of them has to go. A peer
    /// that means it says who it is within moments.
    pub(crate) fn enter(self: &Arc<Self>, source: Source) -> Stranger {
        let mut waiting = self.waiting();
        if waiting.peers.len() >= STRANGERS {
            let mut sources = HashMap::<_, (usize, u64)>::new();
            for (number, (source, _)) in waiting.peers.iter().rev() {
                let (count, oldest) = sources.entry(source).or_default();
                *count += 1;
                *oldest = *number;
            }
            let most = (sources.into_values()).max_by_key(|(count, _)| *count);
            if let Some((_, oldest)) = most {
                waiting.peers.remove(&oldest);
            }
        }
        let number = waiting.next;
        waiting.next += 1;
        let (keep, gone) = oneshot::channel();
        waiting.peers.insert(number, (source, keep));
        Stranger {
            strangers: self.clone(),
            number,
            gone,
        }
    }
}

pub(crate) struct Stranger {
    strangers: Arc<Strangers>,
    number: u64,
    gone: oneshot::Receiver<()>,
}

impl Stranger {
    /// Ends when somebody else needs the place.
    pub(crate) async fn gone(&mut self) {
        let _ = (&mut self.gone).await;
    }
}

impl Drop for Stranger {
    fn drop(&mut self) {
        self.strangers.waiting().peers.remove(&self.number);
    }
}

/// Accepts connections until the endpoint closes.
pub(crate) async fn run(endpoint: Endpoint, only_relayed: bool, host: Arc<Host>) {
    let strangers = Arc::<Strangers>::default();
    let mut connections = JoinSet::new();
    loop {
        let incoming = tokio::select! {
            incoming = endpoint.accept() => incoming,
            Some(_) = connections.join_next() => continue,
        };
        let Some(incoming) = incoming else { break };
        if only_relayed && !matches!(incoming.remote_addr(), IncomingAddr::Relay { .. }) {
            // A refusal would end the attempt, which goes on through the relay.
            incoming.ignore();
            continue;
        }
        if strangers.len() >= CROWDED && !incoming.remote_addr_validated() {
            // Fails only for an address that is validated.
            let _ = incoming.retry();
            continue;
        }
        let mut stranger = strangers.enter(Source::from(&incoming.remote_addr()));
        let host = host.clone();
        connections.spawn(async move {
            let handshake = tokio::select! {
                handshake = timeout(HANDSHAKE_TIMEOUT, incoming) => handshake,
                () = stranger.gone() => return,
            };
            let Ok(Ok(connection)) = handshake else {
                return;
            };
            let greeting = tokio::select! {
                greeting = greeting::receive(&connection, &host.key, &*host.admit) => greeting,
                () = stranger.gone() => {
                    connection.close(DONE, b"too many others wait to say who they are");
                    return;
                }
            };
            drop(stranger);
            let end = match greeting {
                Ok(visit) => host.receive(&connection, &visit).await,
                Err(reason) => Err(reason),
            };
            match end {
                Ok(()) => connection.close(DONE, b""),
                // Whoever refused the peer has told it.
                Err(reason) => {
                    let peer = connection.remote_id();
                    tracing::info!(%peer, reason, "refused a peer");
                }
            }
        });
    }
}

pub(crate) struct Host {
    key: [u8; 32],
    admit: Arc<dyn PeerAdmission>,
    door: mpsc::Sender<Incoming>,
    peers: Mutex<HashMap<PeerId, usize>>,
    /// The connections of nodes that dialed this one, the latest last.
    nodes: watch::Sender<Vec<Arrival>>,
}

struct Arrival {
    node: NodeId,
    connection: WeakConnectionHandle,
    at: Instant,
}

/// A device or a token may use many endpoint keys, one for each of its processes.
type PeerId = String;

impl Host {
    pub(crate) fn new(
        key: [u8; 32],
        admit: Arc<dyn PeerAdmission>,
        door: mpsc::Sender<Incoming>,
    ) -> Self {
        Self {
            key,
            admit,
            door,
            peers: Mutex::default(),
            nodes: watch::Sender::default(),
        }
    }

    /// The latest connection by which the node dialed this one, if it is still open.
    pub(crate) fn connection_from(
        &self,
        node: NodeId,
        key: &[u8; 32],
    ) -> Option<(Connection, Instant)> {
        let nodes = self.nodes.borrow();
        let its = nodes.iter().rev().filter(|arrival| arrival.node == node);
        its.filter_map(|arrival| Some((open(&arrival.connection)?, arrival.at)))
            .find(|(connection, _)| connection.remote_id().as_bytes() == key)
    }

    /// Whether the node has dialed this one since then. It would have used the connection that there
    /// was if it still had it, so it has probably been restarted.
    pub(crate) fn has_dialed_since(&self, node: NodeId, key: &[u8; 32], since: Instant) -> bool {
        (self.connection_from(node, key)).is_some_and(|(_, at)| at > since)
    }

    /// Changes when a node has dialed this one.
    pub(crate) fn arrivals(&self) -> watch::Receiver<impl Sized + use<>> {
        self.nodes.subscribe()
    }

    /// Hands out the streams of a peer that dialed this node, until the connection ends. If the
    /// peer has to go, it has been told why, and the connection is closed.
    pub(crate) async fn receive(
        &self,
        connection: &Connection,
        visit: &Visit,
    ) -> Result<(), String> {
        if let Admitted::Node(node) = visit.admitted {
            self.nodes.send_modify(|nodes| {
                nodes.retain(|arrival| open(&arrival.connection).is_some());
                nodes.push(Arrival {
                    node,
                    connection: connection.weak_handle(),
                    at: Instant::now(),
                });
            });
        }
        self.serve(connection, visit, None).await
    }

    /// The same for a node that this one dialed.
    pub(crate) async fn receive_dialed(&self, connection: &Connection, usage: &Usage) {
        let key = connection.remote_id();
        let Some(visit) = Visit::of_node(&*self.admit, key.as_bytes()) else {
            return;
        };
        connection.set_max_concurrent_bi_streams(MAX_STREAMS);
        if let Err(reason) = self.serve(connection, &visit, Some(usage)).await {
            tracing::info!(peer = %key, reason, "left a peer");
        }
    }

    async fn serve(
        &self,
        connection: &Connection,
        visit: &Visit,
        usage: Option<&Usage>,
    ) -> Result<(), String> {
        let _counted = (self.count(visit.admitted))
            .inspect_err(|reason| connection.close(REFUSED, reason.as_bytes()))?;
        tokio::select! {
            () = self.streams(connection, visit.admitted, usage) => Ok(()),
            reason = self.watch(connection, visit) => Err(reason.into()),
        }
    }

    async fn streams(&self, connection: &Connection, admitted: Admitted, usage: Option<&Usage>) {
        let peer = PeerIdentity::Endpoint {
            key: *connection.remote_id().as_bytes(),
            admitted,
        };
        while let Ok((send, receive)) = connection.accept_bi().await {
            let in_use = usage.map(Usage::enter);
            if matches!(in_use, Some(None)) {
                return;
            }
            let io = Box::new(Stream {
                send,
                receive,
                _in_use: in_use.flatten(),
            });
            if self.door.send(Incoming { io, peer }).await.is_err() {
                return;
            }
        }
    }

    async fn watch(&self, connection: &Connection, visit: &Visit) -> &'static str {
        let mut ticks = interval(RECHECK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            if let Some(reason) = visit.is_over(&*self.admit, connection.remote_id().as_bytes()) {
                // Before `streams` ends and drops a stream that waits at the door. Its peer would
                // hear of the end of the stream first.
                connection.close(REFUSED, reason.as_bytes());
                return reason;
            }
        }
    }

    fn count(&self, admitted: Admitted) -> Result<Counted<'_>, String> {
        let peer = format!("{admitted:?}");
        let mut peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
        let connections = peers.entry(peer.clone()).or_default();
        if *connections >= CONNECTIONS_PER_PEER {
            return Err(format!(
                "this peer has {CONNECTIONS_PER_PEER} connections already"
            ));
        }
        *connections += 1;
        Ok(Counted { host: self, peer })
    }
}

fn open(connection: &WeakConnectionHandle) -> Option<Connection> {
    let connection = connection.upgrade()?;
    connection.close_reason().is_none().then_some(connection)
}

struct Counted<'a> {
    host: &'a Host,
    peer: PeerId,
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        let mut peers = (self.host.peers)
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(connections) = peers.get_mut(&self.peer) {
            *connections -= 1;
            if *connections == 0 {
                peers.remove(&self.peer);
            }
        }
    }
}
