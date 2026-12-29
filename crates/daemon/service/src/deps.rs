use std::{
    sync::{Arc, OnceLock, Weak},
    time::{Instant, SystemTime},
};

use roost_api::{Problem, ProblemCode};
use roost_auth::Signer;
use roost_host::HostEffects;
pub use roost_host::{Backend, BackendSelection};
use roost_store::Store;
use roost_transport::Dialer;
use roost_types::{Millis, Name, NodeId, UnixMillis};
use tokio::sync::watch;

use crate::{
    AccessService, Admission, BackupService, FleetService, NodeConfig, PlacementService,
    StorageService, VmService, WorkloadService,
};

/// Everything a service is built from. The same for all of them, so wiring never changes.
#[derive(Clone)]
pub struct Deps {
    pub store: Store,
    pub host: Arc<dyn HostEffects>,
    pub clock: Arc<dyn Clock>,
    pub node: NodeIdentity,
    pub config: Arc<NodeConfig>,
    pub backends: BackendSelection,
    pub late: Late,
}

pub trait Clock: Send + Sync {
    fn now(&self) -> UnixMillis;
    /// Never goes back, and keeps counting while the machine sleeps if the platform allows it.
    fn monotonic(&self) -> Millis;
}

pub struct SystemClock {
    started: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self {
            started: Instant::now(),
        }
    }
}

impl Clock for SystemClock {
    fn now(&self) -> UnixMillis {
        UnixMillis::from_system_time(SystemTime::now())
    }

    fn monotonic(&self) -> Millis {
        Millis::from_duration(self.started.elapsed())
    }
}

#[derive(Clone)]
pub struct NodeIdentity {
    pub id: NodeId,
    pub name: Name,
    pub signer: Arc<dyn Signer>,
    pub transport_key: [u8; 32],
}

macro_rules! late {
    ($($field:ident: $service:ty,)*) => {
        #[derive(Default)]
        struct Slots {
            $($field: OnceLock<Weak<$service>>,)*
            leaving: watch::Sender<bool>,
        }

        /// Services hold this directory themselves. Only the daemon should keep them alive.
        #[derive(Clone, Default)]
        pub struct Late(Arc<Slots>);

        /// Keep these owners through the final audit flush, after request handling stops.
        pub struct Services {
            $(pub $field: Arc<$service>,)*
        }

        /// Only what a test needs. Everything else stays unavailable.
        #[cfg(any(test, feature = "testing"))]
        #[derive(Default)]
        pub struct SomeServices {
            $(pub $field: Option<Arc<$service>>,)*
        }

        #[cfg(any(test, feature = "testing"))]
        impl Late {
            /// Test fixtures must retain the owners because services can refer back to this directory.
            pub fn fill_some(&self, services: SomeServices) {
                $(if let Some(service) = services.$field {
                    let _ = self.0.$field.set(Arc::downgrade(&service));
                })*
            }
        }

        impl Late {
            /// roostd was told to end, as it is when the host goes down.
            pub fn leave(&self) {
                self.0.leaving.send_replace(true);
            }

            pub fn is_leaving(&self) -> bool {
                *self.0.leaving.borrow()
            }

            /// Resolves once roostd was told to end.
            pub async fn left(&self) {
                // This is the sender, so the channel is open.
                let _ = self.0.leaving.subscribe().wait_for(|leaving| *leaving).await;
            }

            /// Only the first call has an effect.
            pub fn fill(&self, services: &Services) {
                $(let _ = self.0.$field.set(Arc::downgrade(&services.$field));)*
            }

            $(
                pub fn $field(&self) -> Result<Arc<$service>, Problem> {
                    let service = self.0.$field.get().ok_or_else(|| {
                        Problem::new(ProblemCode::Unavailable, "roostd is still starting")
                    })?;
                    service.upgrade().ok_or_else(|| {
                        Problem::new(ProblemCode::Unavailable, "roostd is shutting down")
                    })
                }
            )*
        }
    };
}

late! {
    vms: dyn VmService,
    admission: dyn Admission,
    placement: dyn PlacementService,
    storage: dyn StorageService,
    access: dyn AccessService,
    fleet: dyn FleetService,
    workload: dyn WorkloadService,
    dialer: dyn Dialer,
    backups: dyn BackupService,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_that_is_not_wired_yet_is_unavailable() {
        let problem = Late::default().vms().err().unwrap();
        assert_eq!(problem.status, 503);
    }

    #[test]
    fn the_monotonic_clock_never_goes_back() {
        let clock = SystemClock::default();
        let first = clock.monotonic();
        assert!(clock.monotonic() >= first);
        assert!(clock.now() > UnixMillis(1_700_000_000_000));
    }
}
