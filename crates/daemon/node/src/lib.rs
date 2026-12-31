//! Owns the records of the VMs that run here. VMMs are systemd units, so they outlive this process.

mod admission;
mod agent;
mod backups;
mod definition;
mod depart;
mod events;
mod limits;
mod link;
mod moving;
mod operations;
mod platform;
mod reconcile;
mod reconfigure;
mod records;
mod rename;
mod snapshots;
mod stopped;
mod stream;
mod switch;
mod usage;
mod view;
mod vms;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use roost_api::{CapacityOverride, PortRange, Problem, ProblemCode};
use roost_auth::{Principal, SystemAuthority};
use roost_host::ctl::Closers;
use roost_node_core::{Ledger, Origin};
use roost_service::{Admission, Deps, VmService};
use roost_types::{Blake3, OperationId, UnixMillis, VmId};
use tokio::sync::Notify;

use admission::Pending;
use link::Link;
use operations::{Ended, Hurry};
use platform::Platform;
use reconcile::{Told, Watch};
use records::{VmRow, holding_of};
use stopped::VmActivity;

pub struct NodeServices {
    pub vms: Arc<dyn VmService>,
    pub admission: Arc<dyn Admission>,
}

/// Counts what the VMs of this node hold, and looks after them from then on. `authority` lets the
/// node act on its own: it ends VMs whose time is up, and restarts others.
pub async fn new(
    deps: Deps,
    authority: SystemAuthority,
    image_isolation: bool,
) -> Result<NodeServices, Problem> {
    let platform = Platform::detect(&deps, image_isolation).await?;
    let vms = (deps.store).read(|tx| {
        // Finishing any operation needs the journal, even on a node with no VMs left.
        tx.list_readable::<records::OperationRow>()?;
        let (vms, _) = tx.list_readable::<VmRow>()?;
        let held = vms
            .iter()
            .map(|vm| (vm.record.id, holding_of(tx, &vm.record)));
        let mut held = held.collect::<Vec<_>>();
        for incoming in tx.list::<moving::Incoming>()? {
            let row = &incoming.record.row;
            held.push((row.id, holding_of(tx, row)));
        }
        let (stopped, _) = tx.list_readable::<VmActivity>()?;
        Ok((held, stopped))
    });
    let (vms, stopped) = vms.await?;
    let offered = platform.offered(&CapacityOverride::default());
    let PortRange { first, last } = PortRange::FORWARDS;
    let mut ledger = Ledger::new(offered, first..=last);
    for (vm, holding) in vms {
        ledger.adopt(vm, holding);
    }
    // Before anybody can change a VM, or the first look would go on with a count that is over.
    let watches = stopped.into_iter().map(|stored| stored.record);
    let watches = watches.map(|known| (known.vm, Watch::resume(&known)));
    let node = Arc::new(Node {
        state: Mutex::new(State {
            ledger,
            running: BTreeSet::new(),
            hurries: BTreeMap::new(),
            asked: BTreeMap::new(),
            pending: BTreeMap::new(),
            watches: watches.collect(),
            links: BTreeMap::new(),
            orphans: BTreeSet::new(),
            damaged: BTreeSet::new(),
            last_advert: 0,
            told: BTreeMap::new(),
        }),
        changed: Arc::default(),
        closers: Closers::default(),
        reading: Arc::default(),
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

struct Node {
    deps: Deps,
    platform: Platform,
    state: Mutex<State>,
    /// Something ended or changed that the node may have to act on.
    changed: Arc<Notify>,
    closers: Closers,
    /// Whoever holds it reads disks for a backup.
    reading: Arc<tokio::sync::Mutex<()>>,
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
    /// What the host was told last about each of its limits, and how it answered.
    told: BTreeMap<&'static str, Told>,
}

impl Node {
    /// Never held across an await. The thread of the store takes it too, so nobody may wait for the
    /// store with it.
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn conflict(detail: impl Into<String>) -> Problem {
    Problem::new(ProblemCode::Conflict, detail)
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
