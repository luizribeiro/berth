//! A node's membership in its fleet, and the coordinator for placements that start here.
#![allow(clippy::todo)]

mod placement;
mod service;

use std::sync::Arc;

use berth_service::{Deps, FleetService, PlacementService};

pub struct FleetServices {
    pub fleet: Arc<dyn FleetService>,
    pub placement: Arc<dyn PlacementService>,
}

pub fn new(deps: Deps) -> FleetServices {
    let node = Arc::new(FleetNode { _deps: deps });
    FleetServices {
        fleet: node.clone(),
        placement: node,
    }
}

struct FleetNode {
    _deps: Deps,
}
