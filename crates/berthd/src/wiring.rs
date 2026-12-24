//! The only place that names the service implementations.

use std::sync::Arc;

use berth_api::Problem;
use berth_auth::SystemAuthority;
use berth_service::{Deps, Services};
use berth_transport::Dialer;

/// Builds every service and makes them known to each other.
pub async fn wire(deps: &Deps, dialer: Arc<dyn Dialer>) -> Result<(), Problem> {
    let fleet = berth_fleet::new(deps.clone()).await?;
    let node = berth_node::new(deps.clone(), SystemAuthority::for_wiring()).await?;
    deps.late.fill(Services {
        vms: node.vms,
        admission: node.admission,
        placement: fleet.placement,
        storage: berth_storage::new(deps.clone()),
        access: berth_access::new(deps.clone()),
        fleet: fleet.fleet,
        workload: berth_workload::new(deps.clone()),
        dialer,
    });
    Ok(())
}
