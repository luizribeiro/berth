//! How other nodes reach this one, and how it reaches them.

use std::{
    collections::BTreeMap,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::Context;
use async_trait::async_trait;
use iroh::SecretKey;
use roost_fleet_core::{NodeAddr, RelayRecord, Roster};
use roost_service::{Clock, Deps, FleetService, NodeConfig};
use roost_transport::{Connection, DialError, Dialer, Listener, NoHello, RosterAdmission};
use roost_transport_iroh::{IrohConfig, IrohTransport, PathPolicy};
use roost_types::NodeId;
use tokio::sync::watch;
use zeroize::Zeroizing;

use crate::wiring::with_hints;

/// After an address could not be used, for example because the network is not up yet.
const RETRY: Duration = Duration::from_secs(5);

/// A node that nobody told to listen opens no port as long as it is alone and its fleet has
/// no relay.
pub struct Network {
    secret: Zeroizing<[u8; 32]>,
    listen: Option<SocketAddr>,
    /// Addresses of relays that hold for this node only.
    hints: BTreeMap<String, Vec<IpAddr>>,
    transport: watch::Sender<Option<Arc<IrohTransport>>>,
}

impl Network {
    pub fn new(secret: Zeroizing<[u8; 32]>, config: &NodeConfig) -> Self {
        Self {
            secret,
            listen: config.listen.iroh,
            hints: config.fleet.host_hints.clone(),
            transport: watch::Sender::new(None),
        }
    }

    /// The relays of the fleet, as they are reached from here.
    fn relays(&self, roster: &Roster) -> Vec<RelayRecord> {
        let relays = roster.relays().cloned();
        relays.map(|relay| with_hints(relay, &self.hints)).collect()
    }

    fn is_needed(&self, me: NodeId, roster: &Roster) -> bool {
        let has_relay = roster.relays().any(|relay| !relay.disabled);
        self.listen.is_some() || has_relay || roster.nodes().any(|node| node.id != me)
    }

    async fn bind(
        &self,
        fleet: &Arc<dyn FleetService>,
        clock: &Arc<dyn Clock>,
    ) -> Result<IrohTransport, DialError> {
        let config = IrohConfig {
            key: SecretKey::from_bytes(&self.secret),
            relays: self.relays(&fleet.roster()),
            paths: PathPolicy::Any,
            bind: self.listen,
        };
        let (fleet, clock) = (fleet.clone(), clock.clone());
        let admission = RosterAdmission::new(move || fleet.roster(), move || clock.now());
        IrohTransport::bind(config, Arc::new(NoHello), Some(Arc::new(admission))).await
    }

    /// Opens the transport once it is needed and keeps its relays up to date. Never returns, unless
    /// the address that the configuration names cannot be used.
    pub async fn run(&self, deps: &Deps) -> anyhow::Result<()> {
        let fleet = deps.late.fleet()?;
        let mut changes = fleet.roster_changes();
        loop {
            let roster = changes.borrow_and_update().clone();
            let current = self.transport.borrow().clone();
            match current {
                Some(transport) => transport.set_relays(&self.relays(&roster)),
                None if self.is_needed(deps.node.id, &roster) => {
                    match self.bind(&fleet, &deps.clock).await {
                        Ok(transport) => drop(self.transport.send_replace(Some(transport.into()))),
                        Err(error) if self.listen.is_some() => {
                            if let DialError::Io(cause) = &error
                                && let Some(errno) = cause.raw_os_error()
                            {
                                let _ = sd_notify::notify(&[sd_notify::NotifyState::Errno(
                                    errno.unsigned_abs(),
                                )]);
                            }
                            return Err(error).context("listening for other nodes");
                        }
                        Err(error) => {
                            tracing::warn!(%error, "cannot reach other nodes yet");
                            tokio::time::sleep(RETRY).await;
                            continue;
                        }
                    }
                }
                None => {}
            }
            changes.changed().await.context("the fleet has ended")?;
        }
    }

    /// Resolves once others can connect.
    pub async fn listener(&self) -> Option<Arc<dyn Listener>> {
        let mut transport = self.transport.subscribe();
        let transport = transport.wait_for(Option::is_some).await.ok()?;
        Some(transport.as_ref()?.listener())
    }

    pub async fn close(&self) {
        let transport = self.transport.send_replace(None);
        if let Some(transport) = transport {
            transport.close().await;
        }
    }
}

#[async_trait]
impl Dialer for Network {
    async fn dial(&self, to: &NodeAddr) -> Result<Arc<dyn Connection>, DialError> {
        let transport = self.transport.borrow().clone();
        let Some(transport) = transport else {
            let why = "this node has no connection to a network yet";
            return Err(DialError::Unreachable(why.to_owned()));
        };
        let relays = to.relays.iter().cloned();
        let to = NodeAddr {
            relays: relays.map(|relay| with_hints(relay, &self.hints)).collect(),
            ..to.clone()
        };
        transport.dialer().dial(&to).await
    }
}
