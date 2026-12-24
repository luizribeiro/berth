//! Relays see ciphertext only. Admission keeps strangers from using the fleet's bandwidth.
#![allow(clippy::todo)]

use std::{net::SocketAddr, sync::Arc};

use berth_api::RelayServerSpec;
use berth_transport::PeerAdmission;
use iroh_relay::server::Server;

#[derive(Debug, thiserror::Error)]
pub enum RelayError {
    #[error("the relay is misconfigured: {0}")]
    Config(String),
    #[error("reading the relay's certificate: {0}")]
    Certificate(#[source] std::io::Error),
    #[error("starting the relay: {0}")]
    Start(String),
}

pub struct RelayHandle {
    server: Server,
    bound: SocketAddr,
}

impl RelayHandle {
    /// The address in use, which differs from the configured one when that has port 0.
    pub fn bound(&self) -> SocketAddr {
        self.bound
    }

    /// Asks the admission again for every session, and drops those it no longer admits.
    pub fn reevaluate(&self) {
        todo!()
    }

    pub async fn shutdown(self) -> Result<(), RelayError> {
        self.server
            .shutdown()
            .await
            .map_err(|error| RelayError::Start(error.to_string()))
    }
}

pub async fn serve(
    _spec: RelayServerSpec,
    _admit: Arc<dyn PeerAdmission>,
) -> Result<RelayHandle, RelayError> {
    todo!()
}
