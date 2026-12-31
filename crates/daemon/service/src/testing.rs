//! The test fleet uses a real roster so tests cannot grant rights the fleet would refuse.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
};

use async_trait::async_trait;
use roost_api::{
    AcceptInvite, AppendChange, Applied, AskProject, ClaimFleet, CreateInvite, CreateVm, Fleet,
    Image, ImageSpec, ImageState, ImageStatus, Invite, JoinFleet, Kind, Metadata, NoStatus, Node,
    NodeSettings, NodeSettingsObject, NodeSpec, PlanReply, PlanRequest, Problem, ProblemCode,
    ProjectContents, PutRequest, Relay, RelaySpec, Resource, RosterHead, RosterPage, RosterQuery,
    RosterSync, VmCreated,
};
use roost_auth::{
    NodeRef, Nodes, Permit, PolicyKind, PolicyObject, PolicySpec, Principal, Signed, Signer,
    SoftwareKey, Target, VerifyContext,
};
use roost_fleet_core::{
    Assurance, CallerEvidence, ChainStore, CommitReply, Decision, EvidenceUse, Genesis, ImageFacts,
    InviteAccept, InviteGrant, InviteKind, KeyBinding, KeyEvidence, KeyGrant, KeyOwner, NodeRecord,
    Origin, QuoteReply, QuoteRequest, RefusalClass, RejectedNode, ReserveReply, ReserveRequest,
    Roster, RosterOp, ScoredNode, VmRecord, unsuitable, verify_evidence,
};
use roost_types::{
    Arch, Blake3, Bytes64, Generation, InviteId, Labels, Manager, Millis, Name, NodeId, Sha256,
    UniqueName, UnixMillis, VmId, VmRef,
};
use tokio::sync::watch;

use crate::{
    Clock, Deps, FanoutCaller, FanoutReply, FleetService, ForwardReply, ForwardRequest,
    ImageContent, NodeIdentity, PlacementService, WriteOptions,
};

#[cfg(feature = "testing")]
pub use crate::{
    access::TestAccess, backup::TestBackup, storage::TestStorage, vm::TestVm,
    workload::TestWorkload,
};

pub fn key(n: u8) -> SoftwareKey {
    SoftwareKey::from_secret(&[n; 32]).expect("every secret is a key")
}

/// A clock that stands still until a test moves it.
pub struct TestClock(pub AtomicU64);

impl Clock for TestClock {
    fn now(&self) -> UnixMillis {
        UnixMillis(self.0.load(Ordering::Relaxed))
    }

    fn monotonic(&self) -> Millis {
        Millis(self.0.load(Ordering::Relaxed))
    }
}

pub fn metadata(id: String, name: Name, created_at: UnixMillis) -> Metadata {
    Metadata {
        id,
        name,
        project: None,
        project_id: None,
        labels: Labels::default(),
        generation: Generation(1),
        resource_version: "1".into(),
        managed_by: None,
        created_at,
        owner: None,
        partial: false,
    }
}

pub fn ready_image(node: NodeId, name: Name, facts: &ImageFacts, created_at: UnixMillis) -> Image {
    Image {
        kind: Kind::Image,
        metadata: metadata(name.to_string(), name, created_at),
        spec: ImageSpec {
            url: None,
            sha256: facts.digest,
            format: facts.format,
            arch: facts.arch,
            storage: Name::default_storage(),
        },
        status: ImageStatus {
            state: ImageState::Ready,
            node,
            size: facts.size,
            virtual_size: facts.virtual_size,
            imported_at: None,
            used_by: Vec::new(),
        },
    }
}

/// The key of the authority, which is on no node.
pub const AUTHORITY: u8 = 200;

pub struct TestFleet {
    me: NodeIdentity,
    clock: Arc<dyn Clock>,
    chain: Mutex<ChainStore>,
    roster: watch::Sender<Arc<Roster>>,
    settings: Mutex<Arc<NodeSettings>>,
    /// What [`FleetService::settings_manager`] answers.
    pub settings_manager: Mutex<Option<Manager>>,
    /// The keys of the nodes that joined, as numbers for [`key`].
    joined: Mutex<BTreeMap<NodeId, u8>>,
    /// What [`FleetService::locate`] finds. For [`FleetService::check_alone`], other nodes have it.
    pub records: Mutex<Vec<Signed<VmRecord>>>,
    /// As long as this is set, nobody answers [`FleetService::locate`],
    /// [`FleetService::ask_project`] and [`FleetService::catch_up`].
    pub silent: watch::Sender<bool>,
    /// The answers to the next [`FleetService::fanout`].
    pub replies: Mutex<Vec<FanoutReply>>,
    /// What this node asked others.
    pub forwarded: Mutex<Vec<ForwardRequest>>,
    /// The answer to the next [`FleetService::forward`]. Without one the other node is not there.
    pub answer: Mutex<Option<ForwardReply>>,
    pub asked: Mutex<Vec<(String, FanoutCaller)>>,
    pub asked_projects: Mutex<Vec<AskProject>>,
    /// What the other nodes have in a project. Without an entry a node has nothing, and with `None`
    /// it does not answer.
    pub contents: Mutex<BTreeMap<NodeId, Option<ProjectContents>>>,
    /// What [`FleetService::catch_up`] brings. With `None` the home node does not answer.
    pub news: Mutex<Option<Vec<RosterOp>>>,
    /// How often this node asked for them.
    pub asked_for_news: AtomicU32,
    /// What the lists of the fleet have. None of it is in the roster because of that.
    pub nodes: Mutex<Vec<Node>>,
    pub relays: Mutex<Vec<Relay>>,
    pub invites: Mutex<Vec<Invite>>,
}

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

fn record(name: &Name, key: &dyn Signer, transport_key: [u8; 32], at: UnixMillis) -> NodeRecord {
    NodeRecord {
        id: NodeId::from_digest(&key.public().digest()),
        name: name.clone(),
        sign_key: key.public(),
        transport_key,
        arch: Arch::X86_64,
        labels: Labels::default(),
        pools: [].into(),
        explicit_only: false,
        addrs: Vec::new(),
        joined: at,
    }
}

fn refused(error: impl std::fmt::Display) -> Problem {
    Problem::new(ProblemCode::Conflict, error.to_string())
}

fn unsupported<T>(what: &str) -> Result<T, Problem> {
    Err(Problem::not_implemented(what))
}

impl TestFleet {
    /// A fleet of one node, which is its home.
    pub fn new(deps: &Deps) -> Arc<Self> {
        Self::with_node(deps.node.clone(), deps.clock.clone())
    }

    pub(crate) fn with_node(me: NodeIdentity, clock: Arc<dyn Clock>) -> Arc<Self> {
        Self::with_node_arch(me, clock, Arch::X86_64)
    }

    pub fn with_node_arch(me: NodeIdentity, clock: Arc<dyn Clock>, arch: Arch) -> Arc<Self> {
        let now = clock.now();
        let authority = key(AUTHORITY);
        let genesis = Genesis {
            salt: [1; 16],
            created: now,
            authority: authority.public(),
            assurance: Assurance::Software,
            home: NodeRecord {
                arch,
                ..record(&me.name, &*me.signer, me.transport_key, now)
            },
        };
        let genesis = Signed::sign(&genesis, &authority).expect("a genesis can be signed");
        let chain = ChainStore::new(genesis).expect("the genesis is valid");
        Arc::new(Self {
            roster: watch::Sender::new(Arc::new(chain.roster().clone())),
            chain: Mutex::new(chain),
            me,
            clock,
            settings: Mutex::default(),
            settings_manager: Mutex::default(),
            joined: Mutex::default(),
            records: Mutex::default(),
            silent: watch::Sender::new(false),
            replies: Mutex::default(),
            forwarded: Mutex::default(),
            answer: Mutex::default(),
            asked: Mutex::default(),
            asked_projects: Mutex::default(),
            contents: Mutex::default(),
            news: Mutex::new(Some(Vec::new())),
            asked_for_news: AtomicU32::default(),
            nodes: Mutex::default(),
            relays: Mutex::default(),
            invites: Mutex::default(),
        })
    }

    fn append(&self, op: RosterOp, origin: Origin, by: &dyn Signer) -> Result<(), Problem> {
        let mut chain = lock(&self.chain);
        let change = chain.roster().next(op, self.clock.now(), origin);
        let change = Signed::sign(&change, by).map_err(refused)?;
        chain.append(change).map_err(refused)?;
        self.roster.send_replace(Arc::new(chain.roster().clone()));
        Ok(())
    }

    /// As the home node, for the authority. Panics if the fleet refuses it.
    pub fn apply(&self, op: RosterOp) {
        let other = lock(&self.joined).get(&self.roster().home()).copied();
        let applied = match other {
            Some(home) => self.append(op, Origin::Authority, &key(home)),
            None => self.append(op, Origin::Authority, &*self.me.signer),
        };
        applied.expect("the fleet refuses the change");
    }

    pub fn put(&self, name: &str, spec: &PolicySpec) {
        self.put_managed(name, None, spec);
    }

    pub fn put_managed(&self, name: &str, manager: Option<&str>, spec: &PolicySpec) {
        let name = name.parse().expect("a valid name");
        let manager = manager.map(|manager| manager.parse().expect("a valid manager"));
        let object = PolicyObject::new(name, Labels::default(), manager, spec);
        let object = object.expect("the object can be written");
        self.apply(RosterOp::PutPolicy(Box::new(object)));
    }

    /// Whoever or whatever has the name now.
    pub fn unique(&self, kind: PolicyKind, name: &str) -> UniqueName {
        let name = name.parse().expect("a valid name");
        let found = self.roster().policy().unique(kind, &name);
        found.expect("nothing has the name")
    }

    /// The key `n` as a device of a user, to be approved.
    pub fn device(&self, user: &str, name: &str, n: u8) -> KeyGrant {
        KeyGrant {
            name: name.parse().expect("a valid name"),
            key: key(n).public(),
            owner: KeyOwner::Device {
                user: self.unique(PolicyKind::User, user),
            },
            assurance: Assurance::Software,
            roles_ceiling: None,
            not_after: None,
        }
    }

    pub fn token(&self, user: &str, name: &str, n: u8) -> KeyGrant {
        KeyGrant {
            owner: KeyOwner::Token {
                user: self.unique(PolicyKind::User, user),
            },
            ..self.device(user, name, n)
        }
    }

    /// Lets the authority approve a key.
    pub fn approve(&self, grant: &KeyGrant) -> Signed<KeyBinding> {
        let binding = self.roster().approval(grant.clone(), None);
        Signed::sign(&binding, &key(AUTHORITY)).expect("a binding can be signed")
    }

    /// Makes the key of this node an authority, as it is in a fleet that nobody has claimed.
    pub fn trust_home(&self) {
        let op = RosterOp::AddAuthority {
            key: self.me.signer.public(),
            name: self.me.name.clone(),
            assurance: Assurance::Software,
        };
        let added = self.append(op, Origin::Authority, &key(AUTHORITY));
        added.expect("the authority adds another one");
    }

    pub fn add_key(&self, key: KeyGrant) {
        let evidence = KeyEvidence::Binding(self.approve(&key));
        self.apply(RosterOp::AddKey { key, evidence });
    }

    /// Lets the node with the key `n` join.
    pub fn add_node(&self, name: &str, n: u8) -> NodeId {
        self.add_node_with_arch(name, n, Arch::X86_64)
    }

    pub fn add_node_with_arch(&self, name: &str, n: u8, arch: Arch) -> NodeId {
        let name: Name = name.parse().expect("a valid name");
        let own = key(n);
        let mut record = record(&name, &own, [n; 32], self.clock.now());
        record.arch = arch;
        // Each invite counts once, also for a node that comes back.
        let mut once = [n.wrapping_add(100); 32];
        let changes = lock(&self.chain).changes().len() as u64;
        once[..8].copy_from_slice(&changes.to_le_bytes());
        let once = SoftwareKey::from_secret(&once).expect("every secret is a key");
        let id = InviteGrant::id_of(&once.public());
        let invite = InviteGrant {
            fleet: self.roster().fleet_id(),
            id,
            kind: InviteKind::Node {
                labels: record.labels.clone(),
                pools: record.pools.clone(),
                explicit_only: record.explicit_only,
            },
            key: once.public(),
            not_after: UnixMillis(u64::MAX),
        };
        let accept = InviteAccept {
            invite: id,
            name,
            sign_key: own.public(),
            transport_key: Some(record.transport_key),
            arch: Some(record.arch),
        };
        let evidence = KeyEvidence::Invite {
            invite: Signed::sign(&invite, &key(AUTHORITY)).expect("an invite can be signed"),
            accept: Signed::sign(&accept, &once).expect("an accept can be signed"),
        };
        let node = record.id;
        lock(&self.joined).insert(node, n);
        self.apply(RosterOp::AddNode { record, evidence });
        node
    }

    /// Makes another node the home.
    pub fn move_home(&self, node: NodeId) {
        let op = RosterOp::TransferHome { node };
        let moved = {
            let mut chain = lock(&self.chain);
            let last = chain.changes().len() as u64;
            let change = chain.transfer_home(node, last, self.clock.now());
            assert_eq!(change.op, op);
            let change = Signed::sign(&change, &key(AUTHORITY)).expect("a change can be signed");
            chain.append(change).map(|()| chain.roster().clone())
        };
        let roster = moved.expect("the fleet refuses the new home");
        self.roster.send_replace(Arc::new(roster));
    }

    pub fn set_settings(&self, settings: NodeSettings) {
        *lock(&self.settings) = Arc::new(settings);
    }

    fn head(&self) -> RosterHead {
        let (epoch, seq, head) = self.roster().head();
        RosterHead { epoch, seq, head }
    }
}

#[async_trait]
impl FleetService for TestFleet {
    fn roster(&self) -> Arc<Roster> {
        self.roster.borrow().clone()
    }

    fn roster_changes(&self) -> watch::Receiver<Arc<Roster>> {
        self.roster.subscribe()
    }

    fn node_facts(&self) -> Arc<Nodes> {
        Arc::new(self.roster().facts().clone())
    }

    async fn info(&self, permit: &Permit) -> Result<Fleet, Problem> {
        permit.require("fleet.get")?;
        let (roster, head) = (self.roster(), self.head());
        Ok(Fleet {
            id: roster.fleet_id(),
            node: self.me.id,
            home: roster.home(),
            claimed: true,
            authorities: Vec::new(),
            epoch: head.epoch,
            seq: head.seq,
            head: head.head,
        })
    }

    async fn roster_page(
        &self,
        permit: &Permit,
        _query: RosterQuery,
    ) -> Result<RosterPage, Problem> {
        permit.require("roster.get")?;
        unsupported("roster.get")
    }

    async fn append(
        &self,
        _change: AppendChange,
        _from: Option<NodeId>,
    ) -> Result<RosterHead, Problem> {
        unsupported("roster.append")
    }

    async fn submit(
        &self,
        _permit: &Permit,
        op: RosterOp,
        origin: Origin,
    ) -> Result<RosterHead, Problem> {
        self.append(op, origin, &*self.me.signer)?;
        Ok(self.head())
    }

    async fn claim(&self, permit: &Permit, _claim: ClaimFleet) -> Result<Fleet, Problem> {
        permit.require("fleet.claim")?;
        unsupported("fleet.claim")
    }

    async fn join(&self, permit: &Permit, _join: JoinFleet) -> Result<Fleet, Problem> {
        permit.require("fleet.join")?;
        unsupported("fleet.join")
    }

    async fn invite_target(&self, _invite: InviteId) -> Result<Target, Problem> {
        Ok(Target::fleet())
    }

    async fn invites(&self, _principal: &Principal) -> Result<Vec<Invite>, Problem> {
        Ok(lock(&self.invites).clone())
    }

    async fn create_invite(
        &self,
        permit: &Permit,
        _invite: CreateInvite,
    ) -> Result<Invite, Problem> {
        permit.require("invite.create")?;
        unsupported("invite.create")
    }

    async fn revoke_invite(&self, permit: &Permit) -> Result<(), Problem> {
        permit.require("invite.delete")?;
        unsupported("invite.delete")
    }

    async fn accept(&self, _accept: AcceptInvite) -> Result<RosterPage, Problem> {
        unsupported("invite.accept")
    }

    async fn node_target(&self, node: &NodeRef) -> Result<Target, Problem> {
        let nodes = self.node_facts();
        let known = nodes.values().find(|facts| match node {
            NodeRef::Id(id) => facts.id == *id,
            NodeRef::Name(name) => facts.name == *name,
        });
        let known = known.map(|facts| Target::node(facts.id, &nodes));
        known.ok_or_else(|| Problem::new(ProblemCode::NotFound, "there is no such node"))
    }

    async fn nodes(&self, _principal: &Principal, _local: bool) -> Result<Vec<Node>, Problem> {
        Ok(lock(&self.nodes).clone())
    }

    async fn node(&self, permit: &Permit) -> Result<Node, Problem> {
        permit.require("node.get")?;
        unsupported("node.get")
    }

    async fn put_node(
        &self,
        permit: &Permit,
        _put: PutRequest<NodeSpec>,
        _options: WriteOptions,
    ) -> Result<Applied<Node>, Problem> {
        permit.require("node.put")?;
        unsupported("node.put")
    }

    async fn remove_node(&self, permit: &Permit, _options: WriteOptions) -> Result<(), Problem> {
        permit.require("node.delete")?;
        unsupported("node.delete")
    }

    fn own_settings(&self) -> Arc<NodeSettings> {
        lock(&self.settings).clone()
    }

    async fn settings_manager(&self) -> Result<Option<Manager>, Problem> {
        Ok(lock(&self.settings_manager).clone())
    }

    async fn settings(&self, permit: &Permit) -> Result<NodeSettingsObject, Problem> {
        permit.require("node.settings.get")?;
        // As if they were in a manifest.
        let metadata = Metadata {
            resource_version: "1-1".to_owned(),
            managed_by: Some("nix".parse().expect("a valid name")),
            ..metadata(self.me.id.to_string(), self.me.name.clone(), UnixMillis(0))
        };
        Ok(Resource {
            kind: Kind::NodeSettings,
            metadata,
            spec: NodeSettings::clone(&self.own_settings()),
            status: NoStatus {},
        })
    }

    async fn put_settings(
        &self,
        permit: &Permit,
        _settings: PutRequest<NodeSettings>,
        options: WriteOptions,
    ) -> Result<Applied<NodeSettingsObject>, Problem> {
        permit.require("node.settings.put")?;
        let manager = self.settings_manager().await?;
        (options.permitted_by(permit)).manager_after(Some(manager.as_ref()))?;
        unsupported("node.settings.put")
    }

    async fn relay_target(&self, relay: &Name) -> Result<Target, Problem> {
        Ok(Target::relay(relay.clone()))
    }

    async fn relays(&self, _principal: &Principal) -> Result<Vec<Relay>, Problem> {
        Ok(lock(&self.relays).clone())
    }

    async fn relay(&self, permit: &Permit) -> Result<Relay, Problem> {
        permit.require("relay.get")?;
        unsupported("relay.get")
    }

    async fn put_relay(
        &self,
        permit: &Permit,
        _relay: PutRequest<RelaySpec>,
        _options: WriteOptions,
    ) -> Result<Applied<Relay>, Problem> {
        permit.require("relay.put")?;
        unsupported("relay.put")
    }

    async fn delete_relay(&self, permit: &Permit, _options: WriteOptions) -> Result<(), Problem> {
        permit.require("relay.delete")?;
        unsupported("relay.delete")
    }

    async fn check_alone(
        &self,
        vm: &VmRef,
        _project: &Name,
        _caller: &Principal,
    ) -> Result<(), Problem> {
        let has_name = |signed: &Signed<VmRecord>| {
            let record = signed.peek_unverified();
            record.is_ok_and(|record| VmRef::Name(record.name) == *vm)
        };
        if lock(&self.records).iter().any(has_name) {
            return Err(Problem::new(ProblemCode::ClaimedTwice, "two nodes have it"));
        }
        Ok(())
    }

    async fn check_free(
        &self,
        name: &Name,
        project: &Name,
        _vm: VmId,
        caller: &Principal,
    ) -> Result<(), Problem> {
        let name = VmRef::Name(name.clone());
        let taken = |_| Problem::new(ProblemCode::AlreadyExists, "another node has the name");
        (self.check_alone(&name, project, caller).await).map_err(taken)
    }

    async fn locate(&self, vm: &VmRef, project: &Name) -> Result<Signed<VmRecord>, Problem> {
        let mut silent = self.silent.subscribe();
        let _ = silent.wait_for(|silent| !silent).await;
        let records = lock(&self.records);
        let found = records.iter().find(|signed| {
            let record = signed.verify(signed.claimed_key());
            record.is_ok_and(|record| match vm {
                VmRef::Id(id) => record.vm == *id,
                VmRef::Name(name) => {
                    record.name == *name && self.roster().policy().is_in(&record.project, project)
                }
            })
        });
        let found = found.cloned();
        found.ok_or_else(|| Problem::new(ProblemCode::NotFound, "there is no such VM"))
    }

    async fn forward(&self, request: ForwardRequest) -> Result<ForwardReply, Problem> {
        lock(&self.forwarded).push(request);
        let detail = "the other node is not there";
        let nobody = || Problem::new(ProblemCode::HostUnreachable, detail);
        lock(&self.answer).take().ok_or_else(nobody)
    }

    async fn fanout(
        &self,
        path_and_query: &str,
        caller: FanoutCaller,
    ) -> Result<Vec<FanoutReply>, Problem> {
        lock(&self.asked).push((path_and_query.to_owned(), caller));
        Ok(std::mem::take(&mut *lock(&self.replies)))
    }

    async fn ask_project(
        &self,
        ask: AskProject,
    ) -> Result<Vec<FanoutReply<ProjectContents>>, Problem> {
        lock(&self.asked_projects).push(ask);
        let mut silent = self.silent.subscribe();
        let _ = silent.wait_for(|silent| !silent).await;
        let contents = lock(&self.contents);
        let roster = self.roster();
        let others = roster.nodes().filter(|node| node.id != self.me.id);
        let reply = |node: &NodeRecord| FanoutReply {
            node: node.id,
            name: node.name.clone(),
            reply: match contents.get(&node.id) {
                None => Ok(ProjectContents::default()),
                Some(Some(contents)) => Ok(*contents),
                Some(None) => Err(Problem::new(ProblemCode::Unreachable, "no answer in time")),
            },
        };
        Ok(others.map(reply).collect())
    }

    async fn catch_up(&self) -> Result<(), Problem> {
        self.asked_for_news.fetch_add(1, Ordering::SeqCst);
        let mut silent = self.silent.subscribe();
        let _ = silent.wait_for(|silent| !silent).await;
        let Some(news) = lock(&self.news).as_mut().map(std::mem::take) else {
            let detail = "the home node does not answer";
            return Err(Problem::new(ProblemCode::Unreachable, detail));
        };
        news.into_iter().for_each(|op| self.apply(op));
        Ok(())
    }

    async fn open_image(
        &self,
        _node: NodeId,
        _digest: &Sha256,
        _name: Option<&Name>,
    ) -> Result<ImageContent, Problem> {
        unsupported("image.content")
    }

    async fn answer_quote(
        &self,
        permit: &Permit,
        _request: QuoteRequest,
    ) -> Result<QuoteReply, Problem> {
        permit.require("noderpc.quote")?;
        unsupported("noderpc.quote")
    }

    async fn answer_reserve(
        &self,
        permit: &Permit,
        _request: ReserveRequest,
    ) -> Result<ReserveReply, Problem> {
        permit.require("noderpc.reserve")?;
        unsupported("noderpc.reserve")
    }

    async fn answer_created(
        &self,
        permit: &Permit,
        _request: ReserveRequest,
    ) -> Result<VmCreated, Problem> {
        permit.require("noderpc.created")?;
        unsupported("noderpc.created")
    }

    async fn answer_roster(
        &self,
        permit: &Permit,
        _sync: RosterSync,
    ) -> Result<RosterPage, Problem> {
        permit.require("noderpc.roster")?;
        unsupported("noderpc.roster")
    }
}

/// Says that a VM fits on every node that its spec allows, and puts it on this one after it
/// has checked the evidence like another node would. A manager gets the VM again that it has here.
///
/// While the second is true, every request may have made its VM before, as after a commit whose answer
/// was lost. The third says whose VM the last plan was for.
pub struct TestPlacement(
    pub Deps,
    pub Arc<AtomicBool>,
    pub Arc<Mutex<Option<Manager>>>,
);

#[async_trait]
impl PlacementService for TestPlacement {
    async fn plan(
        &self,
        permit: &Permit,
        request: PlanRequest,
        manager: Option<Manager>,
    ) -> Result<PlanReply, Problem> {
        permit.require("placement.plan")?;
        *lock(&self.2) = manager;
        let roster = self.0.late.fleet()?.roster();
        let reasons = |node: &NodeRecord| unsuitable(&request.spec.placement, node);
        let (fitting, others): (Vec<_>, Vec<_>) =
            (roster.nodes()).partition(|node| reasons(node).is_empty());
        let fits = |node: &NodeRecord| ScoredNode {
            backend: None,
            node: node.id,
            name: node.name.clone(),
            total: 0,
            headroom: 0,
            cached: 0,
            near: 0,
            history: 0,
            wishes: 0,
        };
        let rejected = |node: &NodeRecord| RejectedNode {
            node: node.id,
            name: node.name.clone(),
            reasons: reasons(node),
            unsupported: Vec::new(),
            excluded: true,
        };
        Ok(PlanReply {
            decision: Decision {
                chosen: fitting.into_iter().map(fits).collect(),
                rejected: others.into_iter().map(rejected).collect(),
            },
            pins: [].into(),
            lifetime: None,
        })
    }

    async fn create(
        &self,
        permit: &Permit,
        request: CreateVm,
        body: Vec<u8>,
        evidence: CallerEvidence,
        manager: Option<Manager>,
    ) -> Result<VmCreated, Problem> {
        let me = self.0.node.id;
        let roster = self.0.late.fleet()?.roster();
        let context = VerifyContext {
            me,
            keys: &*roster,
            now: self.0.clock.now(),
            started: UnixMillis(0),
        };
        let digest = Blake3::of(&body);
        let caller = verify_evidence(&evidence, digest, me, &context, EvidenceUse::Quote)?;
        if Some(caller.principal()) != permit.principal() || caller.manager() != manager.as_ref() {
            return Err(refused("the evidence is for somebody else"));
        }
        let vm = request.id.ok_or_else(|| refused("the VM has no id"))?;
        let admission = self.0.late.admission()?;
        if manager.is_some() {
            let called = VmRef::Name(request.name.clone());
            let known = self.0.late.vms()?.target(&called, &request.project).await;
            if let Ok(known) = known
                && known.managed_by == manager
                && let Some(known) = known.vm
            {
                return admission.created(known).await;
            }
        }
        let is_leased = evidence.lease.is_some();
        let reserve = ReserveRequest {
            vm,
            create: Bytes64(body),
            evidence,
            manager,
        };
        match admission.reserve(permit, reserve).await? {
            ReserveReply::Reserved(reservation) => match admission.commit(reservation).await? {
                CommitReply::Committed(record) => {
                    if is_leased {
                        self.0.late.workload()?.settle(record).await?;
                    }
                    admission.created(vm).await
                }
                other => Err(refused(format!("{other:?}"))),
            },
            ReserveReply::Existing(_) => admission.created(vm).await,
            ReserveReply::Refuse(refusal) if refusal.class == RefusalClass::Policy => {
                Err(Problem::new(ProblemCode::Forbidden, refusal.reason))
            }
            other => Err(refused(format!("{other:?}"))),
        }
    }

    async fn may_have_made(&self, vm: VmId, _project: &Name) -> Result<bool, Problem> {
        let is_unsure = self.1.load(Ordering::Relaxed);
        Ok(is_unsure || self.0.late.admission()?.created(vm).await.is_ok())
    }

    async fn managed(
        &self,
        _manager: &Manager,
        project: &Name,
        name: &Name,
    ) -> Result<NodeId, Problem> {
        let name = VmRef::Name(name.clone());
        self.0.late.fleet()?.locate(&name, project).await?;
        Err(Problem::new(
            ProblemCode::ExistsUnmanaged,
            "nobody asked here for the VM of this name",
        ))
    }
}
