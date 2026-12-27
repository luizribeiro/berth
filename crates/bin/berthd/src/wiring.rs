//! The only place that names the service implementations.

use std::sync::Arc;

use berth_api::Problem;
use berth_auth::SystemAuthority;
use berth_service::{Deps, Services};
use berth_transport::{Dialer, Listener};

pub use berth_fleet::with_hints;

/// Builds every service and makes them known to each other. Returns where guests come in.
pub async fn wire(deps: &Deps, dialer: Arc<dyn Dialer>) -> Result<Arc<dyn Listener>, Problem> {
    let (services, guests) = services(deps, dialer).await?;
    deps.late.fill(services);
    Ok(guests)
}

/// The services, before they know each other, and where guests come in.
pub async fn services(
    deps: &Deps,
    dialer: Arc<dyn Dialer>,
) -> Result<(Services, Arc<dyn Listener>), Problem> {
    let fleet = berth_fleet::new(deps.clone()).await?;
    let node = berth_node::new(deps.clone(), SystemAuthority::for_wiring()).await?;
    let berth_workload::WorkloadServices { workload, guests } = berth_workload::new(deps.clone());
    let services = Services {
        vms: node.vms,
        admission: node.admission,
        placement: fleet.placement,
        storage: berth_storage::new(deps.clone()),
        access: berth_access::new(deps.clone()),
        backups: berth_backup::new(deps.clone()),
        fleet: fleet.fleet,
        workload,
        dialer,
    };
    Ok((services, guests))
}
