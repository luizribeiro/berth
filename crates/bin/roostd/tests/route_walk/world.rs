//! One daemon in this process, in a fleet of two nodes with all kinds of callers.

use std::{
    collections::BTreeMap,
    convert::Infallible,
    env,
    fs::OpenOptions,
    io::Write as _,
    path::Path,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use bytes::Bytes;
use http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::service::service_fn;
use roost_api::{
    AuditRecord, List, OpScope, OpSpec, PROOF_HEADER, PayloadKind, Problem, ProblemCode, Vm,
    VmCreated, ops,
};
use roost_auth::{
    AclSpec, BodyDigest, BuiltinRole, ChannelPrincipal, Creator, GroupSpec, OwnerChain, PolicyKind,
    PolicySpec, Privilege, ProjectSpec, RequestProof, RequestTarget, RoleSpec, Signed, Signer,
    SignerId, SoftwareKey, Subject, TokenRole, TokenSpec, UserSpec, WorkloadId, headers_digest,
};
use roost_fleet_core::{
    Admitted, CallerEvidence, InviteGrant, InviteKind, KeyGrant, Reservation, VmRecord,
};
use roost_host::FakeEffects;
use roost_hostfx::Paths;
use roost_privd_proto::HostMode;
use roost_service::{
    Backend, Deps, FleetService as _, Late, NodeConfig, NodeIdentity, StorageService, SystemClock,
    testing::{AUTHORITY, TestFleet, TestPlacement, key, metadata},
};
use roost_store::Store;
use roost_transport::{Incoming, MemoryTransport, PeerIdentity, ServerLimits, send, serve_stream};
use roost_types::{
    BackupId, Blake3, DeviceId, Epoch, InviteId, Millis, Name, NodeId, ReservationId, Sha256,
    TokenId, UnixMillis, VmId, VmRef,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::watch;

use super::{
    Api,
    fakes::{BackedUp, Echo, Managers, Meanwhile, News, OneGuest, Rival, SomeBackups},
    new_api, services, worker_program,
};

pub const ATTIC: u8 = 2;
const ALICE: u8 = 20;
const VERA: u8 = 21;
const OSCAR: u8 = 22;
/// A device of alice that may only look.
const PHONE: u8 = 23;
/// A token of alice that may only look.
pub const CI: u8 = 24;
const LOST: u8 = 25;
const KAY: u8 = 26;
/// The key in every invite.
pub const ONCE: u8 = 52;
pub const NOBODY: u8 = 99;

/// Longer than anything in a test should take, also on a busy machine.
pub const PATIENCE: Duration = Duration::from_secs(60);

/// A backup of a VM in the project `lab`.
pub const BACKUP: &str = "01900000-0000-7000-8000-000000000001";

/// In the user data of every VM.
pub const SECRET: &str = "password: secret";

/// What a proof for an upload is about.
pub const SIGNED_CONTENT: Sha256 = Sha256::new([0; 32]);

/// The account of the converger. Nobody else in the tests has it.
pub const CONVERGER: u32 = 4_000_000;

pub struct World {
    _services: roost_service::Services,
    _root: TempDir,
    pub host: Arc<FakeEffects>,
    pub deps: Deps,
    pub fleet: Arc<TestFleet>,
    pub guest: Arc<OneGuest>,
    pub api: Mutex<Arc<Api>>,
    pub attic: NodeId,
    /// Streams that a guest has open.
    pub streams: watch::Sender<usize>,
    #[allow(dead_code, reason = "the manifest route suite sets VM managers")]
    pub managers: Managers,
    pub rival: Rival,
    pub meanwhile: Meanwhile,
    pub news: News,
    backed_up: BackedUp,
}

pub fn name(name: &str) -> Name {
    name.parse().unwrap()
}

/// Tells `scripts/trace-authorization` what an id stands for, because every run makes others.
fn is_called(id: impl ToString, name: &str) {
    let Some(directory) = env::var_os("ROOST_TRACE_AUTHORIZATION") else {
        return;
    };
    let test = env::var("NEXTEST_TEST_NAME").unwrap();
    let mut options = OpenOptions::new();
    let file = options.append(true).create(true);
    let mut file = file.open(Path::new(&directory).join(test)).unwrap();
    let line = format!("name\t{}\t{name}\n", id.to_string());
    file.write_all(line.as_bytes()).unwrap();
}

fn local(uid: u32) -> PeerIdentity {
    PeerIdentity::Unix {
        uid,
        gid: uid,
        pid: None,
    }
}

/// Root administers every node.
pub fn root() -> PeerIdentity {
    local(0)
}

pub fn stranger() -> PeerIdentity {
    local(CONVERGER + 1)
}

pub fn converger() -> PeerIdentity {
    local(CONVERGER)
}

/// Vera's account on this node.
pub fn local_vera() -> PeerIdentity {
    local(CONVERGER + 2)
}

/// Everybody whose key or channel is good.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caller {
    Root,
    Admin,
    Viewer,
    /// The device of an administrator, limited to looking.
    Ceiling,
    Token,
    LocalViewer,
    /// May do everything in the project `yard`. Everything in the walk is in `lab`.
    ForeignOperator,
    /// An operator without `vm.credentials`.
    Keyless,
    Service,
    Node,
    Guest,
}

impl Caller {
    pub const ALL: [Self; 11] = [
        Self::Root,
        Self::Admin,
        Self::Viewer,
        Self::Ceiling,
        Self::Token,
        Self::LocalViewer,
        Self::ForeignOperator,
        Self::Keyless,
        Self::Service,
        Self::Node,
        Self::Guest,
    ];

    pub fn signer(self) -> Option<SignerId> {
        let digest = |n: u8| key(n).public().digest();
        let device = |n| Some(SignerId::Device(DeviceId::from_digest(&digest(n))));
        match self {
            Self::Admin => device(ALICE),
            Self::Viewer => device(VERA),
            Self::Ceiling => device(PHONE),
            Self::ForeignOperator => device(OSCAR),
            Self::Keyless => device(KAY),
            Self::Token => Some(SignerId::Token(TokenId::from_digest(&digest(CI)))),
            Self::Node => Some(SignerId::Node(NodeId::from_digest(&digest(ATTIC)))),
            Self::Root | Self::LocalViewer | Self::Service | Self::Guest => None,
        }
    }

    pub fn key(self) -> Option<SoftwareKey> {
        Some(key(match self {
            Self::Admin => ALICE,
            Self::Viewer => VERA,
            Self::Ceiling => PHONE,
            Self::ForeignOperator => OSCAR,
            Self::Keyless => KAY,
            Self::Token => CI,
            Self::Node => ATTIC,
            Self::Root | Self::LocalViewer | Self::Service | Self::Guest => return None,
        }))
    }
}

pub fn acl(path: &str, subject: Subject, role: &str) -> PolicySpec {
    PolicySpec::Acl(AclSpec {
        path: path.parse().unwrap(),
        subject,
        role: name(role),
        propagate: true,
    })
}

pub fn user(user: &str) -> Subject {
    Subject::User(name(user))
}

fn host(root: &TempDir) -> Arc<FakeEffects> {
    let home = root.path().to_str().unwrap().to_owned();
    let env = ["HOME", "XDG_RUNTIME_DIR"].map(|name| (name.to_owned(), home.clone()));
    let paths = Paths::new(HostMode::User, None, &BTreeMap::from(env)).unwrap();
    Arc::new(FakeEffects::new(paths).unwrap())
}

fn deps(host: Arc<FakeEffects>, config: NodeConfig) -> Deps {
    let own = SoftwareKey::generate(&mut rand::rng());
    Deps {
        store: Store::in_memory().unwrap(),
        host,
        clock: Arc::new(SystemClock::default()),
        node: NodeIdentity {
            id: NodeId::from_digest(&own.public().digest()),
            name: name("home"),
            signer: Arc::new(own),
            transport_key: [1; 32],
        },
        config: Arc::new(config),
        backends: vec![Backend::Fake],
        late: Late::default(),
    }
}

pub fn directory() -> TempDir {
    tempfile::Builder::new()
        .prefix("roost-test-")
        .tempdir_in("/tmp")
        .unwrap()
}

pub fn request(method: &str, path: &str, body: &Value) -> Request<Bytes> {
    let body = if body.is_null() {
        Bytes::new()
    } else {
        body.to_string().into()
    };
    let mut request = Request::new(body);
    *request.method_mut() = Method::from_bytes(method.as_bytes()).unwrap();
    *request.uri_mut() = path.parse().unwrap();
    request
}

/// Whether another part of roost has to be written first. What does not exist does nothing for
/// anybody.
pub fn is_unwritten(answer: &Answer) -> bool {
    code(&answer.body) == Some(ProblemCode::NotImplemented)
}

pub fn code(body: &Value) -> Option<ProblemCode> {
    let problem = serde_json::from_value::<Problem>(body.clone()).ok()?;
    Some(problem.code)
}

pub struct Answer {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Value,
}

impl World {
    /// What the node of the key says about one of its VMs, which is in the project `lab`.
    pub fn record(&self, vm: VmId, called: Name, by: &dyn Signer) -> Signed<VmRecord> {
        let node = NodeId::from_digest(&by.public().digest());
        let creator = Creator::User(self.fleet.unique(PolicyKind::User, "alice"));
        let record = VmRecord {
            fleet: self.fleet.roster().fleet_id(),
            vm,
            node,
            epoch: Epoch(1),
            name: called,
            project: self.fleet.unique(PolicyKind::Project, "lab"),
            spec_hash: Blake3::of(b"spec"),
            chain: OwnerChain::new(creator, vm, node),
            reservation: ReservationId::new(self.deps.clock.now(), [0; 10]),
            at: self.deps.clock.now(),
            hand_overs: Vec::new(),
        };
        Signed::sign(&record, by).unwrap()
    }

    pub async fn new() -> Self {
        Self::with(NodeConfig::default()).await
    }

    pub async fn with(config: NodeConfig) -> Self {
        Self::build(config, None).await
    }

    pub async fn build(config: NodeConfig, storage: Option<Arc<dyn StorageService>>) -> Self {
        Self::assemble(config, storage, false).await
    }

    /// With the real service for guests, so that a grant is worth what it says.
    pub async fn with_ledger() -> Self {
        Self::assemble(NodeConfig::default(), None, true).await
    }

    async fn assemble(
        config: NodeConfig,
        storage: Option<Arc<dyn StorageService>>,
        with_ledger: bool,
    ) -> Self {
        let root = directory();
        let host = host(&root);
        let deps = deps(host.clone(), config);
        let fleet = TestFleet::new(&deps);
        let guest = Arc::new(OneGuest::default());
        let (mut services, _, recovery) = services(
            &deps,
            Arc::new(MemoryTransport::default()),
            worker_program(),
        )
        .await
        .unwrap();
        let streams = watch::Sender::new(0);
        let managers = Managers::default();
        let rival = Rival::default();
        let meanwhile = Meanwhile::default();
        let news = News::default();
        services.vms = Arc::new(Echo {
            vms: services.vms,
            open: streams.clone(),
            managers: managers.clone(),
            rival: rival.clone(),
            meanwhile: meanwhile.clone(),
            news: news.clone(),
        });
        services.fleet = fleet.clone();
        services.placement = Arc::new(TestPlacement(deps.clone()));
        services.access = roost_access::with_converger(deps.clone(), CONVERGER);
        if !with_ledger {
            services.workload = guest.clone();
        }
        services.storage = storage.unwrap_or(services.storage);
        let backups = SomeBackups::default();
        let backed_up = backups.0.clone();
        services.backups = Arc::new(backups);
        deps.late.fill(&services);
        recovery.start();
        let api = Arc::new(new_api(deps.clone()).await);
        let attic = fleet.add_node("attic", ATTIC);
        is_called(attic, "attic");
        is_called(deps.node.id, "home");
        let world = Self {
            _services: services,
            _root: root,
            host,
            deps,
            fleet,
            guest,
            api: Mutex::new(api),
            attic,
            streams,
            managers,
            rival,
            meanwhile,
            news,
            backed_up,
        };
        world.populate();
        world.back_up(BACKUP.parse().unwrap(), Some("lab"));
        world
    }

    fn populate(&self) {
        let fleet = &self.fleet;
        for project in ["default", "lab", "yard"] {
            fleet.put(project, &PolicySpec::Project(ProjectSpec::default()));
        }
        for (called, device_name, n) in [
            ("alice", "alice-laptop", ALICE),
            ("vera", "vera-laptop", VERA),
            ("oscar", "oscar-laptop", OSCAR),
            ("kay", "kay-laptop", KAY),
        ] {
            let mut spec = UserSpec::default();
            if let ("vera", PeerIdentity::Unix { uid, .. }) = (called, local_vera()) {
                spec.local_uids.insert(name("home"), uid);
            }
            fleet.put(called, &PolicySpec::User(spec));
            let device = fleet.device(called, device_name, n);
            is_called(device.id(), device_name);
            fleet.add_key(device);
        }
        fleet.put("alice", &acl("/", user("alice"), "admin"));
        fleet.put("vera", &acl("/", user("vera"), "viewer"));
        fleet.put("oscar", &acl("/projects/yard", user("oscar"), "operator"));
        let mut privileges = BuiltinRole::Operator.privileges();
        privileges.remove(&Privilege::VmCredentials);
        let role = RoleSpec {
            privileges,
            ..RoleSpec::default()
        };
        fleet.put("keyless", &PolicySpec::Role(role));
        fleet.put("kay", &acl("/", user("kay"), "keyless"));
        let phone = KeyGrant {
            roles_ceiling: Some(fleet.unique(PolicyKind::Role, "viewer")),
            ..fleet.device("alice", "alice-phone", PHONE)
        };
        is_called(phone.id(), "alice-phone");
        fleet.add_key(phone);
        let token = fleet.token("alice", "ci", CI);
        is_called(token.id(), "ci");
        fleet.add_key(token);
        fleet.put(
            "ci",
            &PolicySpec::Token(TokenSpec {
                owner: name("alice"),
                public_key: key(CI).public(),
                roles: vec![TokenRole {
                    path: "/".parse().unwrap(),
                    role: name("viewer"),
                    propagate: true,
                }],
                expires_at: None,
            }),
        );
        let lost = fleet.device("alice", "lost", LOST);
        let id = lost.id();
        fleet.add_key(lost);
        fleet.apply(roost_fleet_core::RosterOp::RevokeKey { id });
    }

    /// Now the node has this backup of a VM that nobody has any more.
    pub fn back_up(&self, id: BackupId, project: Option<&str>) {
        let project = project.map(|project| self.fleet.unique(PolicyKind::Project, project));
        let former = VmId::new(UnixMillis(5), [5; 10]);
        is_called(former, "former");
        is_called(id, "backup");
        let backup = json!({
            "id": id,
            "node": self.me(),
            "root": "usb",
            "vm": former,
            "project": project.as_ref().map(|project| &project.name),
            "madeBy": self.me(),
            "origin": "former",
            "fleet": self.fleet.roster().fleet_id(),
            "takenAt": 5,
            "how": "stopped",
            "disks": { "root": 1 << 30 },
            "leftOut": [],
            "number": 1,
            "bytes": 1,
            "staysUntil": 5,
        });
        let backup = serde_json::from_value(backup).unwrap();
        self.backed_up.lock().unwrap().push((backup, project));
    }

    pub fn me(&self) -> NodeId {
        self.deps.node.id
    }

    /// Like a new process with the same state.
    pub async fn restart(&self) {
        let api = Arc::new(new_api(self.deps.clone()).await);
        *self.api.lock().unwrap() = api;
    }

    pub async fn vm(&self, called: &str) -> Vm {
        self.vm_in("lab", called).await
    }

    pub async fn vm_in(&self, project: &str, called: &str) -> Vm {
        let body = json!({
            "name": called,
            "project": project,
            "spec": {
                "memory": { "mib": 128 },
                "cloudInit": { "userData": SECRET },
                "protected": false,
            },
        });
        let answer = self.send(root(), request("POST", "/v1/vms", &body)).await;
        assert_eq!(answer.status, StatusCode::ACCEPTED, "{}", answer.body);
        let created: VmCreated = serde_json::from_value(answer.body).unwrap();
        self.idle(&created.vm).await
    }

    pub async fn vm_named(&self, called: &str) -> Vm {
        let path = format!("/v1/vms/{called}?project=lab");
        let answer = self.send(root(), request("GET", &path, &Value::Null)).await;
        serde_json::from_value(answer.body).unwrap()
    }

    /// A small VM in the project `lab`, with this part of a spec.
    pub async fn create_as(&self, caller: Caller, called: &str, spec: &Value) -> Answer {
        let id = roost_types::VmId::new(self.deps.clock.now(), rand::random());
        let mut spec = spec.clone();
        spec["memory"] = json!({ "mib": 128 });
        let body = json!({ "id": id, "name": called, "project": "lab", "spec": spec });
        let create = request("POST", "/v1/vms", &body);
        self.ask(caller, ops::VM_CREATE.spec, create).await
    }

    pub async fn change_as(&self, caller: Caller, vm: &Vm, spec: &Value) -> Answer {
        self.idle(vm).await;
        let path = format!("/v1/vms/{}", vm.metadata.id);
        let patch = request("PATCH", &path, &json!({ "spec": spec }));
        self.ask(caller, ops::VM_PATCH.spec, patch).await
    }

    /// The VM once no operation runs on it.
    pub async fn idle(&self, vm: &Vm) -> Vm {
        let path = format!("/v1/vms/{}", vm.metadata.id);
        for _ in 0..1000 {
            let answer = self.send(root(), request("GET", &path, &Value::Null)).await;
            let vm: Vm = serde_json::from_value(answer.body).unwrap();
            if vm.status.lock.is_none() {
                return vm;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the VM stays locked");
    }

    pub async fn guest_is(&self, vm: &Vm) -> PeerIdentity {
        let id: VmId = vm.metadata.id.parse().unwrap();
        let incarnation = vm.status.incarnation.unwrap();
        let vms = self.deps.late.vms().unwrap();
        let target = vms.target(&VmRef::Id(id), &name("lab")).await.unwrap();
        *self.guest.0.lock().unwrap() = Some(WorkloadId {
            vm: id,
            incarnation,
            node: self.me(),
            project: self.fleet.unique(PolicyKind::Project, "lab"),
            chain: target.chain.unwrap(),
        });
        PeerIdentity::Guest {
            vm: id,
            incarnation,
        }
    }

    pub fn peer(&self, caller: Caller) -> PeerIdentity {
        match caller {
            Caller::Root => root(),
            Caller::LocalViewer => local_vera(),
            Caller::Service => converger(),
            Caller::Guest => {
                let guest = self.guest.0.lock().unwrap().clone().unwrap();
                PeerIdentity::Guest {
                    vm: guest.vm,
                    incarnation: guest.incarnation,
                }
            }
            Caller::Node => PeerIdentity::Endpoint {
                key: [ATTIC; 32],
                admitted: Admitted::Node(self.attic),
            },
            _ => PeerIdentity::Memory,
        }
    }

    /// What a client would sign for this request.
    pub fn proof(&self, signer: SignerId, spec: &OpSpec, request: &Request<Bytes>) -> RequestProof {
        let headers: Vec<_> = (request.headers().iter())
            .map(|(name, value)| (name.as_str(), value.as_bytes()))
            .collect();
        let now = self.deps.clock.now();
        let via = self.me();
        let body = request.body();
        RequestProof {
            fleet: self.fleet.roster().fleet_id(),
            signer,
            on_behalf: None,
            target: match spec.scope {
                OpScope::Place => RequestTarget::Place {
                    via,
                    nodes: vec![via],
                },
                OpScope::Fanout => RequestTarget::Fanout {
                    // A node only passes on what somebody asked it.
                    via: match signer {
                        SignerId::Node(node) => node,
                        _ => via,
                    },
                },
                _ => RequestTarget::Node(via),
            },
            method: request.method().to_string(),
            path_and_query: request.uri().path_and_query().unwrap().to_string(),
            headers: headers_digest(&headers),
            body: if spec.body == PayloadKind::Bytes {
                BodyDigest::Streamed(SIGNED_CONTENT)
            } else if body.is_empty() {
                BodyDigest::Empty
            } else {
                BodyDigest::Blake3(Blake3::of(body))
            },
            nonce: rand::random(),
            iat: now,
            exp: UnixMillis(now.0 + 10_000),
        }
    }

    pub async fn ask(&self, caller: Caller, spec: &OpSpec, mut request: Request<Bytes>) -> Answer {
        if let (Some(signer), Some(key)) = (caller.signer(), caller.key()) {
            let proof = self.proof(signer, spec, &request);
            present(&mut request, &proof, &key);
        }
        let since = Instant::now();
        loop {
            let answer = self.send(self.peer(caller), request.clone()).await;
            // The walk has more questions than a guest may ask at once.
            let may_pass =
                caller == Caller::Guest && answer.status == StatusCode::TOO_MANY_REQUESTS;
            if !may_pass || since.elapsed() > Duration::from_secs(10) {
                return answer;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub async fn send(&self, peer: PeerIdentity, request: Request<Bytes>) -> Answer {
        let reply = send(self.connect(peer), request.map(Full::new))
            .await
            .unwrap();
        let (parts, body) = reply.into_parts();
        // A stream of events has no end.
        let is_json = (parts.headers.get(http::header::CONTENT_TYPE))
            .is_some_and(|kind| kind.to_str().unwrap().ends_with("json"));
        let is_endless = (parts.headers.get(http::header::CONTENT_TYPE))
            .is_some_and(|kind| kind == "application/x-ndjson");
        let body = if is_json && !is_endless {
            body.collect().await.unwrap().to_bytes()
        } else {
            Bytes::new()
        };
        let body: Value = serde_json::from_slice(&body).unwrap_or_default();
        for metadata in [&body["metadata"], &body["vm"]["metadata"]] {
            if let (Some(id), Some(name)) = (metadata["id"].as_str(), metadata["name"].as_str()) {
                is_called(id, name);
            }
        }
        Answer {
            status: parts.status,
            headers: parts.headers,
            body,
        }
    }

    pub fn connect(&self, peer: PeerIdentity) -> roost_transport::BoxIo {
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        let api = self.api.lock().unwrap().clone();
        let service = service_fn(move |request| {
            let api = api.clone();
            async move { Ok::<_, Infallible>(api.respond(request).await) }
        });
        let incoming = Incoming {
            io: Box::new(theirs),
            peer,
        };
        tokio::spawn(async move {
            let forever = std::future::pending();
            serve_stream(incoming, service, ServerLimits::default(), forever).await;
        });
        Box::new(ours)
    }

    /// By time. Repeated reads are counted before they are written, so within one millisecond they can
    /// come after a refusal that followed them. Look for a record by what it says and not for the last.
    pub async fn audit(&self) -> Vec<AuditRecord> {
        let request = request("GET", "/v1/audit", &Value::Null);
        let answer = self.send(root(), request).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        let list: List<AuditRecord> = serde_json::from_value(answer.body).unwrap();
        list.items
    }

    /// Something in every list that is empty otherwise, because only then does anybody decide about it.
    pub fn fill_lists(&self) {
        let fleet = &self.fleet;
        fleet.put("crew", &PolicySpec::Group(GroupSpec::default()));
        let facts = json!({ "vcpus": 1, "memory": 1, "disk": 1 });
        for (id, called) in [(self.me(), "home"), (self.attic, "attic")] {
            let node = json!({
                "kind": "Node",
                "metadata": metadata(id.to_string(), name(called), UnixMillis(0)),
                "spec": {},
                "status": {
                    "id": id,
                    "home": id == self.me(),
                    "online": true,
                    "arch": "x86_64",
                    "kernel": "",
                    "version": "",
                    "capacity": facts,
                    "free": facts,
                    "isolation": "user",
                    "guestReach": [],
                    "outdated": false,
                },
            });
            let node = serde_json::from_value(node).unwrap();
            fleet.nodes.lock().unwrap().push(node);
        }
        let relay = json!({
            "kind": "Relay",
            "metadata": metadata("some".to_owned(), name("some"), UnixMillis(0)),
            "spec": { "url": "https://relay.example.net" },
            "status": {},
        });
        let relay = serde_json::from_value(relay).unwrap();
        fleet.relays.lock().unwrap().push(relay);
        let invite = json!({
            "id": InviteId::from_digest(&Blake3::of(b"some")),
            "kind": { "device": { "user": "alice" } },
            "notAfter": u64::MAX,
            "state": "open",
        });
        let invite = serde_json::from_value(invite).unwrap();
        fleet.invites.lock().unwrap().push(invite);
    }

    /// What a node on whose channel somebody asks for a VM shows the others.
    fn evidence(&self) -> CallerEvidence {
        let create = request("POST", "/v1/vms", &Value::Null);
        let signer = Caller::Node.signer().unwrap();
        let proof = self.proof(signer, ops::VM_CREATE.spec, &create);
        CallerEvidence {
            proof: Signed::sign(&proof, &key(ATTIC)).unwrap(),
            headers: Vec::new(),
            lease: None,
        }
    }

    /// Nobody used it yet. Whoever has the key [`ONCE`] may.
    pub fn invite(&self, kind: InviteKind) -> Signed<InviteGrant> {
        let once = key(ONCE).public();
        let invite = InviteGrant {
            fleet: self.fleet.roster().fleet_id(),
            id: InviteGrant::id_of(&once),
            kind,
            key: once,
            not_after: UnixMillis(u64::MAX),
        };
        Signed::sign(&invite, &key(AUTHORITY)).unwrap()
    }

    /// A request that is well formed for the operation, about the VM and the project `lab`.
    pub fn call(&self, spec: &OpSpec, vm: &Vm) -> Request<Bytes> {
        let digest = "0".repeat(64);
        let operation = "01900000-0000-7000-8000-000000000000";
        let revoked = SignerId::Device(DeviceId::from_digest(&key(NOBODY).public().digest()));
        let revoked = revoked.to_string();
        let invite = InviteId::from_digest(&Blake3::of(b"some")).to_string();
        let mut path = (spec.path_params.iter()).fold(spec.path.to_owned(), |path, name| {
            let value = match *name {
                "sha256" => &digest,
                "operation" => operation,
                "backup" => BACKUP,
                "invite" => &invite,
                "node" => "home",
                "key" => &revoked,
                "vm" => &vm.metadata.id,
                _ => "some",
            };
            path.replace(&format!("{{{name}}}"), value)
        });
        path.push_str(match spec.id {
            "volume.get" | "volume.put" | "volume.delete" => "?project=lab",
            "vm.exec" => "?request=%7B%22argv%22%3A%5B%22true%22%5D%7D",
            "vm.connect" => "?port=22",
            "access.effective" => "?path=/projects/lab",
            "image.import" => {
                "?format=raw&sha256=0000000000000000000000000000000000000000000000000000000000000000"
            }
            "image.export" => {
                "?sha256=0000000000000000000000000000000000000000000000000000000000000000"
            }
            _ => "",
        });
        let body = self.body(spec);
        let mut request = request(spec.method.key(), &path, &body);
        if spec.reply == PayloadKind::Upgrade {
            let headers = request.headers_mut();
            for (name, value) in [
                ("connection", "Upgrade"),
                ("upgrade", "websocket"),
                ("sec-websocket-version", "13"),
                ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
            ] {
                headers.insert(name, value.parse().unwrap());
            }
        }
        request
    }

    fn body(&self, spec: &OpSpec) -> Value {
        let digest = "0".repeat(64);
        let spec_of = |spec: Value| json!({ "spec": spec });
        let access = json!({ "door": "age1pq1", "key": "" });
        let nobody = VmId::new(UnixMillis(5), [6; 10]);
        match spec.id {
            "vm.create" => json!({ "name": "new", "project": "lab", "spec": {} }),
            "vm.put" => spec_of(json!({})),
            "vm.patch" => spec_of(json!({ "cloudInit": { "userData": "password: other" } })),
            "vm.move" => json!({
                "to": self.attic, "dryRun": true, "switchBackend": {"to": "vz"}
            }),
            "vm.clone" | "vm.snapshot.create" | "vm.snapshot.restore" | "vm.snapshot.delete" => {
                json!({ "name": "copy" })
            }
            "vm.rename" => json!({ "name": "renamed" }),
            "vm.backup" => json!({ "stop": true }),
            "vm.restore" => json!({ "backup": BACKUP, "access": access }),
            "backup.restore" => json!({
                "name": "back",
                "project": "lab",
                "spec": { "disks": { "root": { "source": "blank", "size": 1 } } },
                "identity": {
                    "smbiosUuid": BACKUP,
                    "vmgenid": BACKUP,
                    "macs": {},
                    "diskSerials": {},
                    "ports": {},
                },
                "access": access,
            }),
            "backup.key.put" => spec_of(json!({ "recipient": recipient() })),
            "placement.plan" => json!({ "project": "lab", "spec": {} }),
            "image.convert" => json!({"source":"original", "sha256":digest, "format":"qcow2"}),
            "image.put" => spec_of(json!({
                "url": "https://example.net/x.img", "sha256": digest, "format": "raw",
            })),
            "volume.put" => spec_of(json!({ "size": 1 })),
            "storage.put" => spec_of(json!({ "path": "/srv/roost" })),
            "node.put" | "node.settings.put" | "fleet.settings.put" => spec_of(json!({})),
            "node.system" => json!({ "rollback": {} }),
            "project.put" | "user.put" | "group.put" => spec_of(json!({})),
            "role.put" => spec_of(json!({ "privileges": ["vm.read"] })),
            "acl.put" => spec_of(json!({
                "path": "/projects/lab", "subject": { "user": "vera" }, "role": "viewer",
            })),
            "token.put" => spec_of(json!({
                "owner": "alice", "publicKey": key(50).public(), "roles": [],
            })),
            "device.put" => spec_of(json!({
                "user": "alice", "publicKey": key(51).public(),
            })),
            "grant.put" => spec_of(json!({ "project": "lab" })),
            "relay.put" => spec_of(json!({ "url": "https://relay.example.net" })),
            "invite.create" => {
                let device = InviteKind::Device {
                    user: self.fleet.unique(PolicyKind::User, "alice"),
                    roles_ceiling: None,
                };
                json!({ "invite": self.invite(device) })
            }
            "fleet.claim" => json!({
                "user": "alice",
                "authority": {
                    "name": "chip", "publicKey": key(53).public(), "assurance": "hardware",
                },
                "device": {
                    "name": "laptop", "publicKey": key(54).public(), "assurance": "software",
                },
            }),
            "fleet.join" => json!({ "invite": "some" }),
            "noderpc.quote" => json!({
                "vm": nobody, "create": Blake3::of(b"create"), "evidence": self.evidence(),
            }),
            "noderpc.reserve" | "noderpc.created" => json!({
                "vm": nobody, "create": "", "evidence": self.evidence(),
            }),
            "noderpc.commit" => {
                let reservation = Reservation {
                    fleet: self.fleet.roster().fleet_id(),
                    id: ReservationId::new(UnixMillis(5), [6; 10]),
                    vm: nobody,
                    node: self.me(),
                    epoch: Epoch(1),
                    body: Blake3::of(b"create"),
                    ttl: Millis(1),
                };
                // Nobody commits what another node set aside.
                let by = &*self.deps.node.signer;
                json!({ "reservation": Signed::sign(&reservation, by).unwrap() })
            }
            "noderpc.release" => json!({
                "reservation": ReservationId::new(UnixMillis(5), [6; 10]), "vm": nobody,
            }),
            "noderpc.outcome" => json!({ "vm": nobody }),
            "noderpc.roster" => {
                let (epoch, seq, head) = self.fleet.roster().head();
                json!({ "head": { "epoch": epoch, "seq": seq, "head": head } })
            }
            "noderpc.locate" => json!({ "vm": nobody, "project": "lab" }),
            "noderpc.settle" => json!({
                "record": self.record(nobody, name("child"), &key(ATTIC)),
            }),
            "noderpc.unlease" => json!({ "child": nobody }),
            "noderpc.lease" => json!({ "request": "", "demand": {
                "vcpus": 1, "memory": 128, "disk": 0, "ttlSeconds": 60, "images": {},
                "networks": [], "storage": [], "hostForwards": 0, "exposes": false,
                "nodes": [self.attic], "delegate": null,
            } }),
            "noderpc.project" => json!({
                "project": self.fleet.unique(PolicyKind::Project, "lab"),
                "createdAt": 0, "askedAt": 0, "step": "close",
            }),
            _ => Value::Null,
        }
    }
}

/// Of a key that nobody has.
pub fn recipient() -> String {
    static KEY: LazyLock<String> = LazyLock::new(|| roost_age::Key::generate().recipient());
    KEY.clone()
}

pub fn present(request: &mut Request<Bytes>, proof: &RequestProof, key: &SoftwareKey) {
    let token = Signed::sign(proof, key).unwrap().to_token();
    let headers = request.headers_mut();
    headers.insert(PROOF_HEADER, token.parse().unwrap());
}

/// What a node says about somebody on one of its channels.
pub fn for_root() -> ChannelPrincipal {
    ChannelPrincipal::LocalAdmin {
        uid: 0,
        manifest: None,
    }
}

/// Lost devices, whose key everybody remembers.
pub fn lost() -> (SignerId, SoftwareKey) {
    let key = key(LOST);
    let id = DeviceId::from_digest(&key.public().digest());
    (SignerId::Device(id), key)
}
