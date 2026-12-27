//! Relays see ciphertext only. Admission keeps strangers from using the fleet's bandwidth.

#[cfg(test)]
#[path = "../../../platform/transport/tests/fleet/mod.rs"]
mod fleet;
mod gate;
mod refusals;
mod run;

use std::{
    net::{Ipv4Addr, SocketAddr},
    num::NonZeroU32,
    path::Path,
    sync::Arc,
    time::Duration,
};

use berth_api::{RelayServerSpec, RelayTls};
use berth_transport::PeerAdmission;
use iroh_base::RelayUrl;
use iroh_relay::{
    http::ProtocolVersion,
    server::{
        CertConfig, ClientRateLimit, RelayConfig, RelayUrls, Server, ServerConfig, TlsConfig,
        reloading_resolver,
    },
    tls::default_provider,
};

use crate::{gate::Gate, refusals::Refusals};

pub use run::run;

/// Certificates are renewed weeks before they end.
const CERTIFICATE_RELOAD: Duration = Duration::from_secs(3600);

#[derive(Debug, thiserror::Error)]
pub enum RelayError {
    #[error("the relay is misconfigured: {0}")]
    Config(String),
    #[error("reading the relay's certificate: {0}")]
    Certificate(#[source] std::io::Error),
    #[error("starting the relay: {0}")]
    Start(String),
}

/// Settings that can be used, at least while the certificate stays as it is.
pub(crate) struct Prepared {
    config: ServerConfig,
    gate: Arc<Gate>,
}

/// Dropping it ends every session.
pub struct RelayHandle {
    server: Server,
    gate: Arc<Gate>,
    bound: SocketAddr,
}

impl RelayHandle {
    /// The address in use, which differs from the configured one when that has port 0.
    pub fn bound(&self) -> SocketAddr {
        self.bound
    }

    /// Asks the admission again for every session, and drops those it no longer admits.
    pub fn reevaluate(&self) {
        let Some(service) = self.server.relay_service() else {
            return;
        };
        for (endpoint, connection) in self.gate.unwelcome() {
            tracing::info!(%endpoint, "dropping an endpoint that is no longer admitted");
            service.clients().disconnect(endpoint, Some(connection));
        }
    }

    pub async fn shutdown(self) -> Result<(), RelayError> {
        self.server
            .shutdown()
            .await
            .map_err(|error| RelayError::Start(error.to_string()))
    }
}

pub async fn serve(
    spec: &RelayServerSpec,
    admit: Arc<dyn PeerAdmission>,
    refusals: Option<&Path>,
) -> Result<RelayHandle, RelayError> {
    prepare(spec, admit, refusals).await?.start().await
}

/// Finds out all that may be wrong with the settings, except that their address may be taken.
pub(crate) async fn prepare(
    spec: &RelayServerSpec,
    admit: Arc<dyn PeerAdmission>,
    refusals: Option<&Path>,
) -> Result<Prepared, RelayError> {
    let invalid = |error: &dyn std::fmt::Display| RelayError::Config(error.to_string());
    let url: RelayUrl = (spec.url.parse())
        .map_err(|error| RelayError::Config(format!("the URL {:?}: {error}", spec.url)))?;
    let refusals = refusals
        .map(|path| Refusals::open(path).map(Arc::new))
        .transpose()
        .map_err(|error| invalid(&format_args!("the log of refusals: {error}")))?;
    let limit = NonZeroU32::new(spec.limits.bytes_per_second)
        .ok_or_else(|| invalid(&"a limit of 0 bytes per second lets nothing through"))?;
    let gate = Arc::new(Gate::new(admit, url.to_string(), spec.limits, refusals));

    let mut relay = match &spec.tls {
        RelayTls::None => RelayConfig::new(spec.bind),
        RelayTls::Files { cert, key } => {
            // With TLS the library always answers captive portal probes on a second port.
            // Berth's endpoints send none, so nobody else needs to reach it.
            let mut relay = RelayConfig::new((Ipv4Addr::LOCALHOST, 0));
            relay.tls = Some(tls(spec.bind, cert, key).await?);
            relay
        }
    };
    relay.access = gate.clone();
    relay.limits.client_rx = Some(ClientRateLimit::new(limit));
    // From this version on, a client's signature names the relay it is meant for.
    relay.min_protocol_version = ProtocolVersion::V3;
    relay.relay_urls = Some(RelayUrls::new([url]).map_err(|error| invalid(&error))?);

    let mut config = ServerConfig::default();
    config.relay = Some(relay);
    Ok(Prepared { config, gate })
}

async fn tls(bind: SocketAddr, cert: &str, key: &str) -> Result<TlsConfig, RelayError> {
    let provider = default_provider();
    let resolver = reloading_resolver(&provider, cert.into(), key.into(), CERTIFICATE_RELOAD)
        .await
        .map_err(|error| RelayError::Certificate(std::io::Error::other(format!("{error:#}"))))?;
    let server_config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| RelayError::Config(error.to_string()))?
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    Ok(TlsConfig::new(bind, CertConfig::Manual { server_config }))
}

impl Prepared {
    pub(crate) async fn start(self) -> Result<RelayHandle, RelayError> {
        let server = Server::spawn(self.config)
            .await
            .map_err(|error| RelayError::Start(format!("{error:#}")))?;
        let bound = (server.https_addr().or(server.http_addr()))
            .ok_or_else(|| RelayError::Start("it has no address".into()))?;
        Ok(RelayHandle {
            server,
            gate: self.gate,
            bound,
        })
    }
}
