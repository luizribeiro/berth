//! A fleet of three nodes in one process. The network between them, the signatures and the policy
//! are real, and the VMs are entries in a map.

use std::{
    collections::BTreeMap,
    io,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use berth_api::{
    AuditRecord, EventAction, Kind, LocateReply, LocateRequest, Operation, PROOF_HEADER, Problem,
    ProblemCode, Vm, ops,
};
use berth_auth::{
    AccessRequest, AclSpec, Ceilings, Creator, Demand, GUEST_GRANTABLE, GrantResolved, GrantSpec,
    GuestExposure, Lease, NodeCeiling, ObservedBody, OwnerChain, Permit, PolicyKind, PolicyObject,
    PolicySpec, Principal, Privilege, ReplayCache, RequestProof, RequestView, Signed,
    SignedPayload, Signer as _, SoftwareKey, Subject, Target, TargetKind, UserSpec, VerifyContext,
    WorkloadId, authorize, verify_request,
};
use berth_fleet_core::{
    Assurance, ChainStore, Genesis, InviteAccept, InviteGrant, InviteKind, KeyEvidence, NodeRecord,
    Origin, Roster, RosterOp, VmRecord,
};
use berth_service::{Clock, NodeIdentity, SystemClock, WorkloadService as _};
use berth_store::{NewEvent, Store};
use berth_transport::{
    Dialer, Incoming, Listener, MemoryTransport, PeerIdentity, ServerLimits, serve,
};
use berth_types::{
    Arch, Blake3, Epoch, GiB, Incarnation, Labels, MiB, Millis, Name, NodeId, Reach, ReservationId,
    Sha256, UniqueName, UnixMillis, VmId, VmRef,
};
use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::{body::Incoming as Body, service::service_fn};
use serde::Serialize;
use serde_json::json;
use tokio::sync::watch;

use crate::{around::Around, guests, service::Workload};

pub const HOME: u8 = 1;
pub const ATTIC: u8 = 2;
pub const CELLAR: u8 = 3;
/// The only authority of the fleet, which is on no node.
const ROOT: u8 = 10;

/// The VM on the attic that the grant `agents` is bound to.
pub const PARENT: u8 = 1;
/// Another VM on the attic, which has no grant.
pub const LONER: u8 = 2;

pub fn key(n: u8) -> SoftwareKey {
    SoftwareKey::from_secret(&[n; 32]).unwrap()
}

pub fn sign<T: SignedPayload>(by: u8, payload: &T) -> Signed<T> {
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

fn alice(roster: &Roster) -> Creator {
    let found = roster.policy().unique(PolicyKind::User, &name("alice"));
    Creator::User(found.unwrap())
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
    project: UniqueName,
    incarnation: Option<Incarnation>,
    temporary: bool,
}

/// The other services of one node.
pub struct Services {
    pub node: NodeId,
    fleet: watch::Sender<Arc<Roster>>,
    transport: MemoryTransport,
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

    fn dialer(&self) -> Result<Arc<dyn Dialer>, Problem> {
        let peer = PeerIdentity::Endpoint {
            key: [0; 32],
            admitted: berth_fleet_core::Admitted::Node(self.node),
        };
        Ok(self.transport.dialer(peer))
    }

    async fn vm(&self, vm: VmId) -> Result<Target, Problem> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        let machine = lock(&self.vms).get(&vm).cloned();
        let machine = machine.ok_or_else(|| Problem::new(ProblemCode::NotFound, "no such VM"))?;
        let mut target = Target::vm(vm, self.node, machine.project, machine.chain);
        target.incarnation = machine.incarnation;
        target.temporary = machine.temporary;
        Ok(target)
    }

    async fn describe(&self, who: &WorkloadId) -> Result<Vm, Problem> {
        Ok(serde_json::from_value(json!({
            "kind": "vm",
            "metadata": {
                "id": who.vm, "name": "worker", "project": who.project.name,
                "projectId": who.project.id, "labels": {},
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
                "conditions": [], "missing": [], "userDataDigest": null, "abi": null,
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
    n: u8,
    pub services: Arc<Services>,
    pub store: Store,
    clock: Arc<TestClock>,
    pub workload: Arc<Workload>,
    pub guests: Arc<dyn Listener>,
    /// Acts on the next request and then closes the connection without an answer.
    pub lose_reply: AtomicBool,
    replay: Mutex<ReplayCache>,
}

impl Node {
    fn start(n: u8, services: Arc<Services>, store: Store, clock: Arc<TestClock>) -> Arc<Self> {
        let identity = NodeIdentity {
            id: node(n),
            name: name("some"),
            signer: Arc::new(key(n)),
            transport_key: [n; 32],
        };
        let (sender, guests) = guests::listener();
        let around = services.clone();
        let workload = Workload::new(identity, clock.clone(), store.clone(), around, sender);
        let node = Arc::new(Self {
            n,
            services,
            store,
            clock,
            workload: Arc::new(workload),
            guests,
            lose_reply: AtomicBool::new(false),
            replay: Mutex::default(),
        });
        node.listen();
        node
    }

    pub fn listen(self: &Arc<Self>) {
        let listener = self.services.transport.listen(self.services.node);
        let node = self.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let node = node.clone();
                async move { node.answer(request).await }
            });
            let limits = ServerLimits::default();
            serve(&*listener, service, limits, std::future::pending()).await;
        });
    }

    pub fn power_off(&self) {
        self.services.transport.disconnect(&self.services.node);
    }

    /// berthd as far as these tests need it: checks the proof and hands out a permit.
    async fn answer(&self, request: Request<Body>) -> io::Result<Response<Full<Bytes>>> {
        let (parts, body) = request.into_parts();
        let body = body.collect().await.map_err(io::Error::other)?.to_bytes();
        let reply = self.route(&parts, &body).await;
        if self.lose_reply.swap(false, Ordering::SeqCst) {
            return Err(io::ErrorKind::ConnectionReset.into());
        }
        let (status, body) = match reply {
            Ok(body) => (StatusCode::OK, body),
            Err(problem) => (
                StatusCode::from_u16(problem.status).unwrap(),
                serde_json::to_vec(&problem).unwrap(),
            ),
        };
        let mut response = Response::new(Full::new(body.into()));
        *response.status_mut() = status;
        Ok(response)
    }

    async fn route(&self, parts: &http::request::Parts, body: &[u8]) -> Result<Vec<u8>, Problem> {
        fn json(value: &impl Serialize) -> Vec<u8> {
            serde_json::to_vec(value).unwrap()
        }
        let peer: PeerIdentity = *parts.extensions.get().unwrap();
        let caller = self.caller(parts, body, peer.node())?;
        let read = |error: serde_json::Error| Problem::new(ProblemCode::Invalid, error.to_string());
        let path = parts.uri.path();
        if path == ops::NODERPC_LEASE.spec.path {
            let Principal::Workload(who) = &caller else {
                return Err(Problem::new(ProblemCode::Forbidden, "not for a guest"));
            };
            let request = serde_json::from_slice(body).map_err(read)?;
            return Ok(json(&self.workload.answer_lease(who, request).await?));
        }
        if path == ops::NODERPC_SETTLE.spec.path {
            let permit = self.permit(ops::NODERPC_SETTLE.spec.id, &caller)?;
            let request = serde_json::from_slice(body).map_err(read)?;
            return Ok(json(&self.workload.settle_lease(&permit, request).await?));
        }
        if path == ops::NODERPC_UNLEASE.spec.path {
            let permit = self.permit(ops::NODERPC_UNLEASE.spec.id, &caller)?;
            let request = serde_json::from_slice(body).map_err(read)?;
            return Ok(json(&self.workload.end_lease(&permit, request).await?));
        }
        assert_eq!(path, ops::NODERPC_LOCATE.spec.path);
        self.permit(ops::NODERPC_LOCATE.spec.id, &caller)?;
        let request: LocateRequest = serde_json::from_slice(body).map_err(read)?;
        let VmRef::Id(vm) = request.vm else {
            panic!("nobody looks for a name");
        };
        let records = self.record(vm).into_iter().collect();
        Ok(json(&LocateReply { records }))
    }

    fn caller(
        &self,
        parts: &http::request::Parts,
        body: &[u8],
        delivered_by: Option<NodeId>,
    ) -> Result<Principal, Problem> {
        let token = parts.headers[PROOF_HEADER].to_str().unwrap();
        let proof = Signed::<RequestProof>::from_token(token)?;
        let headers: Vec<_> = (parts.headers.iter())
            .map(|(name, value)| (name.as_str(), value.as_bytes()))
            .collect();
        let view = RequestView {
            method: parts.method.as_str(),
            path_and_query: parts.uri.path(),
            headers: &headers,
            body: ObservedBody::Complete(body),
            delivered_by,
        };
        let context = VerifyContext {
            me: self.services.node,
            keys: &*self.services.roster()?,
            // The proofs of a peer carry the time of this machine.
            now: SystemClock::default().now(),
            started: UnixMillis(0),
        };
        let verified = verify_request(&proof, &view, &context, &mut lock(&self.replay))?;
        Ok(verified.into_principal())
    }

    pub fn permit(&self, op: &'static str, principal: &Principal) -> Result<Permit, Problem> {
        let roster = self.services.roster()?;
        let me = self.services.node;
        let request = AccessRequest {
            op,
            privilege: Privilege::NodeRpc,
            guest: GuestExposure::Never,
            principal,
            target: &Target::of_node(TargetKind::Node, me),
            uses: &[],
            demand: None,
            grant: None,
            manager: None,
        };
        Ok(authorize(&roster.auth(me, self.clock.now()), &request)?)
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
        let temporary = self.services.vm(who.vm).await?.temporary;
        let request = AccessRequest {
            op,
            privilege,
            guest: GuestExposure::SelfOnly,
            principal: &Principal::Workload(who.clone()),
            target: &Target::workload(who.vm, me, Some(who.incarnation), temporary),
            uses: &[],
            demand: None,
            grant: None,
            manager: None,
        };
        Ok(authorize(&roster.auth(me, self.clock.now()), &request)?)
    }

    fn record(&self, vm: VmId) -> Option<Signed<VmRecord>> {
        let machine = lock(&self.services.vms).get(&vm).cloned()?;
        let now = self.clock.now();
        let record = VmRecord {
            fleet: self.services.roster().ok()?.fleet_id(),
            vm,
            node: self.services.node,
            epoch: Epoch(0),
            name: name("worker"),
            project: machine.project,
            spec_hash: Blake3::of(b"spec"),
            chain: machine.chain,
            reservation: ReservationId::new(now, rand::random()),
            at: now,
            hand_overs: Vec::new(),
        };
        Some(sign(self.n, &record))
    }

    /// The project that all the VMs are in.
    pub fn lab(&self) -> UniqueName {
        let roster = self.services.fleet.borrow();
        let lab = roster.policy().unique(PolicyKind::Project, &name("lab"));
        lab.unwrap()
    }

    pub fn boot(&self, n: u8, temporary: bool) {
        let creator = alice(&self.services.fleet.borrow());
        let machine = Machine {
            chain: OwnerChain::new(creator, vm(n), self.services.node),
            project: self.lab(),
            incarnation: Some(incarnation(1)),
            temporary,
        };
        lock(&self.services.vms).insert(vm(n), machine);
    }

    /// Creates the VM that a lease is for, as this node would.
    pub fn commit(&self, lease: &Signed<Lease>) -> Signed<VmRecord> {
        let lease = lease.peek_unverified().unwrap();
        let machine = Machine {
            chain: lease.child_chain(self.services.node).unwrap(),
            project: lease.project.clone(),
            incarnation: Some(incarnation(1)),
            temporary: true,
        };
        lock(&self.services.vms).insert(lease.child, machine);
        self.record(lease.child).unwrap()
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

    /// Removes a VM without telling anybody.
    pub fn lose(&self, vm: VmId) {
        lock(&self.services.vms).remove(&vm).unwrap();
    }

    pub async fn delete(&self, vm: VmId) {
        self.lose(vm);
        self.workload.release(vm).await.unwrap();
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
    pub home: Arc<Node>,
    pub attic: Arc<Node>,
    pub cellar: Arc<Node>,
}

impl Lab {
    pub fn new() -> Self {
        let clock = Arc::new(TestClock::default());
        let chain = found(clock.now());
        let (roster, _) = watch::channel(Arc::new(chain.roster().clone()));
        let transport = MemoryTransport::default();
        let start = |n| {
            let services = Arc::new(Services {
                node: node(n),
                fleet: roster.clone(),
                transport: transport.clone(),
                vms: Mutex::default(),
                audits: Mutex::default(),
                deleted: Mutex::default(),
                lookups: AtomicUsize::default(),
            });
            Node::start(n, services, Store::in_memory().unwrap(), clock.clone())
        };
        let lab = Self {
            home: start(HOME),
            attic: start(ATTIC),
            cellar: start(CELLAR),
            chain: Mutex::new(chain),
            roster,
            clock,
        };
        lab.attic.boot(PARENT, false);
        lab.attic.boot(LONER, false);
        lab.put("agents", &lab.grant(ceilings()));
        lab
    }

    pub fn roster(&self) -> Arc<Roster> {
        self.roster.borrow().clone()
    }

    pub fn skip(&self, time: Millis) {
        self.clock.skipped.fetch_add(time.0, Ordering::SeqCst);
    }

    fn append(&self, by: u8, change: &berth_fleet_core::Change) {
        let mut chain = lock(&self.chain);
        chain.append(sign(by, change)).unwrap();
        self.roster.send_replace(Arc::new(chain.roster().clone()));
    }

    /// Writes a change as the home node.
    pub fn submit(&self, op: RosterOp) {
        let roster = self.roster();
        let home = [HOME, ATTIC, CELLAR].into_iter();
        let home = home.into_iter().find(|n| node(*n) == roster.home());
        let change = roster.next(op, self.clock.now(), Origin::Authority);
        self.append(home.unwrap(), &change);
    }

    pub fn put(&self, called: &str, spec: &PolicySpec) {
        self.submit(put(called, spec));
    }

    /// By alice, for [`PARENT`].
    pub fn grant(&self, ceilings: Ceilings) -> PolicySpec {
        PolicySpec::Grant {
            spec: Box::new(GrantSpec {
                project: name("lab"),
                bind: ["parent".parse().unwrap()].into(),
                privileges: GUEST_GRANTABLE.iter().copied().collect(),
                ceilings,
                expires_at: None,
            }),
            resolved: GrantResolved {
                creator: alice(&self.roster()),
                bound: [(vm(PARENT), node(ATTIC))].into(),
                images: [(name("debian"), debian())].into(),
            },
        }
    }

    pub fn delete_grant(&self) {
        self.submit(RosterOp::DeletePolicy {
            kind: PolicyKind::Grant,
            name: name("agents"),
        });
    }

    pub fn move_home(&self, to: u8) {
        let (_, last, _) = self.roster().head();
        let change = lock(&self.chain).transfer_home(node(to), last, self.clock.now());
        self.append(ROOT, &change);
    }

    /// Waits until the children that an earlier home node may have leased are over.
    pub async fn home_takes_over(&self, node: &Node) {
        self.used(node).await;
        let longest = ceilings().max_ttl_seconds * 1_000;
        self.skip(Millis(longest + 4 * 60_000));
    }

    /// The same node after berthd restarted: the store and the VMs stay.
    pub fn restarted(&self, node: &Arc<Node>) -> Arc<Node> {
        Node::start(
            node.n,
            node.services.clone(),
            node.store.clone(),
            self.clock.clone(),
        )
    }

    pub async fn parent(&self) -> WorkloadId {
        self.attic.guest(vm(PARENT)).await
    }

    /// Creates a child of the granted VM, from the request to the report.
    pub async fn child_on(&self, host: &Node) -> VmId {
        let demand = demand(&[host.n]);
        let who = self.parent().await;
        let lease = self.attic.workload.lease(&who, None, &demand).await;
        let record = host.commit(&lease.unwrap());
        self.attic.workload.settle(record.clone()).await.unwrap();
        record.peek_unverified().unwrap().vm
    }

    /// What the ledger on a node has given out under the grant.
    pub async fn used(&self, node: &Node) -> u32 {
        let (roster, now) = (self.roster(), self.clock.now());
        let who = self.parent().await;
        let quota = node.workload.ledger.quota(&roster, now, &who);
        quota.await.unwrap()[0].usage.vms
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
    for (n, called, once) in [(ATTIC, "attic", 40), (CELLAR, "cellar", 41)] {
        let record = record(n, called, now);
        let id = InviteGrant::id_of(&key(once).public());
        let invite = InviteGrant {
            fleet,
            id,
            kind: InviteKind::Node {
                labels: record.labels.clone(),
                pools: record.pools.clone(),
                explicit_only: false,
            },
            key: key(once).public(),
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
                accept: sign(once, &accept),
            },
        });
    }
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
        vm_cpu_weight: 100,
        vm_memory: MiB(4096),
        vm_disk: GiB(20),
        max_ttl_seconds: 3600,
        persistent: false,
        nested: false,
        reach: Reach::Internet,
        images: [name("debian")].into(),
        networks: ["user".parse().unwrap()].into(),
        storage: [name("rack")].into(),
        host_forwards: 1,
        nodes: NodeCeiling::Any,
        max_depth: 2,
    }
}

/// A child that the grant allows, on one of these nodes.
pub fn demand(nodes: &[u8]) -> Demand {
    Demand {
        vcpus: 1,
        memory: MiB(1024),
        disk: GiB(10),
        ttl_seconds: Some(600),
        images: [(name("debian"), debian())].into(),
        networks: ["user".parse().unwrap()].into(),
        storage: [name("rack")].into(),
        host_forwards: 0,
        exposes: false,
        nested: false,
        reach: Reach::Internet,
        cpu_weight: 100,
        nodes: nodes.iter().copied().map(node).collect(),
        delegate: None,
    }
}
