//! QUIC between ed25519 endpoint keys, directly or through relays that the fleet runs itself.
//!
//! Every connection starts with a greeting on its first stream, see `greeting`. All later
//! streams carry one HTTP/1.1 connection each. Between two nodes either of them opens streams,
//! whichever dialed.

mod dial;
mod greeting;
mod link;
mod listen;
mod names;
mod stream;
#[cfg(test)]
mod tests;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use iroh::{SecretKey, endpoint::VarInt};
use roost_fleet_core::RelayRecord;
use roost_transport::{DialError, Dialer, HelloSource, Listener, PeerAdmission};
use tokio::{task::JoinSet, time::timeout};

use crate::{
    dial::Pool,
    link::{Links, Settings},
    listen::{Door, Host},
    names::Names,
};

/// Application error codes of a closed connection.
const DONE: VarInt = VarInt::from_u32(0);
const REFUSED: VarInt = VarInt::from_u32(1);

/// How long the end of all connections may take.
const GOODBYE: Duration = Duration::from_millis(300);

pub struct IrohConfig {
    pub key: SecretKey,
    pub relays: Vec<RelayRecord>,
    pub paths: PathPolicy,
    /// All interfaces and a free port when absent. Connections then have to come through a relay,
    /// because nobody chose to open that port.
    pub bind: Option<SocketAddr>,
}

/// The endpoint key that other nodes know, for a node that has only its secret.
pub fn endpoint_key(secret: &[u8; 32]) -> [u8; 32] {
    *SecretKey::from_bytes(secret).public().as_bytes()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PathPolicy {
    #[default]
    Any,
    /// Never sends a packet to the peer itself.
    RelayOnly,
}

/// Connects nodes and clients to each other by their keys, directly or through a relay.
///
/// Dropping it ends everything at once. [`close`](Self::close) tells the peers first.
#[doc(alias = "fleet.transport")]
pub struct IrohTransport {
    links: Arc<Links>,
    pool: Arc<Pool>,
    door: Arc<Door>,
    /// Ends with the transport.
    _tasks: JoinSet<()>,
}

impl IrohTransport {
    /// `admit` is needed only to accept connections; a client passes `None`.
    pub async fn bind(
        config: IrohConfig,
        hello: Arc<dyn HelloSource>,
        admit: Option<Arc<dyn PeerAdmission>>,
    ) -> Result<Self, DialError> {
        let only_relayed = config.bind.is_none();
        let settings = Settings {
            key: config.key,
            paths: config.paths,
            bind: config.bind,
            accepts: admit.is_some(),
            hello,
            names: Names::default(),
        };
        let links = Arc::new(Links::new(settings, &config.relays).await?);
        let endpoint = links.current().await.endpoint().clone();
        let (door, visitors) = Door::new();
        let key = *endpoint.id().as_bytes();
        let host = admit.map(|admit| Arc::new(Host::new(key, admit, visitors)));
        let pool = Arc::new(Pool::new(links.clone(), host.as_ref().map(Arc::downgrade)));
        let mut tasks = JoinSet::new();
        tasks.spawn({
            let links = links.clone();
            async move { links.follow_relays().await }
        });
        tasks.spawn({
            let pool = pool.clone();
            async move { pool.close_idle().await }
        });
        if let Some(host) = host {
            tasks.spawn(listen::run(endpoint, only_relayed, host));
        }
        Ok(Self {
            links,
            pool,
            door: Arc::new(door),
            _tasks: tasks,
        })
    }

    pub fn dialer(&self) -> Arc<dyn Dialer> {
        self.pool.clone()
    }

    /// All listeners of a transport share its streams.
    pub fn listener(&self) -> Arc<dyn Listener> {
        self.door.clone()
    }

    /// Applies a changed relay set without dropping live connections.
    pub fn set_relays(&self, relays: &[RelayRecord]) {
        self.links.set_relays(relays);
    }

    /// The addresses this endpoint listens on, for peers on the same network.
    pub async fn bound(&self) -> Vec<SocketAddr> {
        self.links.current().await.endpoint().bound_sockets()
    }

    /// Every host name that iroh wanted the address of so far, also those it did not get.
    pub fn names_asked(&self) -> Vec<String> {
        self.links.settings().names.asked()
    }

    pub async fn close(&self) {
        self.pool.close();
        let link = self.links.current().await;
        // Whoever is there has heard it by then. For all others this would wait for seconds.
        let _ = timeout(GOODBYE, link.endpoint().close()).await;
    }
}
