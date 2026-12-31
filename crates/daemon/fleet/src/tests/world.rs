//! Nodes in one process, which reach each other over the in-memory transport.

use std::{
    collections::BTreeMap,
    convert::Infallible,
    io,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use http::{HeaderValue, Method, Request, Response, header::UPGRADE};
use http_body_util::{BodyExt as _, Full};
use hyper::{body::Incoming, service::service_fn};
use roost_api::{
    AcceptInvite, ClaimFleet, CreateInvite, CreateVm, Fleet, IMAGE_FACTS_HEADER, JoinFleet, NewKey,
    PROOF_HEADER, Payload, PlanReply, PlanRequest, Problem, ProblemCode, RosterPage, VmCreated,
    find,
};
use roost_auth::{
    AccessRequest, BodyDigest, ChannelPrincipal, Creator, NodeRef, ObservedBody, Permit,
    PolicyKind, Principal, ReplayCache, RequestProof, RequestTarget, RequestView, Signed,
    Signer as _, SoftwareKey, Target, UserVia, VerifyContext, authorize, covered_headers,
    verify_request,
};
use roost_client::{ProofScope, RequestSigner, node_address};
use roost_fleet_core::{
    Admitted, Assurance, CallerEvidence, Change, InviteGrant, InviteKind, InviteToken, NodeAddr,
    QUOTE_DEADLINE, SecretBytes,
};
use roost_host::FakeEffects;
use roost_hostfx::Paths;
use roost_privd_proto::HostMode;
use roost_service::{
    Backend, BackendSelection, Clock, Deps, Late, NodeConfig, NodeIdentity, SomeServices,
    SystemClock,
};
use roost_store::Store;
use roost_transport::{
    BoxIo, Connection, DialError, Dialer, MemoryTransport, PathInfo, PeerIdentity, ServerLimits,
    accept_upgrade, send, serve,
};
use roost_types::{DeviceId, Labels, MiB, Millis, Name, NodeId, UniqueName, UnixMillis, VmId};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _, copy, split},
    sync::{OnceCell, watch},
    task::AbortHandle,
    time::Instant,
};

use super::fakes::Fake;
use crate::{
    FleetServices,
    join::Door,
    open,
    peers::{attach, parse, request},
};

pub use roost_service::testing::key;

/// Real time, which a test can move forward for the services. Signatures between nodes keep the
/// real one.
pub struct TestClock {
    real: SystemClock,
    ahead: AtomicU64,
}

impl TestClock {
    pub fn skip(&self, time: Millis) {
        self.ahead.fetch_add(time.0, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now(&self) -> UnixMillis {
        self.real
            .now()
            .after(Millis(self.ahead.load(Ordering::SeqCst)))
    }

    fn monotonic(&self) -> Millis {
        Millis(self.real.monotonic().0 + self.ahead.load(Ordering::SeqCst))
    }
}

/// When a node loses its power.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Dies {
    Before,
    After,
}

pub struct TestNode {
    pub deps: Deps,
    pub fake: Arc<Fake>,
    pub fleet: FleetServices,
    pub host: Arc<FakeEffects>,
    transport: MemoryTransport,
    replay: Mutex<ReplayCache>,
    /// See [`VerifyContext::started`].
    pub started: Mutex<UnixMillis>,
    fault: Mutex<Option<(String, Dies)>>,
    /// Requests for this path get no answer.
    pub silent_at: Mutex<Option<&'static str>>,
    /// A change that comes after those in the chain, for a node of a later version.
    pub newer: Mutex<Option<Signed<Change>>>,
    /// Its answers say more than this version knows.
    pub is_newer: AtomicBool,
    server: Mutex<Option<AbortHandle>>,
    stopped: OnceCell<()>,
    has_power: Arc<AtomicBool>,
    restarts: Restarts,
    dialer: Arc<dyn Dialer>,
    /// The other nodes let it in no more.
    pub turned_away: Arc<AtomicBool>,
    /// Proofs that arrived here, for a node that wants to use them for something else.
    pub seen: Mutex<Vec<Signed<RequestProof>>>,
    pub dir: Arc<TempDir>,
}

pub fn name(text: &str) -> Name {
    text.parse().unwrap()
}

/// How often each node came back without a goodbye to those that were connected to it.
type Restarts = Arc<watch::Sender<BTreeMap<NodeId, u32>>>;

/// Dials for a node as long as that has power.
struct Powered {
    dialer: Arc<dyn Dialer>,
    has_power: Arc<AtomicBool>,
    turned_away: Arc<AtomicBool>,
    restarts: Restarts,
}

struct Replaceable {
    connection: Arc<dyn Connection>,
    to: NodeId,
    restarts: watch::Receiver<BTreeMap<NodeId, u32>>,
}

#[async_trait]
impl Connection for Replaceable {
    fn peer(&self) -> &PeerIdentity {
        self.connection.peer()
    }

    async fn open(&self) -> io::Result<BoxIo> {
        self.connection.open().await
    }

    fn path(&self) -> PathInfo {
        self.connection.path()
    }

    async fn replaced(&self) {
        let mut restarts = self.restarts.clone();
        let before = self.restarts.borrow().get(&self.to).copied();
        let is_new = |now: &BTreeMap<_, _>| now.get(&self.to).copied() != before;
        if restarts.wait_for(is_new).await.is_err() {
            std::future::pending().await
        }
    }
}

#[async_trait]
impl Dialer for Powered {
    async fn dial(&self, to: &NodeAddr) -> Result<Arc<dyn Connection>, DialError> {
        if self.turned_away.load(Ordering::SeqCst) {
            let stranger = "no node of this fleet has this endpoint key";
            return Err(DialError::NotAdmitted(stranger.into()));
        }
        let connection = self.dialer.dial(to).await;
        // It may have gone just now, and nothing would cut this connection any more.
        if !self.has_power.load(Ordering::SeqCst) {
            return Err(DialError::Unreachable("this node has no power".into()));
        }
        Ok(Arc::new(Replaceable {
            connection: connection?,
            to: to.node,
            restarts: self.restarts.subscribe(),
        }))
    }
}

struct TestDoor(MemoryTransport);

#[async_trait]
impl Door for TestDoor {
    async fn knock(
        &self,
        invite: &InviteToken,
        accept: AcceptInvite,
    ) -> Result<RosterPage, Problem> {
        let id = invite.grant.peek_unverified()?.id;
        let dialer = self.0.dialer(PeerIdentity::Endpoint {
            key: [0; 32],
            admitted: Admitted::Invite(id),
        });
        let unreachable =
            |why: String| Problem::new(ProblemCode::HomeUnreachable, format!("no home: {why}"));
        let connection =
            (dialer.dial(&invite.home).await).map_err(|e| unreachable(e.to_string()))?;
        let io = (connection.open().await).map_err(|e| unreachable(e.to_string()))?;
        let body = serde_json::to_vec(&accept).unwrap().into();
        let request = request(roost_api::Method::Post, "/v1/fleet/accept", body)?;
        let reply = (send(io, request).await).map_err(|e| unreachable(e.to_string()))?;
        let status = reply.status().as_u16();
        let body = reply.into_body().collect().await.unwrap().to_bytes();
        parse(status, &body).map_err(|e| e.into_problem(ProblemCode::HomeUnreachable))
    }
}

impl TestNode {
    pub fn id(&self) -> NodeId {
        self.deps.node.id
    }

    /// Whoever has the name now.
    pub fn creator(&self, user: &str) -> Creator {
        let found = (self.roster().policy()).unique(PolicyKind::User, &name(user));
        Creator::User(found.unwrap())
    }

    pub fn project(&self, called: &str) -> UniqueName {
        let found = (self.roster().policy()).unique(PolicyKind::Project, &name(called));
        found.unwrap()
    }

    pub fn roster(&self) -> Arc<roost_fleet_core::Roster> {
        self.fleet.fleet.roster()
    }

    /// Root on this node.
    pub fn root(&self) -> Principal {
        Principal::LocalAdmin {
            node: self.id(),
            uid: 0,
            manifest: None,
        }
    }

    pub fn permit(
        &self,
        op: &'static str,
        principal: &Principal,
        target: &Target,
    ) -> Result<Permit, Problem> {
        let spec = find(op).unwrap();
        let access = AccessRequest {
            op,
            privilege: spec.privilege.unwrap(),
            guest: spec.guest,
            principal,
            target,
            uses: &[],
            demand: None,
            grant: None,
            manager: None,
        };
        let roster = self.roster();
        let context = roster.auth(self.id(), self.deps.clock.now());
        Ok(authorize(&context, &access)?)
    }

    pub fn as_root(&self, op: &'static str, target: &Target) -> Permit {
        self.permit(op, &self.root(), target).unwrap()
    }

    pub fn node_target(&self, node: NodeId) -> Target {
        Target::node(node, &self.fleet.fleet.node_facts())
    }

    pub fn signer(&self) -> RequestSigner {
        RequestSigner::node(self.roster().fleet_id(), self.deps.node.signer.clone())
    }

    /// The next request for this path costs the node its power, before or after it has its effect.
    pub fn die_at(&self, path: &str, when: Dies) {
        *self.fault.lock().unwrap() = Some((path.to_owned(), when));
    }

    fn dies(&self, path: &str, now: Dies) -> bool {
        let mut fault = self.fault.lock().unwrap();
        let hit = fault
            .as_ref()
            .is_some_and(|(at, when)| at == path && *when == now);
        if hit {
            *fault = None;
            self.has_power.store(false, Ordering::SeqCst);
            self.transport.disconnect(&self.id());
        }
        hit
    }

    pub fn is_off(&self) -> bool {
        !self.has_power.load(Ordering::SeqCst)
    }

    /// The services stay in memory and go on trying, which must reach nobody.
    pub fn power_off(&self) {
        self.has_power.store(false, Ordering::SeqCst);
        self.transport.disconnect(&self.id());
        if let Some(server) = self.server.lock().unwrap().take() {
            server.abort();
        }
    }

    /// For a node that [`World::starts_slowly`] kept from it.
    pub fn can_dial(&self) {
        self.deps.late.fill_some(SomeServices {
            dialer: Some(self.dialer.clone()),
            ..SomeServices::default()
        });
    }

    pub fn power_on(self: &Arc<Self>) {
        self.power_off();
        // In this order, or what it begins in between could not be cut.
        let listener = self.transport.listen(self.id());
        self.has_power.store(true, Ordering::SeqCst);
        let node = self.clone();
        let service = service_fn(move |request| {
            let node = node.clone();
            async move { Ok::<_, Infallible>(node.respond(request).await) }
        });
        let server = tokio::spawn(async move {
            serve(
                &*listener,
                service,
                ServerLimits::default(),
                std::future::pending(),
            )
            .await;
        });
        *self.server.lock().unwrap() = Some(server.abort_handle());
    }

    /// It was killed, and nobody hears of those requests that [`Self::silent_at`] kept.
    pub fn comes_back(&self) {
        *self.silent_at.lock().unwrap() = None;
        let restarts = &self.restarts;
        restarts.send_modify(|restarts| *restarts.entry(self.id()).or_default() += 1);
    }

    async fn respond(&self, request: Request<Incoming>) -> Response<Full<Bytes>> {
        let path = request.uri().path().to_owned();
        let is_silent = *self.silent_at.lock().unwrap() == Some(path.as_str());
        if is_silent || self.dies(&path, Dies::Before) {
            std::future::pending::<()>().await;
        }
        let reply = match self.answer(request).await {
            Ok(reply) => reply,
            Err(problem) => {
                let body = serde_json::to_vec(&problem).unwrap();
                let reply = Response::builder().status(problem.status);
                reply.body(Full::new(body.into())).unwrap()
            }
        };
        if self.dies(&path, Dies::After) {
            std::future::pending::<()>().await;
        }
        if !self.is_newer.load(Ordering::SeqCst) {
            return reply;
        }
        let (parts, body) = reply.into_parts();
        let body = body.collect().await.unwrap().to_bytes();
        let body = match serde_json::from_slice(&body) {
            Ok(value) => serde_json::to_vec(&say_more(value)).unwrap().into(),
            Err(_) => body,
        };
        Response::from_parts(parts, Full::new(body))
    }

    /// What roostd does with a request of another node.
    async fn answer(
        &self,
        mut request: Request<Incoming>,
    ) -> Result<Response<Full<Bytes>>, Problem> {
        fn read<T: DeserializeOwned>(body: &[u8]) -> Result<T, Problem> {
            serde_json::from_slice(body)
                .map_err(|error| Problem::new(ProblemCode::Invalid, error.to_string()))
        }
        fn json(value: impl Serialize) -> Result<Response<Full<Bytes>>, Problem> {
            let body = serde_json::to_vec(&value).unwrap();
            Ok(Response::new(Full::new(body.into())))
        }
        let peer = *request.extensions().get::<PeerIdentity>().unwrap();
        let wants_stream = request.headers().contains_key(UPGRADE);
        let stream = wants_stream.then(|| accept_upgrade(&mut request).unwrap());
        let (parts, body) = request.into_parts();
        let body = body.collect().await.unwrap().to_bytes();
        let path = parts.uri.path_and_query().unwrap().as_str();
        let fleet = &self.fleet.fleet;
        match (&parts.method, path) {
            (&Method::POST, "/v1/fleet/accept") => {
                return json(fleet.accept(read(&body)?).await?);
            }
            (&Method::POST, "/v1/fleet/roster") => {
                return json(fleet.append(read(&body)?, peer.node()).await?);
            }
            _ => {}
        }
        let proof = parts.headers.get(PROOF_HEADER);
        let proof = proof
            .ok_or_else(|| Problem::new(ProblemCode::Unauthenticated, "there is no signature"))?;
        let proof: Signed<RequestProof> = Signed::from_token(proof.to_str().unwrap())?;
        self.seen.lock().unwrap().push(proof.clone());
        let headers: Vec<_> = (parts.headers.iter())
            .map(|(name, value)| (name.as_str(), value.as_bytes()))
            .collect();
        let roster = self.roster();
        let view = RequestView {
            method: parts.method.as_str(),
            path_and_query: path,
            headers: &headers,
            body: ObservedBody::Complete(&body),
            delivered_by: peer.node(),
        };
        let context = VerifyContext {
            me: self.id(),
            keys: &*roster,
            now: SystemClock::default().now(),
            started: *self.started.lock().unwrap(),
        };
        let verified = {
            let mut replay = self.replay.lock().unwrap_or_else(PoisonError::into_inner);
            verify_request(&proof, &view, &context, &mut replay)?
        };
        let principal = verified.principal();
        // A stream that says who opened it, and then repeats what it hears.
        if let Some((reply, stream)) = stream {
            let mut hello = serde_json::to_vec(principal).unwrap();
            hello.push(b'\n');
            tokio::spawn(async move {
                let (mut read, mut write) = split(stream.await.unwrap());
                write.write_all(&hello).await.unwrap();
                copy(&mut read, &mut write).await
            });
            return Ok(reply.map(|_| Full::default()));
        }
        let permit = |op: &'static str| self.permit(op, principal, &self.node_target(self.id()));
        let fake = &self.fake;
        match parts.uri.path() {
            "/v1/node/quote" => json(
                fleet
                    .answer_quote(&permit("noderpc.quote")?, read(&body)?)
                    .await?,
            ),
            "/v1/node/reserve" => json(
                fleet
                    .answer_reserve(&permit("noderpc.reserve")?, read(&body)?)
                    .await?,
            ),
            "/v1/node/created" => json(
                fleet
                    .answer_created(&permit("noderpc.created")?, read(&body)?)
                    .await?,
            ),
            "/v1/node/roster" => {
                let permit = permit("noderpc.roster")?;
                let mut page = fleet.answer_roster(&permit, read(&body)?).await?;
                if let Some(newer) = self.newer.lock().unwrap().clone() {
                    page.seq += 1;
                    page.head = newer.digest();
                    page.changes.push(newer);
                }
                json(page)
            }
            "/v1/node/commit" => {
                permit("noderpc.commit")?;
                let request: roost_api::CommitRequest = read(&body)?;
                json(roost_service::Admission::commit(&**fake, request.reservation).await?)
            }
            "/v1/node/release" => {
                permit("noderpc.release")?;
                let ask: roost_api::ReleaseRequest = read(&body)?;
                json(roost_service::Admission::release(&**fake, ask.reservation, ask.vm).await?)
            }
            "/v1/node/outcome" => {
                permit("noderpc.outcome")?;
                let ask: roost_api::OutcomeRequest = read(&body)?;
                json(roost_service::Admission::outcome(&**fake, ask.vm).await?)
            }
            "/v1/node/advert" => {
                permit("noderpc.advert")?;
                let advert = roost_service::Admission::advert(&**fake).await?;
                json(roost_api::AdvertReply { advert })
            }
            "/v1/node/locate" => {
                let permit = permit("noderpc.locate")?;
                json(roost_service::VmService::held(&**fake, &permit, read(&body)?).await?)
            }
            "/v1/node/project" => {
                let permit = permit("noderpc.project")?;
                let access: &dyn roost_service::AccessService = &**fake;
                json(access.answer_project(&permit, read(&body)?).await?)
            }
            path if path.starts_with("/v1/images/by-digest/") => {
                let permit = permit("image.content")?;
                let digest = path.split('/').nth(4).unwrap().parse().unwrap();
                let image = parts
                    .uri
                    .query()
                    .and_then(|query| query.strip_prefix("image="));
                let image = image.map(name);
                let storage: &dyn roost_service::StorageService = &**fake;
                let content = storage
                    .open_content(&permit, &digest, image.as_ref())
                    .await?;
                let mut bytes = Vec::new();
                let mut reader = content.bytes;
                reader.read_to_end(&mut bytes).await.unwrap();
                let facts = serde_json::to_string(&content.facts).unwrap();
                let mut reply = Response::new(Full::new(bytes.into()));
                (reply.headers_mut())
                    .insert(IMAGE_FACTS_HEADER, HeaderValue::from_str(&facts).unwrap());
                Ok(reply)
            }
            // Everything else only says who asked.
            _ => json(json!({
                "node": self.id(),
                "principal": principal,
                "method": parts.method.as_str(),
                "localOnly": verified.local_only(),
            })),
        }
    }
}

/// Adds a field that this version does not know to every object with more than one. The others can
/// be a variant with its content or a map, where it would be something else.
fn say_more(value: Value) -> Value {
    match value {
        Value::Object(fields) => {
            let fields = fields.into_iter();
            let mut fields: serde_json::Map<_, _> = fields
                .map(|(name, value)| (name, say_more(value)))
                .collect();
            if fields.len() > 1 {
                fields.insert("later".to_owned(), json!({ "only": "sundays" }));
            }
            fields.into()
        }
        Value::Array(values) => values.into_iter().map(say_more).collect(),
        value => value,
    }
}

pub struct World {
    pub transport: MemoryTransport,
    pub clock: Arc<TestClock>,
    pub nodes: Vec<Arc<TestNode>>,
    /// Of nodes that start from now on.
    pub quote_deadline: Millis,
    /// The same, for nodes that answer before they can call anybody.
    pub starts_slowly: bool,
    restarts: Restarts,
}

/// The one-time keys of invites count from here.
static ONCE: AtomicU64 = AtomicU64::new(1);

pub const AUTHORITY: u8 = 200;
pub const DEVICE: u8 = 201;

impl World {
    /// Every node is in a fleet of its own.
    pub async fn new(names: &[&str]) -> Self {
        let mut world = Self {
            transport: MemoryTransport::default(),
            clock: Arc::new(TestClock {
                real: SystemClock::default(),
                ahead: AtomicU64::new(0),
            }),
            nodes: Vec::new(),
            // On a busy machine, a late offer says nothing about the node.
            quote_deadline: Millis(10 * QUOTE_DEADLINE.0),
            starts_slowly: false,
            restarts: Restarts::default(),
        };
        for called in names {
            world.add(called, NodeConfig::default()).await;
        }
        world
    }

    pub async fn add(&mut self, called: &str, config: NodeConfig) -> Arc<TestNode> {
        self.try_add(called, config).await.unwrap()
    }

    pub async fn try_add(
        &mut self,
        called: &str,
        config: NodeConfig,
    ) -> Result<Arc<TestNode>, Problem> {
        let n = self.nodes.len() as u8 + 1;
        let dir = Arc::new(tempfile::tempdir().unwrap());
        let env = ["HOME", "XDG_RUNTIME_DIR"].map(|name| (name.to_owned(), "/".to_owned()));
        let paths = Paths::new(HostMode::User, None, &BTreeMap::from(env)).unwrap();
        let host = Arc::new(FakeEffects::new(paths.under(dir.path())).unwrap());
        let signer = key(n);
        let deps = Deps {
            store: Store::in_memory().unwrap(),
            host: host.clone(),
            clock: self.clock.clone(),
            node: NodeIdentity {
                id: NodeId::from_digest(&signer.public().digest()),
                name: name(called),
                signer: Arc::new(signer),
                transport_key: [n; 32],
            },
            config: Arc::new(config),
            backends: BackendSelection::new(HostMode::User, vec![Backend::Fake]).unwrap(),
            late: Late::default(),
        };
        let node = self.start(deps, host, dir).await?;
        self.nodes.push(node.clone());
        Ok(node)
    }

    async fn start(
        &self,
        deps: Deps,
        host: Arc<FakeEffects>,
        dir: Arc<TempDir>,
    ) -> Result<Arc<TestNode>, Problem> {
        let door = Arc::new(TestDoor(self.transport.clone()));
        let fleet = open(deps.clone(), door, self.quote_deadline).await?;
        let fake = Fake::new(deps.clone());
        let has_power = Arc::<AtomicBool>::default();
        let turned_away = Arc::<AtomicBool>::default();
        let me = PeerIdentity::Endpoint {
            key: deps.node.transport_key,
            admitted: Admitted::Node(deps.node.id),
        };
        let dialer = Arc::new(Powered {
            dialer: self.transport.dialer(me),
            has_power: has_power.clone(),
            turned_away: turned_away.clone(),
            restarts: self.restarts.clone(),
        });
        deps.late.fill_some(SomeServices {
            vms: Some(fake.clone()),
            admission: Some(fake.clone()),
            placement: Some(fleet.placement.clone()),
            storage: Some(fake.clone()),
            access: Some(fake.clone()),
            fleet: Some(fleet.fleet.clone()),
            workload: Some(fake.clone()),
            backups: None,
            dialer: None,
        });
        let node = Arc::new(TestNode {
            deps,
            fake,
            fleet,
            host,
            transport: self.transport.clone(),
            replay: Mutex::default(),
            started: Mutex::default(),
            fault: Mutex::default(),
            silent_at: Mutex::default(),
            newer: Mutex::default(),
            is_newer: AtomicBool::default(),
            server: Mutex::default(),
            stopped: OnceCell::default(),
            has_power,
            restarts: self.restarts.clone(),
            dialer,
            turned_away,
            seen: Mutex::default(),
            dir,
        });
        node.power_on();
        if !self.starts_slowly {
            node.can_dial();
        }
        Ok(node)
    }

    /// Starts the services of a node again, on what it has stored.
    pub async fn restart(&mut self, at: usize) -> Result<(), Problem> {
        let old = self.nodes[at].clone();
        old.power_off();
        // Its tasks go on, and would change what its successor has read already.
        let stop = || old.fleet.replica.stop();
        old.stopped.get_or_init(stop).await;
        let deps = Deps {
            late: Late::default(),
            ..old.deps.clone()
        };
        let (vms, deleted, failed) = {
            let state = old.fake.state();
            let (deleted, failed) = (state.deleted.clone(), state.failed.clone());
            (state.vms.clone(), deleted, failed)
        };
        let node = self.start(deps, old.host.clone(), old.dir.clone()).await?;
        {
            let mut state = node.fake.state();
            (state.vms, state.deleted, state.failed) = (vms, deleted, failed);
        }
        self.nodes[at] = node;
        Ok(())
    }

    /// A fleet of these nodes. The first is its home, and alice its administrator.
    pub async fn fleet(names: &[&str]) -> Self {
        let world = Self::new(names).await;
        world.claim(0).await.unwrap();
        for at in 1..names.len() {
            world.join(at).await.unwrap();
        }
        world.agree().await;
        world
    }

    pub fn owner() -> ClaimFleet {
        let new = |called: &str, n: u8| NewKey {
            name: name(called),
            public_key: key(n).public(),
            assurance: Assurance::Software,
        };
        ClaimFleet {
            user: name("alice"),
            authority: new("alice", AUTHORITY),
            device: new("laptop", DEVICE),
        }
    }

    pub async fn claim(&self, at: usize) -> Result<Fleet, Problem> {
        let node = &self.nodes[at];
        let permit = node.as_root("fleet.claim", &Target::fleet());
        node.fleet.fleet.claim(&permit, Self::owner()).await
    }

    /// An invite of the authority, and the token that goes to whoever is invited.
    pub fn invite(&self, kind: InviteKind, lifetime: Millis) -> (Signed<InviteGrant>, InviteToken) {
        let mut secret = [7; 32];
        let once = ONCE.fetch_add(1, Ordering::SeqCst);
        secret[..8].copy_from_slice(&once.to_be_bytes());
        let one_time = SoftwareKey::from_secret(&secret).unwrap();
        let home = &self.nodes[0];
        let roster = home.roster();
        let grant = InviteGrant {
            fleet: roster.fleet_id(),
            id: InviteGrant::id_of(&one_time.public()),
            kind,
            key: one_time.public(),
            not_after: self.clock.now().after(lifetime),
        };
        let grant = Signed::sign(&grant, &key(AUTHORITY)).unwrap();
        let token = InviteToken {
            grant: grant.clone(),
            secret: SecretBytes::new(secret.to_vec()),
            home: node_address(&roster, roster.node(&home.id()).unwrap()),
            relays: Vec::new(),
        };
        (grant, token)
    }

    /// What an invite for a device of the user says, who has the name now.
    pub fn a_device_of(&self, user: &str) -> InviteKind {
        let roster = self.nodes[0].roster();
        let user = roster.policy().unique(PolicyKind::User, &name(user));
        InviteKind::Device {
            user: user.unwrap(),
            roles_ceiling: None,
        }
    }

    pub fn node_invite(&self) -> (Signed<InviteGrant>, InviteToken) {
        let kind = InviteKind::Node {
            labels: Labels::default(),
            pools: Default::default(),
            explicit_only: false,
        };
        self.invite(kind, Millis(3_600_000))
    }

    pub async fn announce(&self, grant: Signed<InviteGrant>) -> Result<roost_api::Invite, Problem> {
        let home = &self.nodes[0];
        let permit = home.as_root("invite.create", &Target::fleet());
        let invite = CreateInvite { invite: grant };
        home.fleet.fleet.create_invite(&permit, invite).await
    }

    pub async fn join(&self, at: usize) -> Result<Fleet, Problem> {
        let (grant, token) = self.node_invite();
        self.announce(grant).await?;
        self.join_with(at, &token).await
    }

    pub async fn join_with(&self, at: usize, token: &InviteToken) -> Result<Fleet, Problem> {
        self.join_as(at, token, None).await
    }

    pub async fn join_as(
        &self,
        at: usize,
        token: &InviteToken,
        name: Option<Name>,
    ) -> Result<Fleet, Problem> {
        let node = &self.nodes[at];
        let me = NodeRef::Id(node.id());
        let permit = node.as_root("fleet.join", &node.fleet.fleet.node_target(&me).await?);
        let join = JoinFleet {
            invite: token.to_text().to_string(),
            name,
        };
        node.fleet.fleet.join(&permit, join).await
    }

    /// Waits until all nodes have the same chain and the same removals.
    pub async fn agree(&self) {
        let nodes: Vec<_> = self.nodes.iter().collect();
        let agreed = comes_true(async || {
            let first = nodes[0].roster();
            nodes.iter().all(|node| *node.roster() == *first)
        });
        let agreed = agreed.await;
        let heads: Vec<_> = nodes.iter().map(|node| node.roster().head()).collect();
        assert!(agreed, "the nodes do not agree: {heads:?}");
    }

    pub fn alice() -> Principal {
        Principal::User {
            user: name("alice"),
            via: UserVia::Device(DeviceId::from_digest(&key(DEVICE).public().digest())),
        }
    }

    pub fn laptop(&self, at: usize) -> RequestSigner {
        let fleet = self.nodes[at].roster().fleet_id();
        RequestSigner::device(fleet, Arc::new(key(DEVICE)))
    }

    /// Alice asks one node for a VM that may run on all of them.
    pub async fn create(&self, at: usize, create: &CreateVm) -> Result<VmCreated, Problem> {
        self.create_managed(at, create, None).await
    }

    /// The same for a VM that may run only on some of the nodes, as the plan of the client said.
    pub async fn create_on(
        &self,
        at: usize,
        create: &CreateVm,
        nodes: &[usize],
    ) -> Result<VmCreated, Problem> {
        let nodes = nodes.iter().map(|at| self.nodes[*at].id()).collect();
        let (body, evidence) = self.evidence(at, create, nodes, None);
        self.place(at, create, body, evidence, None).await
    }

    /// Where the VM of a request can go. The indexes are those of the nodes.
    pub async fn plan(&self, at: usize, create: &CreateVm) -> Result<Vec<usize>, Problem> {
        let plan = self.explain(at, create).await?;
        let place = |id| self.nodes.iter().position(|node| node.id() == id).unwrap();
        let chosen = plan.decision.chosen.into_iter();
        Ok(chosen.map(|scored| place(scored.node)).collect())
    }

    pub async fn explain(&self, at: usize, create: &CreateVm) -> Result<PlanReply, Problem> {
        let node = &self.nodes[at];
        let target = Target::new_vm(create.project.clone(), node.id());
        let permit = node.permit("placement.plan", &Self::alice(), &target)?;
        let request = PlanRequest {
            id: create.id,
            project: create.project.clone(),
            spec: create.spec.clone(),
        };
        node.fleet.placement.plan(&permit, request, None).await
    }

    pub async fn create_managed(
        &self,
        at: usize,
        create: &CreateVm,
        manager: Option<&str>,
    ) -> Result<VmCreated, Problem> {
        let nodes = self.nodes.iter().map(|node| node.id()).collect();
        let (body, evidence) = self.evidence(at, create, nodes, manager);
        self.place(at, create, body, evidence, manager).await
    }

    pub fn evidence(
        &self,
        at: usize,
        create: &CreateVm,
        nodes: Vec<NodeId>,
        manager: Option<&str>,
    ) -> (Vec<u8>, CallerEvidence) {
        let body = serde_json::to_vec(create).unwrap();
        let mut request = request(roost_api::Method::Post, "/v1/vms", body.clone().into()).unwrap();
        if let Some(manager) = manager {
            let value = HeaderValue::from_str(manager).unwrap();
            request.headers_mut().insert("roost-manager", value);
        }
        let target = RequestTarget::Place {
            via: self.nodes[at].id(),
            nodes,
        };
        let proof = self.sign(&self.laptop(at), &mut request, target, &body, None);
        let headers: Vec<_> = (request.headers().iter())
            .map(|(name, value)| (name.as_str(), value.as_bytes()))
            .collect();
        let evidence = CallerEvidence {
            proof,
            headers: covered_headers(&headers),
            lease: None,
        };
        (body, evidence)
    }

    pub fn sign(
        &self,
        signer: &RequestSigner,
        request: &mut Request<Full<Bytes>>,
        target: RequestTarget,
        body: &[u8],
        on_behalf: Option<ChannelPrincipal>,
    ) -> Signed<RequestProof> {
        let scope = ProofScope {
            on_behalf,
            ..ProofScope::new(target, BodyDigest::of(body))
        };
        signer.sign(request, scope).unwrap();
        let token = request.headers().get(PROOF_HEADER).unwrap();
        Signed::from_token(token.to_str().unwrap()).unwrap()
    }

    pub async fn place(
        &self,
        at: usize,
        create: &CreateVm,
        body: Vec<u8>,
        evidence: CallerEvidence,
        manager: Option<&str>,
    ) -> Result<VmCreated, Problem> {
        let node = &self.nodes[at];
        let target = Target::new_vm(create.project.clone(), node.id());
        let permit = node.permit("vm.create", &Self::alice(), &target)?;
        let manager = manager.map(|manager| manager.parse().unwrap());
        let placement = &node.fleet.placement;
        placement
            .create(&permit, create.clone(), body, evidence, manager)
            .await
    }

    /// Sends a request to a node as it is, for tests of what the node makes of it.
    pub async fn send<R: Payload + DeserializeOwned>(
        &self,
        from: PeerIdentity,
        to: usize,
        request: Request<Full<Bytes>>,
    ) -> Result<R, Problem> {
        let to = &self.nodes[to];
        let roster = to.roster();
        let address = node_address(&roster, roster.node(&to.id()).unwrap());
        let connection = self.transport.dialer(from).dial(&address).await.unwrap();
        let reply = send(connection.open().await.unwrap(), request)
            .await
            .unwrap();
        let status = reply.status().as_u16();
        let body = reply.into_body().collect().await.unwrap().to_bytes();
        parse(status, &body).map_err(|error| error.into_problem(ProblemCode::Internal))
    }
}

pub fn as_node(node: &TestNode) -> PeerIdentity {
    PeerIdentity::Endpoint {
        key: node.deps.node.transport_key,
        admitted: Admitted::Node(node.id()),
    }
}

/// Repeats a proof with any request.
pub fn with_proof(
    method: roost_api::Method,
    path: &str,
    body: Vec<u8>,
    proof: &Signed<RequestProof>,
) -> Request<Full<Bytes>> {
    let mut request = request(method, path, body.into()).unwrap();
    attach(&mut request, proof).unwrap();
    request
}

pub fn vm(called: &str, memory: u64) -> CreateVm {
    let mut create: CreateVm = serde_json::from_value(serde_json::json!({
        "name": called,
        "spec": { "memory": { "mib": memory } },
    }))
    .unwrap();
    create.id = Some(VmId::new(UnixMillis(1), rand::random()));
    assert_eq!(create.spec.memory.mib, Some(MiB(memory)));
    create
}

pub async fn eventually(what: &str, done: impl AsyncFnMut() -> bool) {
    assert!(comes_true(done).await, "waited too long until {what}");
}

async fn comes_true(mut done: impl AsyncFnMut() -> bool) -> bool {
    let until = Instant::now() + Duration::from_secs(30);
    while !done().await {
        if Instant::now() > until {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    true
}
