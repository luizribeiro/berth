//! QUIC between ed25519 endpoint keys, directly or through relays that the fleet runs itself.
#![allow(clippy::todo)]

use std::{net::SocketAddr, sync::Arc};

use berth_fleet_core::RelayRecord;
use berth_transport::{DialError, Dialer, HelloSource, Listener, PeerAdmission};
use iroh::{Endpoint, SecretKey};

pub struct IrohConfig {
    pub key: SecretKey,
    pub relays: Vec<RelayRecord>,
    pub paths: PathPolicy,
    /// All interfaces and a free port when absent.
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

pub struct IrohTransport {
    endpoint: Endpoint,
    hello: Arc<dyn HelloSource>,
    admit: Option<Arc<dyn PeerAdmission>>,
}

impl IrohTransport {
    /// `admit` is needed only to accept connections; a client passes `None`.
    pub async fn bind(
        _config: IrohConfig,
        _hello: Arc<dyn HelloSource>,
        _admit: Option<Arc<dyn PeerAdmission>>,
    ) -> Result<Self, DialError> {
        todo!()
    }

    pub fn dialer(&self) -> Arc<dyn Dialer> {
        let _ = &self.hello;
        todo!()
    }

    pub fn listener(&self) -> Arc<dyn Listener> {
        let _ = &self.admit;
        todo!()
    }

    /// Applies a changed relay set without dropping live connections.
    pub fn set_relays(&self, _relays: &[RelayRecord]) {
        todo!()
    }

    pub async fn close(&self) {
        self.endpoint.close().await;
    }
}
