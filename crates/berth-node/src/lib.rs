//! Owns the records of the VMs that run here. VMMs are systemd units, so they outlive this process.

mod admission;
mod agent;
mod definition;
mod events;
mod limits;
mod link;
mod operations;
mod platform;
mod reconcile;
mod reconfigure;
mod records;
mod stream;
mod view;
mod vms;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use berth_api::{CapacityOverride, Problem, ProblemCode};
use berth_auth::{Principal, SystemAuthority};
use berth_host::ctl::Closers;
use berth_node_core::{Ledger, Origin};
use berth_privd_proto::HostResult;
use berth_service::{Admission, Deps, VmService};
use berth_types::{Blake3, Millis, OperationId, UnixMillis, VmId};
use tokio::sync::Notify;

use admission::Pending;
use link::Link;
use operations::{Ended, Hurry};
use platform::Platform;
use reconcile::Watch;
use records::VmRow;

pub struct NodeServices {
    pub vms: Arc<dyn VmService>,
    pub admission: Arc<dyn Admission>,
}

/// Counts what the VMs of this node hold, and looks after them from then on. `authority` lets the
/// node act on its own: it ends VMs whose time is up, and restarts others.
pub async fn new(deps: Deps, authority: SystemAuthority) -> Result<NodeServices, Problem> {
    let platform = Platform::detect(&deps).await?;
    let (vms, _) = (deps.store).read(|tx| tx.list_readable::<VmRow>()).await?;
    let offered = platform.offered(&CapacityOverride::default());
    let mut ledger = Ledger::new(offered, DYNAMIC_PORTS);
    for vm in vms {
        ledger.adopt(vm.record.id, vm.record.holding());
    }
    let node = Arc::new(Node {
        state: Mutex::new(State {
            ledger,
            running: BTreeSet::new(),
            hurries: BTreeMap::new(),
            asked: BTreeMap::new(),
            pending: BTreeMap::new(),
            watches: BTreeMap::new(),
            links: BTreeMap::new(),
            orphans: BTreeSet::new(),
            damaged: BTreeSet::new(),
            last_advert: 0,
            shutdown_limit: None,
        }),
        changed: Arc::default(),
        closers: Closers::default(),
        since: deps.clock.now(),
        platform,
        deps,
        authority,
    });
    node.look_after();
    let node = Arc::new(Handle(node));
    Ok(NodeServices {
        vms: node.clone(),
        admission: node,
    })
}

/// What the services hold, so that an operation can outlive the request that began it.
struct Handle(Arc<Node>);

impl std::ops::Deref for Handle {
    type Target = Arc<Node>;

    fn deref(&self) -> &Arc<Node> {
        &self.0
    }
}

/// Host ports for forwards that do not choose one.
const DYNAMIC_PORTS: std::ops::RangeInclusive<u16> = 30_000..=32_767;

struct Node {
    deps: Deps,
    platform: Platform,
    state: Mutex<State>,
    /// Something ended or changed that the node may have to act on.
    changed: Arc<Notify>,
    closers: Closers,
    since: UnixMillis,
    authority: SystemAuthority,
}

struct State {
    ledger: Ledger,
    /// The operations that this process drives.
    running: BTreeSet<OperationId>,
    /// What somebody wants of an operation that waits for a guest to shut down.
    hurries: BTreeMap<OperationId, Hurry>,
    /// The operations that somebody asks to give way, and how each ended.
    asked: BTreeMap<OperationId, Option<Ended>>,
    /// Creates that this node promised to accept.
    pending: BTreeMap<VmId, Pending>,
    watches: BTreeMap<VmId, Watch>,
    links: BTreeMap<VmId, Link>,
    /// VMs without a record that were reported already.
    orphans: BTreeSet<VmId>,
    /// Why records could not be read, as far as that was logged.
    damaged: BTreeSet<String>,
    last_advert: u64,
    /// The last one that the host was told, and how it answered.
    shutdown_limit: Option<(Millis, HostResult)>,
}

impl Node {
    /// Never held across an await. The thread of the store takes it too, so nobody may wait for the
    /// store with it.
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn internal(what: impl Into<String>) -> Problem {
    Problem::new(ProblemCode::Internal, what)
}

/// Names a principal in records, to tell a repeated create from somebody else's.
fn asked_by(principal: &Principal) -> Result<String, Problem> {
    serde_json::to_string(principal).map_err(|error| internal(error.to_string()))
}

fn origin(asked_by: &str, body: &Blake3) -> Origin {
    Origin::new(asked_by, body)
}
