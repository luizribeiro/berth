//! What a guest may do: by default, only ask about itself.

mod around;
mod guests;
mod service;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use berth_service::{Deps, WorkloadService};
use berth_transport::Listener;

use service::Workload;

pub struct WorkloadServices {
    pub workload: Arc<dyn WorkloadService>,
    /// What the guests of this node ask, for berthd to serve next to its other listeners.
    pub guests: Arc<dyn Listener>,
}

pub fn with_guests(deps: Deps) -> WorkloadServices {
    let (sender, guests) = guests::listener();
    let around = Arc::new(deps.late);
    let workload = Workload::new(deps.node, deps.clock, deps.store, around, sender);
    WorkloadServices {
        workload: Arc::new(workload),
        guests,
    }
}

/// Without a listener for guests, so their connections are closed.
pub fn new(deps: Deps) -> Arc<dyn WorkloadService> {
    with_guests(deps).workload
}
