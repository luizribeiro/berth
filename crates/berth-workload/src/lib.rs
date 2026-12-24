//! What a guest may do: by default, only ask about itself. A grant lets it create VMs, within
//! ceilings that only the home node of the fleet keeps count of.

mod around;
mod children;
mod guests;
mod home;
mod ledger;
mod peers;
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

/// Must be called inside a Tokio runtime, which also keeps the ledger up to date in the background.
pub fn with_guests(deps: Deps) -> WorkloadServices {
    let (sender, guests) = guests::listener();
    let around = Arc::new(deps.late);
    let workload = Workload::new(deps.node, deps.clock, deps.store, around, sender);
    let workload = Arc::new(workload);
    service::run_in_background(&workload);
    WorkloadServices { workload, guests }
}

/// Without a listener for guests, so their connections are closed.
pub fn new(deps: Deps) -> Arc<dyn WorkloadService> {
    with_guests(deps).workload
}
