//! A node of a fleet. The signatures and the policy are real, and the VMs are entries in a map.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use berth_api::{AuditRecord, EventAction, Kind, Operation, Problem, ProblemCode, Vm};
use berth_auth::{
    AccessRequest, AclSpec, Ceilings, Creator, GUEST_GRANTABLE, GrantResolved, GrantSpec,
    GuestExposure, NodeCeiling, OwnerChain, Permit, PolicyObject, PolicySpec, Principal, Privilege,
    Signed, SignedPayload, Signer as _, SoftwareKey, Subject, Target, UserSpec, VmClassTag,
    WorkloadId, authorize,
};
use berth_fleet_core::{
    Assurance, ChainStore, Genesis, InviteAccept, InviteGrant, InviteKind, KeyEvidence, NodeRecord,
    Origin, Roster, RosterOp,
};
use berth_service::{Clock, NodeIdentity, SystemClock, WorkloadService as _};
use berth_store::{NewEvent, Store};
use berth_transport::{Incoming, Listener};
use berth_types::{
    Arch, GiB, Incarnation, Labels, MiB, Millis, Name, NodeId, Sha256, UnixMillis, VmId,
};
use serde_json::json;
use tokio::sync::watch;

use crate::{around::Around, guests, service::Workload};

const HOME: u8 = 1;
pub const ATTIC: u8 = 2;
/// The only authority of the fleet, which is on no node.
const ROOT: u8 = 10;
/// The key of an invite.
const ONCE: u8 = 40;

/// The VM on the attic that the grant `agents` is bound to.
pub const PARENT: u8 = 1;
/// Another VM on the attic, which has no grant.
pub const LONER: u8 = 2;

fn key(n: u8) -> SoftwareKey {
    SoftwareKey::from_secret(&[n; 32]).unwrap()
}

fn sign<T: SignedPayload>(by: u8, payload: &T) -> Signed<T> {
    Signed::sign(payload, &key(by)).unwrap()
}

pub fn name(text: &str) -> Name {
    text.parse().unwrap()
}

pub fn node(n: u8) -> NodeId {
    NodeId::from_digest(&key(n).public().digest())
}

pub fn vm(n: u8) -> VmId {
    VmId::new(UnixMillis(n.into()), [n; 10])
}

pub fn incarnation(n: u8) -> Incarnation {
    Incarnation::new(UnixMillis(n.into()), [n; 10])
}

fn debian() -> Sha256 {
    Sha256::of(b"debian")
}

fn alice() -> Creator {
    Creator::Subject(Subject::User(name("alice")))
}

/// The real time, plus what a test skipped.
#[derive(Default)]
pub struct TestClock {
    system: SystemClock,
    skipped: AtomicU64,
}

impl Clock for TestClock {
    fn now(&self) -> UnixMillis {
        let skipped = Millis(self.skipped.load(Ordering::SeqCst));
        self.system.now().after(skipped)
    }

    fn monotonic(&self) -> Millis {
        let skipped = Millis(self.skipped.load(Ordering::SeqCst));
        self.system.monotonic().saturating_add(skipped)
    }
}

/// What a node keeps about one of its VMs.
#[derive(Clone)]
struct Machine {
    chain: OwnerChain,
    project: Name,
    incarnation: Option<Incarnation>,
    class: VmClassTag,
}

/// The other services of one node.
pub struct Services {
    pub node: NodeId,
    fleet: watch::Sender<Arc<Roster>>,
    vms: Mutex<BTreeMap<VmId, Machine>>,
    pub audits: Mutex<Vec<AuditRecord>>,
    pub deleted: Mutex<Vec<Permit>>,
    /// How often somebody asked for a VM, which costs a real node a call to its host.
    pub lookups: AtomicUsize,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap()
}

#[async_trait]
impl Around for Services {
    fn roster(&self) -> Result<Arc<Roster>, Problem> {
        Ok(self.fleet.borrow().clone())
    }

    fn roster_changes(&self) -> Result<watch::Receiver<Arc<Roster>>, Problem> {
        Ok(self.fleet.subscribe())
    }

    async fn vm(&self, vm: VmId) -> Result<Target, Problem> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        let machine = lock(&self.vms).get(&vm).cloned();
        let machine = machine.ok_or_else(|| Problem::new(ProblemCode::NotFound, "no such VM"))?;
        let mut target = Target::vm(vm, self.node, machine.project, machine.chain);
        target.incarnation = machine.incarnation;
        target.class = Some(machine.class);
        Ok(target)
    }

    async fn describe(&self, who: &WorkloadId) -> Result<Vm, Problem> {
        Ok(serde_json::from_value(json!({
            "kind": "vm",
            "metadata": {
                "id": who.vm, "name": "worker", "project": who.project, "labels": {},
                "generation": 1, "resourceVersion": "7", "managedBy": null, "createdAt": 0,
                "owner": null,
            },
            "spec": { "cloudInit": {
                "hostname": "worker.lab", "sshAuthorizedKeys": ["ssh-ed25519 AAAA"],
            } },
            "status": {
                "phase": "running", "desiredPower": "running",
                "node": { "id": self.node, "name": "attic" },
                "observedGeneration": 1, "incarnation": who.incarnation, "lastStop": null,
                "agent": { "state": "ready", "version": "1", "addresses": [] },
                "forwards": [], "pendingRestart": [], "expiresAt": 5000, "lock": null,
                "conditions": [], "userDataDigest": null, "abi": null,
            },
        }))
        .unwrap())
    }

    async fn delete(&self, permit: &Permit) -> Result<Operation, Problem> {
        lock(&self.deleted).push(permit.clone());
        Ok(serde_json::from_value(json!({
            "id": vm(9), "node": self.node, "vm": permit.vm(), "kind": "delete",
            "state": "running", "error": null, "steps": [], "createdAt": 0, "finishedAt": null,
        }))
        .unwrap())
    }

    async fn audit(&self, record: AuditRecord) -> Result<(), Problem> {
        lock(&self.audits).push(record);
        Ok(())
    }
}

pub struct Node {
    pub services: Arc<Services>,
    pub store: Store,
    clock: Arc<TestClock>,
    pub workload: Arc<Workload>,
    pub guests: Arc<dyn Listener>,
}

impl Node {
    fn start(n: u8, services: Arc<Services>, store: Store, clock: Arc<TestClock>) -> Self {
        let identity = NodeIdentity {
            id: node(n),
            name: name("some"),
            signer: Arc::new(key(n)),
            transport_key: [n; 32],
        };
        let (sender, guests) = guests::listener();
        let around = services.clone();
        let workload = Workload::new(identity, clock.clone(), store.clone(), around, sender);
        Self {
            services,
            store,
            clock,
            workload: Arc::new(workload),
            guests,
        }
    }

    /// The permit of a guest that asks about itself.
    pub async fn about_itself(
        &self,
        op: &'static str,
        privilege: Privilege,
        who: &WorkloadId,
    ) -> Result<Permit, Problem> {
        let roster = self.services.roster()?;
        let me = self.services.node;
        let class = self.services.vm(who.vm).await?.class.unwrap();
        let request = AccessRequest {
            op,
            privilege,
            guest: GuestExposure::SelfOnly,
            principal: &Principal::Workload(who.clone()),
            target: &Target::workload(who.vm, me, Some(who.incarnation), class),
            uses: &[],
            demand: None,
            grant: None,
            manager: None,
        };
        Ok(authorize(&roster.auth(me, self.clock.now()), &request)?)
    }

    pub fn boot(&self, n: u8, class: VmClassTag) {
        let machine = Machine {
            chain: OwnerChain::new(alice(), vm(n), self.services.node),
            project: name("lab"),
            incarnation: Some(incarnation(1)),
            class,
        };
        lock(&self.services.vms).insert(vm(n), machine);
    }

    /// Changes which run of a VM is the current one, and says so like berth-node.
    pub async fn run(&self, vm: VmId, incarnation: Option<Incarnation>) {
        self.run_quietly(vm, incarnation);
        let event = NewEvent {
            at: self.clock.now(),
            kind: Kind::Vm,
            action: EventAction::Status,
            id: vm.to_string(),
            name: None,
            project: None,
            message: String::new(),
        };
        let write = self.store.write(move |tx| tx.append_event(event));
        write.await.unwrap();
    }

    pub fn run_quietly(&self, vm: VmId, incarnation: Option<Incarnation>) {
        lock(&self.services.vms).get_mut(&vm).unwrap().incarnation = incarnation;
    }

    pub async fn guest(&self, vm: VmId) -> WorkloadId {
        let run = self.services.vm(vm).await.unwrap().incarnation.unwrap();
        self.workload.identity(vm, run).await.unwrap()
    }

    pub async fn next_guest(&self) -> Incoming {
        self.guests.accept().await.unwrap()
    }
}

pub struct Lab {
    chain: Mutex<ChainStore>,
    roster: watch::Sender<Arc<Roster>>,
    pub clock: Arc<TestClock>,
    pub attic: Node,
}

impl Lab {
    pub fn new() -> Self {
        let clock = Arc::new(TestClock::default());
        let chain = found(clock.now());
        let (roster, _) = watch::channel(Arc::new(chain.roster().clone()));
        let services = Arc::new(Services {
            node: node(ATTIC),
            fleet: roster.clone(),
            vms: Mutex::default(),
            audits: Mutex::default(),
            deleted: Mutex::default(),
            lookups: AtomicUsize::default(),
        });
        let store = Store::in_memory().unwrap();
        let lab = Self {
            attic: Node::start(ATTIC, services, store, clock.clone()),
            chain: Mutex::new(chain),
            roster,
            clock,
        };
        lab.attic.boot(PARENT, VmClassTag::Pet);
        lab.attic.boot(LONER, VmClassTag::Pet);
        lab.put("agents", &grant(ceilings()));
        lab
    }

    pub fn skip(&self, time: Millis) {
        self.clock.skipped.fetch_add(time.0, Ordering::SeqCst);
    }

    /// Writes a change as the home node.
    fn submit(&self, op: RosterOp) {
        let mut chain = lock(&self.chain);
        let change = (chain.roster()).next(op, self.clock.now(), Origin::Authority);
        chain.append(sign(HOME, &change)).unwrap();
        self.roster.send_replace(Arc::new(chain.roster().clone()));
    }

    pub fn put(&self, called: &str, spec: &PolicySpec) {
        self.submit(put(called, spec));
    }

    pub fn delete_grant(&self) {
        self.submit(RosterOp::DeletePolicy {
            kind: berth_auth::PolicyKind::Grant,
            name: name("agents"),
        });
    }

    pub async fn parent(&self) -> WorkloadId {
        self.attic.guest(vm(PARENT)).await
    }
}

fn put(called: &str, spec: &PolicySpec) -> RosterOp {
    let object = PolicyObject::new(name(called), Labels::default(), None, spec).unwrap();
    RosterOp::PutPolicy(Box::new(object))
}

fn record(n: u8, called: &str, now: UnixMillis) -> NodeRecord {
    NodeRecord {
        id: node(n),
        name: name(called),
        sign_key: key(n).public(),
        transport_key: [n; 32],
        arch: Arch::X86_64,
        labels: Labels::default(),
        pools: [name("rack")].into(),
        explicit_only: false,
        addrs: Vec::new(),
        joined: now,
    }
}

fn found(now: UnixMillis) -> ChainStore {
    let genesis = Genesis {
        salt: [5; 16],
        created: now,
        authority: key(ROOT).public(),
        assurance: Assurance::Hardware,
        home: record(HOME, "home", now),
    };
    let mut chain = ChainStore::new(sign(ROOT, &genesis)).unwrap();
    let fleet = chain.roster().fleet_id();
    let mut push = |op| {
        let change = chain.roster().next(op, now, Origin::Authority);
        chain.append(sign(HOME, &change)).unwrap();
    };
    let record = record(ATTIC, "attic", now);
    let id = InviteGrant::id_of(&key(ONCE).public());
    let invite = InviteGrant {
        fleet,
        id,
        kind: InviteKind::Node {
            labels: record.labels.clone(),
            pools: record.pools.clone(),
            explicit_only: false,
        },
        key: key(ONCE).public(),
        not_after: now.after(Millis(60_000)),
    };
    let accept = InviteAccept {
        invite: id,
        name: record.name.clone(),
        sign_key: record.sign_key,
        transport_key: Some(record.transport_key),
        arch: Some(record.arch),
    };
    push(RosterOp::AddNode {
        record,
        evidence: KeyEvidence::Invite {
            invite: sign(ROOT, &invite),
            accept: sign(ONCE, &accept),
        },
    });
    push(put("lab", &PolicySpec::Project(Default::default())));
    push(put("alice", &user(false)));
    push(put("admins", &admin("alice")));
    chain
}

pub fn user(disabled: bool) -> PolicySpec {
    PolicySpec::User(UserSpec {
        disabled,
        ..Default::default()
    })
}

pub fn admin(user: &str) -> PolicySpec {
    PolicySpec::Acl(AclSpec {
        path: "/".parse().unwrap(),
        subject: Subject::User(name(user)),
        role: name("admin"),
        propagate: true,
    })
}

pub fn ceilings() -> Ceilings {
    Ceilings {
        max_vms: 4,
        total_vcpus: 8,
        total_memory: MiB(8192),
        total_disk: GiB(40),
        vm_vcpus: 2,
        vm_memory: MiB(4096),
        vm_disk: GiB(20),
        max_ttl_seconds: 3600,
        persistent: false,
        images: [name("debian")].into(),
        networks: ["user".parse().unwrap()].into(),
        storage: [name("rack")].into(),
        host_forwards: 1,
        nodes: NodeCeiling::Any,
        max_depth: 2,
    }
}

pub fn grant(ceilings: Ceilings) -> PolicySpec {
    PolicySpec::Grant {
        spec: Box::new(GrantSpec {
            project: name("lab"),
            bind: ["parent".parse().unwrap()].into(),
            privileges: GUEST_GRANTABLE.iter().copied().collect(),
            ceilings,
            expires_at: None,
        }),
        resolved: GrantResolved {
            creator: alice(),
            bound: [(vm(PARENT), node(ATTIC))].into(),
            images: [(name("debian"), debian())].into(),
        },
    }
}
