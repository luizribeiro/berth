//! The only place that names the service implementations.

use std::{io, path::PathBuf, sync::Arc};

use roost_api::Problem;
use roost_auth::SystemAuthority;
use roost_service::{Deps, Services};
use roost_storage::{Recovery, inspect::ImageInspector};
use roost_transport::{Dialer, Listener};

pub use roost_fleet::with_hints;

/// Builds every service and makes them known to each other. Returns where guests come in.
pub async fn wire(deps: &Deps, dialer: Arc<dyn Dialer>) -> Result<Arc<dyn Listener>, Problem> {
    let (services, guests, recovery) = services(deps, dialer, std::env::current_exe()).await?;
    deps.late.fill(services);
    recovery.start();
    Ok(guests)
}

/// The services, before they know each other, and where guests come in.
pub async fn services(
    deps: &Deps,
    dialer: Arc<dyn Dialer>,
    program: io::Result<PathBuf>,
) -> Result<(Services, Arc<dyn Listener>, Recovery), Problem> {
    let fleet = roost_fleet::new(deps.clone()).await?;
    let inspector = ImageInspector::probe(program).await;
    let node = roost_node::new(
        deps.clone(),
        SystemAuthority::for_wiring(),
        inspector.available(),
    )
    .await?;
    let roost_workload::WorkloadServices { workload, guests } = roost_workload::new(deps.clone());
    let (storage, recovery) = roost_storage::new(deps.clone(), inspector);
    let services = Services {
        vms: node.vms,
        admission: node.admission,
        placement: fleet.placement,
        storage,
        access: roost_access::new(deps.clone()),
        backups: roost_backup::new(deps.clone()),
        fleet: fleet.fleet,
        workload,
        dialer,
    };
    Ok((services, guests, recovery))
}
