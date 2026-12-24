//! A node's membership in its fleet, and the coordinator for placements that start here.

mod genesis;
mod placement;
mod service;

use std::sync::Arc;

use berth_api::Problem;
use berth_auth::Nodes;
use berth_fleet_core::{ChainStore, Roster};
use berth_service::{Deps, FleetService, PlacementService};

pub struct FleetServices {
    pub fleet: Arc<dyn FleetService>,
    pub placement: Arc<dyn PlacementService>,
}

/// Loads the fleet. A node that is in none starts one of its own.
pub async fn new(deps: Deps) -> Result<FleetServices, Problem> {
    let chain = genesis::open(&deps).await?;
    let node = Arc::new(FleetNode {
        roster: Arc::new(chain.roster().clone()),
        facts: Arc::new(chain.roster().facts().clone()),
        chain,
        deps,
    });
    Ok(FleetServices {
        fleet: node.clone(),
        placement: node,
    })
}

struct FleetNode {
    deps: Deps,
    chain: ChainStore,
    roster: Arc<Roster>,
    facts: Arc<Nodes>,
}
