use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use async_trait::async_trait;
use berth_fleet_core::Admitted;
use berth_transport::{Incoming, Listener, PeerAdmission, PeerIdentity, Visit};
use iroh::{Endpoint, endpoint::Connection};
use tokio::{
    sync::{Semaphore, mpsc},
    task::JoinSet,
    time::{MissedTickBehavior, interval, timeout},
};

use crate::{DONE, REFUSED, greeting, stream::Stream};

/// Connections whose peer has not introduced itself yet. A flood of them must not take much.
const STRANGERS: usize = 256;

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

/// Accepts connections until the endpoint closes.
pub(crate) async fn run(
    endpoint: Endpoint,
    admit: Arc<dyn PeerAdmission>,
    door: mpsc::Sender<Incoming>,
) {
    let host = Arc::new(Host::new(*endpoint.id().as_bytes(), admit, door));
    let strangers = Arc::new(Semaphore::new(STRANGERS));
    let mut connections = JoinSet::new();
    loop {
        let incoming = tokio::select! {
            incoming = endpoint.accept() => incoming,
            Some(_) = connections.join_next() => continue,
        };
        let Some(incoming) = incoming else { break };
        if strangers.available_permits() < STRANGERS - CROWDED && !incoming.remote_addr_validated()
        {
            // Fails only for an address that is validated.
            let _ = incoming.retry();
            continue;
        }
        let Ok(permit) = strangers.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        let host = host.clone();
        connections.spawn(async move {
            let handshake = timeout(HANDSHAKE_TIMEOUT, incoming).await;
            let Ok(Ok(connection)) = handshake else {
                return;
            };
            let greeting = greeting::receive(&connection, &host.key, &*host.admit).await;
            drop(permit);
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
        }
    }

    /// Hands out the peer's streams until the connection ends. If the peer has to go, it has been
    /// told why, and the connection is closed.
    pub(crate) async fn receive(
        &self,
        connection: &Connection,
        visit: &Visit,
    ) -> Result<(), String> {
        let _counted = (self.count(visit.admitted))
            .inspect_err(|reason| connection.close(REFUSED, reason.as_bytes()))?;
        tokio::select! {
            () = self.streams(connection, visit.admitted) => Ok(()),
            reason = self.watch(connection, visit) => Err(reason.into()),
        }
    }

    async fn streams(&self, connection: &Connection, admitted: Admitted) {
        let peer = PeerIdentity::Endpoint {
            key: *connection.remote_id().as_bytes(),
            admitted,
        };
        while let Ok((send, receive)) = connection.accept_bi().await {
            let io = Box::new(Stream {
                send,
                receive,
                _in_use: None,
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
