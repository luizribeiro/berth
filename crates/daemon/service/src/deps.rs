use std::{
    sync::{Arc, OnceLock},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use roost_api::{Problem, ProblemCode};
use roost_auth::Signer;
pub use roost_host::Backend;
use roost_host::HostEffects;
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
    pub backends: Vec<Backend>,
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

fn millis(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

impl Clock for SystemClock {
    fn now(&self) -> UnixMillis {
        let since_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        UnixMillis(millis(since_epoch))
    }

    fn monotonic(&self) -> Millis {
        Millis(millis(self.started.elapsed()))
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
            $($field: OnceLock<Arc<$service>>,)*
            leaving: watch::Sender<bool>,
        }

        /// The other services. They refer to each other, so each is filled in once it exists.
        #[derive(Clone, Default)]
        pub struct Late(Arc<Slots>);

        /// Every service, ready to be handed to [`Late::fill`].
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
            pub fn fill_some(&self, services: SomeServices) {
                $(if let Some(service) = services.$field {
                    let _ = self.0.$field.set(service);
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
            pub fn fill(&self, services: Services) {
                $(let _ = self.0.$field.set(services.$field);)*
            }

            $(
                pub fn $field(&self) -> Result<Arc<$service>, Problem> {
                    self.0.$field.get().cloned().ok_or_else(|| {
                        Problem::new(ProblemCode::Unavailable, "roostd is still starting")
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
