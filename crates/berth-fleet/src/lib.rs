//! A node's membership in its fleet, and the coordinator for placements that start here.

mod answers;
mod appliance;
mod errors;
mod genesis;
mod history;
mod join;
mod membership;
mod nodes;
mod peers;
mod placement;
mod records;
mod relays;
mod replica;
mod routing;
mod service;
mod sync;
#[cfg(test)]
mod tests;

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, atomic::AtomicU64},
};

use berth_api::Problem;
use berth_auth::{ReplayCache, ReplayFloor};
use berth_fleet_core::{Origin, QUOTE_DEADLINE};
use berth_service::{Deps, FleetService, PlacementService};
use berth_types::{Millis, UnixMillis};
use tokio::sync::Notify;

pub use join::with_hints;
use join::{Door, Network};
use membership::Owner;
use peers::Peers;
use records::{FloorRecord, ONLY, SettingsRecord};
use replica::Replica;

pub struct FleetServices {
    pub fleet: Arc<dyn FleetService>,
    pub placement: Arc<dyn PlacementService>,
    #[cfg(test)]
    replica: Arc<Replica>,
}

/// Loads the fleet. A node that is in none starts one of its own, which the configuration may give
/// to somebody. Requests to other nodes begin once `deps.late` is filled in.
pub async fn new(deps: Deps) -> Result<FleetServices, Problem> {
    let hints = deps.config.fleet.host_hints.clone();
    open(deps, Arc::new(Network { hints }), QUOTE_DEADLINE).await
}

async fn open(
    deps: Deps,
    door: Arc<dyn Door>,
    quote_deadline: Millis,
) -> Result<FleetServices, Problem> {
    let stored = deps.store.read(|tx| {
        let settings = tx.get::<SettingsRecord>(ONLY)?;
        let floor = tx.get::<FloorRecord>(ONLY)?;
        Ok((
            settings.map(|row| row.record.settings),
            floor.map(|row| row.record.floor),
        ))
    });
    let (settings, floor) = stored.await?;
    let floor = ReplayFloor::new(floor.unwrap_or_default());
    let replica = Replica::open(&deps, settings.unwrap_or_default()).await?;
    let node = Arc::new(FleetNode {
        peers: Peers::new(deps.clone(), replica.clone()),
        replica,
        door,
        quote_deadline,
        started: floor.started(deps.clock.now()),
        replay: Mutex::default(),
        floor: tokio::sync::Mutex::new(floor),
        requests: AtomicU64::new(1),
        gates: Mutex::default(),
        writing: tokio::sync::Mutex::default(),
        system: appliance::Changes::default(),
        sweep_soon: Arc::default(),
        relay_problem: Mutex::default(),
        deps,
    });
    node.forget_unfinished_change().await;
    let admins = &node.deps.config.fleet.admins;
    let owners: Vec<_> = (admins.iter())
        .map(|(user, keys)| Owner::from_config(user, keys))
        .collect();
    if !owners.is_empty() && !node.is_claimed(&node.replica.roster()) {
        node.claim_for(owners, Origin::Authority).await?;
    }

    let weak = Arc::downgrade(&node);
    let seen = node.replica.roster().head().1;
    tokio::spawn(sync::run(weak.clone(), seen));
    tokio::spawn(relays::run(weak.clone()));
    tokio::spawn(placement::run(weak.clone()));
    tokio::spawn(join::join_from_file(weak));

    let node = Arc::new(Handle(node));
    Ok(FleetServices {
        fleet: node.clone(),
        #[cfg(test)]
        replica: node.replica.clone(),
        placement: node,
    })
}

struct FleetNode {
    deps: Deps,
    replica: Arc<Replica>,
    peers: Peers,
    door: Arc<dyn Door>,
    quote_deadline: Millis,
    /// Proofs that are older than this are refused, because `replay` does not know them.
    started: UnixMillis,
    /// Of creates that other nodes send here. The API has a cache of its own for its requests.
    replay: Mutex<ReplayCache>,
    floor: tokio::sync::Mutex<ReplayFloor>,
    /// Numbers the decisions in the audit log.
    requests: AtomicU64,
    /// One lock for each id and each managed name whose VM is being created.
    gates: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Held from the look at who manages an object until the object is written.
    writing: tokio::sync::Mutex<()>,
    system: appliance::Changes,
    sweep_soon: Arc<Notify>,
    relay_problem: Mutex<Option<String>>,
}

/// What the services hold. The tasks in the background end when the last one is dropped.
struct Handle(Arc<FleetNode>);

impl std::ops::Deref for Handle {
    type Target = Arc<FleetNode>;

    fn deref(&self) -> &Arc<FleetNode> {
        &self.0
    }
}
