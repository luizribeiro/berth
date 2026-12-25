//! A node's membership in its fleet, and the coordinator for placements that start here.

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

use std::sync::Arc;

use berth_api::Problem;
use berth_fleet_core::Origin;
use berth_service::{Deps, FleetService, PlacementService};

pub use join::with_hints;
use join::{Door, Network};
use membership::Owner;
use peers::Peers;
use records::{ONLY, SettingsRecord};
use replica::Replica;

pub struct FleetServices {
    pub fleet: Arc<dyn FleetService>,
    pub placement: Arc<dyn PlacementService>,
}

/// Loads the fleet. A node that is in none starts one of its own, which the configuration may give
/// to somebody. Requests to other nodes begin once `deps.late` is filled in.
pub async fn new(deps: Deps) -> Result<FleetServices, Problem> {
    let hints = deps.config.fleet.host_hints.clone();
    open(deps, Arc::new(Network { hints })).await
}

async fn open(deps: Deps, door: Arc<dyn Door>) -> Result<FleetServices, Problem> {
    let settings = deps.store.read(|tx| tx.get::<SettingsRecord>(ONLY));
    let settings = settings.await?.map(|row| row.record.settings);
    let replica = Replica::open(&deps, settings.unwrap_or_default()).await?;
    let node = Arc::new(FleetNode {
        peers: Peers::new(deps.clone(), replica.clone()),
        replica,
        door,
        writing: tokio::sync::Mutex::default(),
        deps,
    });
    let admins = &node.deps.config.fleet.admins;
    let owners: Vec<_> = (admins.iter())
        .map(|(user, keys)| Owner::from_config(user, keys))
        .collect();
    if !owners.is_empty() && !node.is_claimed(&node.replica.roster()) {
        node.claim_for(owners, Origin::Authority).await?;
    }

    let weak = Arc::downgrade(&node);
    tokio::spawn(sync::run(weak.clone()));
    tokio::spawn(relays::run(weak.clone()));
    tokio::spawn(join::join_from_file(weak));

    let node = Arc::new(Handle(node));
    Ok(FleetServices {
        fleet: node.clone(),
        placement: node,
    })
}

struct FleetNode {
    deps: Deps,
    replica: Arc<Replica>,
    peers: Peers,
    door: Arc<dyn Door>,
    /// Held from the look at who manages an object until the object is written.
    writing: tokio::sync::Mutex<()>,
}

/// What the services hold. The tasks in the background end when the last one is dropped.
struct Handle(Arc<FleetNode>);

impl std::ops::Deref for Handle {
    type Target = Arc<FleetNode>;

    fn deref(&self) -> &Arc<FleetNode> {
        &self.0
    }
}
