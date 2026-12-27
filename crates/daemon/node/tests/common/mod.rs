//! A node with a pretended host, and stand-ins for the services that other crates have.
// Every test file uses a part of this.
#![allow(dead_code)]

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{SocketAddr, TcpListener},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use roost_api::{
    Applied, AuditRecord, CloneVm, CreateVm, Image, ImageSpec, ImageState, ImageStatus, Kind,
    LeaseReply, LeaseRequest, Metadata, OpState, Operation, PatchVm, Problem, ProblemCode,
    PutRequest, Quota, SelfInfo, SelfMetadata, SettleRequest, StoragePool, StoragePoolSpec,
    StoragePoolStatus, UnleaseRequest, Vm, VmCreated, Volume, VolumeSpec, VolumeStatus, find,
};
use roost_archive::pretend::Pretend;
use roost_auth::{
    AccessRequest, AuthContext, BodyDigest, ChannelPrincipal, Demand, Lease, MAX_PROOF_LIFETIME,
    Permit, PolicyKind, Principal, Privilege, RequestProof, RequestTarget, Signed, Signer,
    SignerId, SoftwareKey, SystemAuthority, Target, Use, WorkloadId, authorize, headers_digest,
};
use roost_caps::{Cap, CapSet};
use roost_fleet_core::{
    CallerEvidence, CommitReply, ImageFacts, ReserveReply, ReserveRequest, VmRecord,
};
use roost_host::{
    FakeEffects, HostEffects,
    ctl::{FrameReader, FrameWriter, read_first, split},
};
use roost_hostfx::{Bundle, Paths, UnitKind, prepare_user, read_start};
use roost_privd_proto::{
    ActiveState, AdmitImage, CoreRequest, HostMode, HostReply, HostRequest, HostResult, PoolId,
    StorageRequest, UnitVerb, VolumeOp, VolumeReply,
};
use roost_service::{
    Admission, Backend, BoxRead, Clock, Deps, FleetService, GuestRefusals, ImageContent,
    ImageSource, ImportImage, KeptVolume, Late, NodeConfig, NodeIdentity, PlacementService,
    PowerOptions, PowerVerb, Services, StorageService, SystemClock, VmService, VolumeBase,
    WorkloadService, WriteOptions,
    projects::ProjectsAfterJoin,
    testing::{TestFleet, TestPlacement},
};
use roost_spec::{CloudInitSpec, GuestIdentity, ImageRef, VmPhase};
use roost_store::{Expect, Record, Store, StoreError, Tx};
use roost_transport::{BoxIo, MemoryTransport};
use roost_types::{
    AgentHello, Arch, Blake3, Bytes64, Epoch, Generation, GiB, GuestMetadata, GuestReport,
    ImageFormat, Incarnation, Labels, Mac, MiB, Millis, Name, NicReport, NodeId, OperationId,
    RuntimeId, Sha256, UniqueName, UnixMillis, VmId, VmRef, VolumeId, VolumeRef,
};
use roost_vmm_proto::{
    ClientRole, CloseReason, EndpointHello, FromBackend, Hosting, PROTO, ToBackend, VmmEvent,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{net::UnixStream, sync::Notify};

/// A time that a test can move on.
#[derive(Default)]
pub struct TestClock {
    real: SystemClock,
    ahead: AtomicU64,
}

impl TestClock {
    pub fn pass(&self, time: Millis) {
        self.ahead.fetch_add(time.0, Ordering::SeqCst);
    }

    pub fn go_back(&self, time: Millis) {
        self.ahead.fetch_sub(time.0, Ordering::SeqCst);
    }

    fn ahead(&self) -> Millis {
        Millis(self.ahead.load(Ordering::SeqCst))
    }
}

impl Clock for TestClock {
    fn now(&self) -> UnixMillis {
        self.real.now().after(self.ahead())
    }

    fn monotonic(&self) -> Millis {
        self.real.monotonic().saturating_add(self.ahead())
    }
}

/// A host on which roostd can be cut off in the middle of a call.
pub struct TestHost {
    pub fail_after_publish: AtomicBool,
    pub fake: FakeEffects,
    cut: Mutex<Option<Cut>>,
    /// Woken when a call hangs.
    pub hangs: Notify,
    holds: Mutex<Vec<(Matcher, Arc<Gate>)>>,
    /// How often somebody asked which units run.
    looks: AtomicU64,
    /// The runtime of another version of roost.
    update: Mutex<Option<RuntimeId>>,
    lacks: Mutex<CapSet>,
    pub free_per_pool: Mutex<Option<GiB>>,
    /// Whether a VM starts with the host, each time that somebody said so, for a host on which VMs
    /// can: the units of a user, which it has otherwise, do not survive a reboot.
    autostarts: Mutex<Option<Vec<(VmId, bool)>>>,
    guest_agent: Mutex<Option<String>>,
    /// By how much the ends of runs seem to be later.
    ends_later: AtomicU64,
    /// Guests do not shut down when they are asked.
    pub deaf: AtomicBool,
}

type Matcher = Box<dyn Fn(&HostRequest) -> bool + Send>;

/// A call that waits until the test lets it go on.
#[derive(Default)]
pub struct Gate {
    pub reached: Notify,
    pub open: Notify,
}

#[derive(Clone, Copy)]
pub struct Cut {
    pub calls_before: usize,
    /// Whether the call still has its effect.
    pub works: bool,
}

impl TestHost {
    /// The name of the VM that its guest finds when it boots. What was asked for last may have failed.
    pub fn name_in_seed(&self, of: VmId) -> Name {
        let requests = self.fake.requests().into_iter().rev();
        let mut seeds = requests.filter_map(|request| match request {
            HostRequest::Storage(StorageRequest::Volume(VolumeOp::WriteSeed {
                id,
                vm,
                pool,
                ..
            })) => (vm == of).then(|| self.fake.paths().volume(&pool, &id)),
            _ => None,
        });
        let seed = std::fs::read(seeds.next().unwrap()).unwrap();
        let seed: Value = serde_json::from_slice(&seed).unwrap();
        serde_json::from_value(seed["metadata"]["name"].clone()).unwrap()
    }

    /// Holds the next call that matches, before it has an effect.
    pub fn hold_next(&self, matches: impl Fn(&HostRequest) -> bool + Send + 'static) -> Arc<Gate> {
        let gate = Arc::new(Gate::default());
        let hold = (Box::new(matches) as _, gate.clone());
        self.holds.lock().unwrap().push(hold);
        gate
    }

    /// Holds the node while it looks at its VMs: it has read their records and not yet acted on
    /// them. The test must not ask the node anything until the gate is reached.
    pub async fn hold_a_look(&self) -> Arc<Gate> {
        let gate = self.hold_next(is_look);
        gate.reached.notified().await;
        gate
    }

    /// Waits until the node looked at all VMs again. The test must not ask it anything meanwhile.
    pub async fn looked(&self) {
        // The first look may have begun earlier, and the third says that the second is over.
        let enough = self.looks.load(Ordering::SeqCst) + 3;
        // Only a single-threaded runtime can advance its timers when idle. The node's
        // TestClock and the real deadline below must keep their own time.
        let virtual_time = tokio::runtime::Handle::current().runtime_flavor()
            == tokio::runtime::RuntimeFlavor::CurrentThread;
        if virtual_time {
            tokio::time::pause();
        }
        let since = Instant::now();
        while self.looks.load(Ordering::SeqCst) < enough {
            assert!(since.elapsed() < Duration::from_secs(30), "no look");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if virtual_time {
            tokio::time::resume();
        }
    }

    /// The next roostd finds a host that lacks these.
    pub fn lack(&self, caps: impl Into<CapSet>) {
        *self.lacks.lock().unwrap() = caps.into();
    }

    pub fn has_autostart(&self) {
        *self.autostarts.lock().unwrap() = Some(Vec::new());
    }

    pub fn starts_with_host(&self, vm: VmId) -> bool {
        self.autostarts_of(vm).last().is_some_and(|last| *last)
    }

    pub fn autostarts_of(&self, vm: VmId) -> Vec<bool> {
        let autostarts = self.autostarts.lock().unwrap();
        let said = autostarts.as_ref().unwrap().iter();
        let said = said.filter(|(of, _)| *of == vm);
        said.map(|(_, starts)| *starts).collect()
    }

    /// Takes what the pretended host would refuse out of a request.
    fn note_autostart(&self, request: &mut HostRequest) {
        let mut autostarts = self.autostarts.lock().unwrap();
        let (vm, autostart) = match request {
            HostRequest::Core(CoreRequest::Apply { launch, autostart }) => (launch.vm, autostart),
            HostRequest::Core(CoreRequest::SetAutostart { vm, autostart }) => (*vm, autostart),
            _ => return,
        };
        if let Some(autostarts) = &mut *autostarts {
            autostarts.push((vm, autostart.take().is_some()));
        }
    }

    /// The next roostd has the guest agent and can install it.
    pub fn has_guest_agent(&self) {
        *self.guest_agent.lock().unwrap() = Some("/agent".into());
    }

    /// From now on runs seem to last longer than they do.
    pub fn ends_later(&self, by: Millis) {
        self.ends_later.store(by.0, Ordering::SeqCst);
    }

    /// The next roostd belongs to another version of roost.
    pub fn update(&self) {
        let paths = self.fake.paths();
        let current = Bundle::load(&paths.daemon().join("bundle.toml")).unwrap();
        let text = format!("{}\n# another version\n", current.text());
        let id = RuntimeId(Blake3::of(text.as_bytes()));
        let file = paths.runtime_file(&id);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
        *self.update.lock().unwrap() = Some(id);
    }

    pub fn starts(&self) -> usize {
        let requests = self.fake.requests();
        let starts = requests.iter().filter(|request| {
            matches!(
                request,
                HostRequest::Core(CoreRequest::Unit {
                    verb: UnitVerb::Start,
                    ..
                })
            )
        });
        starts.count()
    }

    pub fn cut(&self, cut: Option<Cut>) {
        *self.cut.lock().unwrap() = cut;
    }

    /// Everything that was running is gone, and so is what was only in memory.
    pub fn reboot(&self, vms: &[VmId]) {
        let paths = self.fake.paths();
        for vm in vms {
            let unit = UnitKind::Vmm.name(paths, vm);
            let units = self.fake.executor().units();
            units.set(&unit, ActiveState::Inactive);
        }
        std::fs::remove_dir_all(paths.runtime()).unwrap();
        prepare_user(paths).unwrap();
    }

    fn is_cut(&self) -> Option<Cut> {
        let mut cut = self.cut.lock().unwrap();
        let next = cut.as_mut()?;
        if next.calls_before == 0 {
            return Some(*next);
        }
        next.calls_before -= 1;
        None
    }
}

pub fn is_look(request: &HostRequest) -> bool {
    matches!(request, HostRequest::Core(CoreRequest::UnitStates))
}

#[async_trait]
impl HostEffects for TestHost {
    async fn call(&self, mut request: HostRequest) -> HostResult {
        if is_look(&request) {
            self.looks.fetch_add(1, Ordering::SeqCst);
        }
        let gate = {
            let mut holds = self.holds.lock().unwrap();
            let next = holds.iter().position(|(matches, _)| matches(&request));
            next.map(|next| holds.remove(next).1)
        };
        if let Some(gate) = gate {
            gate.reached.notify_one();
            gate.open.notified().await;
        }
        let changes = !matches!(
            request,
            HostRequest::Core(
                CoreRequest::UnitStates
                    | CoreRequest::Facts
                    | CoreRequest::ExitRecord { .. }
                    | CoreRequest::Applied { .. }
                    | CoreRequest::SetShutdownLimit { .. }
                    | CoreRequest::SetMemoryLimit { .. }
            ) | HostRequest::Storage(StorageRequest::Volume(VolumeOp::Usage { .. }))
        );
        if let Some(cut) = changes.then(|| self.is_cut()).flatten() {
            if cut.works {
                self.fake.call(request).await?;
            }
            self.hangs.notify_one();
            std::future::pending::<()>().await;
            unreachable!();
        }
        self.note_autostart(&mut request);
        if let HostRequest::Core(CoreRequest::Unit { vm, verb }) = &request
            && let UnitVerb::Stop { graceful } = verb
            && *graceful > Millis(0)
            && self.deaf.load(Ordering::SeqCst)
        {
            let unit = UnitKind::Vmm.name(self.fake.paths(), vm);
            let units = self.fake.executor().units();
            units.set(&unit, ActiveState::Deactivating);
            return Ok(HostReply::Done);
        }
        let publishing = matches!(request, HostRequest::Core(CoreRequest::Apply { .. }));
        let mut reply = self.fake.call(request).await?;
        if publishing && self.fail_after_publish.swap(false, Ordering::Relaxed) {
            return Err(roost_privd_proto::HostRefusal::new(
                roost_privd_proto::RefusalKind::NoSpace,
                "failed after publishing launch",
            ));
        }
        if let HostReply::Facts(facts) = &mut reply {
            facts.runtime = self.update.lock().unwrap().unwrap_or(facts.runtime);
            facts.guest_agent = self.guest_agent.lock().unwrap().clone();
            for cap in self.lacks.lock().unwrap().iter() {
                facts.kernel.push_str(&format!(" without={cap}"));
            }
        }
        if let HostReply::Volume(VolumeReply::Usage { free, .. }) = &mut reply
            && let Some(size) = *self.free_per_pool.lock().unwrap()
        {
            *free = size.checked_bytes().unwrap();
        }
        if let HostReply::Exit(Some(exit)) = &mut reply {
            exit.at = exit
                .at
                .after(Millis(self.ends_later.load(Ordering::SeqCst)));
        }
        Ok(reply)
    }

    async fn connect_ctl(&self, vm: VmId) -> io::Result<UnixStream> {
        self.fake.connect_ctl(vm).await
    }

    async fn connect_archive(&self, vm: VmId) -> io::Result<UnixStream> {
        self.fake.connect_archive(vm).await
    }

    async fn encrypt(
        &self,
        args: &[&str],
        input: &[u8],
    ) -> io::Result<roost_host::Zeroizing<Vec<u8>>> {
        self.fake.encrypt(args, input).await
    }

    fn paths(&self) -> &Paths {
        self.fake.paths()
    }
}

/// What outlives roostd.
pub struct World {
    _root: TempDir,
    pub host: Arc<TestHost>,
    pub store: Store,
    pub clock: Arc<TestClock>,
    pub storage: Arc<Storage>,
    pub workload: Arc<Workload>,
    /// The file `node.toml`, for the next start of roostd.
    pub config: NodeConfig,
    pub image_isolation: bool,
    key: Arc<SoftwareKey>,
}

pub struct Node {
    _services: Services,
    pub deps: Deps,
    pub vms: Arc<dyn VmService>,
    pub admission: Arc<dyn Admission>,
    storage: Arc<Storage>,
}

pub fn name(text: &str) -> Name {
    text.parse().unwrap()
}

/// What the agent of a guest tells in which `login` is who logs in.
pub fn report(login: &str) -> GuestReport {
    GuestReport {
        agent: AgentHello {
            proto: 1,
            version: "1.0".into(),
            boot_id: "boot".into(),
        },
        arch: Arch::X86_64,
        kernel: String::new(),
        hostname: "web".into(),
        machine_id: String::new(),
        uptime_ms: 5,
        cpus: 1,
        memory: MiB(512),
        nics: vec![NicReport {
            name: "eth0".into(),
            mac: Mac::new([2; 6]),
            addresses: vec!["10.0.2.15".into()],
        }],
        disk_serials: Vec::new(),
        smbios_uuid: None,
        login: Some(login.parse().unwrap()),
    }
}

impl World {
    pub fn arm64() -> Self {
        Self::with_arch(Arch::Aarch64)
    }

    pub fn new() -> Self {
        Self::with_arch(Arch::X86_64)
    }

    fn with_arch(arch: Arch) -> Self {
        let root = tempfile::Builder::new()
            .prefix("roost-test-")
            .tempdir_in("/tmp")
            .unwrap();
        let home = root.path().to_str().unwrap().to_owned();
        let env = ["HOME", "XDG_RUNTIME_DIR"].map(|name| (name.to_owned(), home.clone()));
        let paths = Paths::new(HostMode::User, None, &BTreeMap::from(env)).unwrap();
        let clock = Arc::<TestClock>::default();
        let of_host = clock.clone();
        let host = Arc::new(TestHost {
            fail_after_publish: AtomicBool::new(false),
            fake: FakeEffects::new(paths)
                .unwrap()
                .with_arch(arch)
                .with_clock(move || of_host.now()),
            cut: Mutex::default(),
            hangs: Notify::new(),
            holds: Mutex::default(),
            looks: AtomicU64::new(0),
            update: Mutex::default(),
            lacks: Mutex::default(),
            free_per_pool: Mutex::default(),
            autostarts: Mutex::default(),
            guest_agent: Mutex::default(),
            ends_later: AtomicU64::default(),
            deaf: AtomicBool::new(false),
        });
        host.fake.play_archive(Pretend);
        let key = Arc::new(SoftwareKey::generate(&mut rand::rng()));
        Self {
            _root: root,
            storage: Arc::new(Storage {
                host: host.clone(),
                node: NodeId::from_digest(&key.public().digest()),
                images: Mutex::default(),
                volumes: Mutex::default(),
                bases: Mutex::default(),
                identities: Mutex::default(),
                unkeepable: Mutex::default(),
                pools: Mutex::default(),
                slow: Mutex::default(),
            }),
            host,
            store: Store::in_memory().unwrap(),
            clock,
            workload: Arc::default(),
            config: NodeConfig::default(),
            image_isolation: true,
            key,
        }
    }

    fn deps(&self) -> Deps {
        Deps {
            store: self.store.clone(),
            host: self.host.clone(),
            clock: self.clock.clone(),
            node: NodeIdentity {
                id: self.storage.node,
                name: name("attic"),
                signer: self.key.clone(),
                transport_key: roost_transport_iroh::endpoint_key(&[7; 32]),
            },
            config: Arc::new(self.config.clone()),
            backends: vec![Backend::Fake],
            late: Late::default(),
        }
    }

    /// Starts roostd. The one before ends with the runtime that it ran in.
    pub async fn boot(&self) -> Node {
        let deps = self.deps();
        let own = roost_fleet::new(deps.clone()).await.unwrap();
        self.start(deps, own.fleet, own.placement).await
    }

    /// Starts roostd in a fleet whose projects the test decides.
    pub async fn boot_in_fleet(&self) -> (Node, Arc<TestFleet>) {
        let deps = self.deps();
        let fleet = TestFleet::new(&deps);
        let placement = Arc::new(TestPlacement(deps.clone()));
        (self.start(deps, fleet.clone(), placement).await, fleet)
    }

    async fn start(
        &self,
        deps: Deps,
        fleet: Arc<dyn FleetService>,
        placement: Arc<dyn PlacementService>,
    ) -> Node {
        let authority = SystemAuthority::for_wiring();
        let node = roost_node::new(deps.clone(), authority, self.image_isolation)
            .await
            .unwrap();
        let services = Services {
            vms: node.vms.clone(),
            admission: node.admission.clone(),
            placement,
            storage: self.storage.clone(),
            access: roost_access::new(deps.clone()),
            backups: roost_backup::new(deps.clone()),
            fleet,
            workload: self.workload.clone(),
            dialer: Arc::new(MemoryTransport::default()),
        };
        deps.late.fill(&services);
        Node {
            _services: services,
            deps,
            vms: node.vms,
            admission: node.admission,
            storage: self.storage.clone(),
        }
    }

    /// Roostd lost its database.
    pub fn forget_records(&mut self) {
        self.store = Store::in_memory().unwrap();
    }

    /// The files and units of VMs that are still there.
    pub fn leftovers(&self) -> Vec<String> {
        let paths = self.host.paths();
        let default = PoolId(Name::default_storage());
        [
            paths.volumes(&default),
            paths.units().to_owned(),
            paths.daemon().join("../vm"),
        ]
        .into_iter()
        .filter_map(|directory| directory.read_dir().ok())
        .flatten()
        .map(|entry| entry.unwrap().path().display().to_string())
        .filter(|path| !path.ends_with(".slice") && !path.ends_with(".target"))
        .collect()
    }
}

/// One life of roostd. Everything that it does ends with it.
pub fn roostd<T>(life: impl Future<Output = T>) -> T {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(life)
}

/// Kills roostd before and after every call that `act` makes, and starts it again. Returns how
/// often.
pub fn killed_everywhere(
    world: impl Fn() -> World + Sync,
    prepare: impl AsyncFn(&World, &Node) -> VmId + Sync,
    act: impl AsyncFn(&Node, VmId) -> Operation + Sync,
    check: impl AsyncFn(&World, &Node, VmId) + Sync,
) -> usize {
    // Each fault has its own world, so the two sweeps need not wait for each other.
    let sweep = |works| {
        for calls_before in 0.. {
            let world = world();
            let vm = roostd(async {
                let node = world.boot().await;
                let vm = prepare(&world, &node).await;
                world.host.cut(Some(Cut {
                    calls_before,
                    works,
                }));
                let operation = act(&node, vm).await;
                tokio::select! {
                    () = world.host.hangs.notified() => Some(vm),
                    _ = node.finished(&operation) => None,
                }
            });
            world.host.cut(None);
            let Some(vm) = vm else {
                return calls_before;
            };
            roostd(async { check(&world, &world.boot().await, vm).await });
        }
        unreachable!()
    };
    std::thread::scope(|scope| {
        let before = scope.spawn(|| sweep(false));
        let after = sweep(true);
        before.join().unwrap().min(after)
    })
}

/// The body of a create, as a client would write it.
/// Without protection, unless the spec asks for it, because most tests delete what they made.
pub fn create(called: &str, mut spec: Value) -> Value {
    if let Some(spec) = spec.as_object_mut() {
        spec.entry("protected").or_insert(json!(false));
    }
    json!({ "name": called, "spec": spec })
}

impl Node {
    pub fn me(&self) -> NodeId {
        self.deps.node.id
    }

    /// Whatever has the name now, as far as this node knows.
    pub fn unique(&self, kind: PolicyKind, called: &str) -> UniqueName {
        let roster = self.deps.late.fleet().unwrap().roster();
        roster.policy().unique(kind, &name(called)).unwrap()
    }

    pub fn project(&self, called: &str) -> UniqueName {
        self.unique(PolicyKind::Project, called)
    }

    /// In the project `default`.
    pub async fn add_volume(&self, called: &str, size: u64) -> VolumeId {
        self.add_volume_in(self.project("default"), called, size)
            .await
    }

    pub async fn add_volume_in(&self, project: UniqueName, called: &str, size: u64) -> VolumeId {
        self.storage.add_volume(called, project, size).await
    }

    pub fn admin(&self) -> Principal {
        Principal::LocalAdmin {
            node: self.me(),
            uid: 0,
            manifest: None,
        }
    }

    pub fn new_id(&self) -> VmId {
        VmId::new(self.deps.clock.now(), rand::random())
    }

    pub fn permit(&self, op: &str, target: &Target) -> Permit {
        let roster = self.deps.late.fleet().unwrap().roster();
        let context = roster.auth(self.me(), self.deps.clock.now());
        self.permit_for(&context, &self.admin(), op, target, &[], None)
    }

    pub fn permit_for(
        &self,
        context: &AuthContext<'_>,
        principal: &Principal,
        op: &str,
        target: &Target,
        uses: &[(Privilege, Target)],
        demand: Option<&Demand>,
    ) -> Permit {
        let spec = find(op).unwrap();
        let uses: Vec<_> = (uses.iter())
            .map(|(privilege, target)| Use {
                privilege: *privilege,
                target,
            })
            .collect();
        let request = AccessRequest {
            op: spec.id,
            privilege: spec.privilege_for(target.kind).unwrap(),
            guest: spec.guest,
            principal,
            target,
            uses: &uses,
            demand,
            grant: None,
            manager: target.managed_by.as_ref(),
        };
        authorize(context, &request).unwrap()
    }

    pub async fn on(&self, op: &str, vm: VmId) -> Permit {
        let target = self.vms.target(&VmRef::Id(vm), &name("default")).await;
        self.permit(op, &target.unwrap())
    }

    /// Like the API asks for it when a request decides who gets into the guest.
    pub async fn on_credentials(&self, op: &str, vm: VmId) -> Permit {
        self.on_with(op, vm, &[Privilege::VmCredentials]).await
    }

    /// With more on the VM than the operation itself needs.
    pub async fn on_with(&self, op: &str, vm: VmId, also: &[Privilege]) -> Permit {
        let target = self.vms.target(&VmRef::Id(vm), &name("default")).await;
        let target = target.unwrap();
        let roster = self.deps.late.fleet().unwrap().roster();
        let context = roster.auth(self.me(), self.deps.clock.now());
        let uses: Vec<_> = (also.iter())
            .map(|privilege| (*privilege, target.clone()))
            .collect();
        self.permit_for(&context, &self.admin(), op, &target, &uses, None)
    }

    pub fn evidence(&self, who: ChannelPrincipal, body: &[u8], path: &str) -> CallerEvidence {
        let now = self.deps.clock.now();
        let proof = RequestProof {
            fleet: self.deps.late.fleet().unwrap().roster().fleet_id(),
            signer: SignerId::Node(self.me()),
            on_behalf: Some(who),
            target: RequestTarget::Place {
                via: self.me(),
                nodes: vec![self.me()],
            },
            method: "POST".into(),
            path_and_query: path.into(),
            headers: headers_digest(&[]),
            body: BodyDigest::Blake3(Blake3::of(body)),
            nonce: rand::random(),
            iat: now,
            exp: now.after(MAX_PROOF_LIFETIME),
        };
        CallerEvidence {
            proof: Signed::sign(&proof, &*self.deps.node.signer).unwrap(),
            headers: Vec::new(),
            lease: None,
        }
    }

    pub async fn reserve_as(
        &self,
        uid: u32,
        vm: VmId,
        body: &Value,
    ) -> Result<ReserveReply, Problem> {
        let body = body.to_string().into_bytes();
        // A test may write what this node cannot read.
        let create = serde_json::from_slice::<CreateVm>(&body);
        let project = create.map_or_else(|_| Name::default_project(), |create| create.project);
        let target = Target::new_vm(project, self.me());
        let roster = self.deps.late.fleet().unwrap().roster();
        let context = roster.auth(self.me(), self.deps.clock.now());
        let admin = Principal::LocalAdmin {
            node: self.me(),
            uid,
            manifest: None,
        };
        let permit = self.permit_for(&context, &admin, "vm.create", &target, &[], None);
        let who = ChannelPrincipal::LocalAdmin {
            uid,
            manifest: None,
        };
        let request = ReserveRequest {
            vm,
            evidence: self.evidence(who, &body, "/v1/vms"),
            create: Bytes64(body),
            manager: None,
        };
        self.admission.reserve(&permit, request).await
    }

    pub async fn reserve(&self, vm: VmId, body: &Value) -> Result<ReserveReply, Problem> {
        self.reserve_as(0, vm, body).await
    }

    /// Creates a VM and waits for the operation.
    pub async fn create(&self, called: &str, spec: Value) -> Vm {
        let created = self.begin(self.new_id(), create(called, spec)).await;
        let operation = self.finished(&created.operation).await;
        assert_eq!(operation.error, None);
        self.vm(created.vm.metadata.id.parse().unwrap()).await
    }

    pub async fn begin(&self, vm: VmId, body: Value) -> VmCreated {
        // Another test may hold a port for a moment, see `occupy`.
        let used = |problem: &Problem| problem.detail.starts_with("another program on this host");
        let reply = self
            .eventually("the ports are free", async || {
                match self.reserve(vm, &body).await {
                    Err(problem) if used(&problem) => None,
                    reply => Some(reply),
                }
            })
            .await;
        match reply.unwrap() {
            ReserveReply::Reserved(reservation) => {
                let reply = self.admission.commit(reservation).await.unwrap();
                assert!(matches!(reply, CommitReply::Committed(_)), "{reply:?}");
            }
            reply => panic!("{reply:?}"),
        }
        self.admission.created(vm).await.unwrap()
    }

    pub async fn vm(&self, vm: VmId) -> Vm {
        let permit = self.on("vm.get", vm).await;
        self.vms.get(&permit).await.unwrap()
    }

    /// The operation as it is now.
    pub async fn now(&self, operation: &Operation) -> Operation {
        let all = self.vms.operations(&self.admin()).await.unwrap();
        let mut all = all.into_iter();
        all.find(|now| now.id == operation.id).unwrap()
    }

    pub async fn finished(&self, operation: &Operation) -> Operation {
        self.eventually("the operation ends", async || {
            let now = self.now(operation).await;
            (now.state != OpState::Running).then_some(now)
        })
        .await
    }

    pub async fn eventually<T>(&self, what: &str, look: impl AsyncFn() -> Option<T>) -> T {
        let since = Instant::now();
        loop {
            if let Some(found) = look().await {
                return found;
            }
            assert!(since.elapsed() < Duration::from_secs(30), "never: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Plays another program that uses a port. The nodes of tests that run at the same time give out
    /// the same ports, and bind them for a moment to see whether they are free.
    pub async fn occupy(&self, address: impl Into<SocketAddr>) -> TcpListener {
        let address = address.into();
        self.eventually("the port is free", async || TcpListener::bind(address).ok())
            .await
    }

    /// What the node keeps to itself about the hardware of a VM.
    pub async fn definition(&self, vm: VmId) -> Value {
        let row = (self.deps.store).read(move |tx| tx.get::<RawVm>(&vm.to_string()));
        row.await.unwrap().unwrap().record.0["definition"].take()
    }

    /// The volumes that the disks of a VM are.
    pub async fn volumes(&self, vm: VmId) -> BTreeMap<Name, VolumeId> {
        let definition = self.definition(vm).await;
        let volume = |disk: &Value| serde_json::from_value(disk["volume"].clone()).unwrap();
        let disks = definition["disks"].as_object().unwrap().iter();
        let disks = disks.map(|(name, disk)| (name.parse().unwrap(), volume(disk)));
        disks.collect()
    }

    pub async fn power(&self, vm: VmId, verb: PowerVerb) -> Vm {
        let permit = self.on(verb.op(), vm).await;
        let options = PowerOptions::default();
        let operation = self.vms.power(&permit, verb, options).await.unwrap();
        let operation = self.finished(&operation).await;
        assert_eq!(operation.error, None);
        self.vm(vm).await
    }

    pub async fn patch(
        &self,
        vm: VmId,
        spec: Value,
        options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem> {
        let patch = PatchVm {
            switch_backend: None,
            labels: None,
            spec: Some(spec),
        };
        let also = [
            Privilege::VmCredentials,
            Privilege::VmDelete,
            Privilege::VmPower,
        ];
        let permit = self.on_with("vm.patch", vm, &also).await;
        self.vms.patch(&permit, patch, options).await
    }

    /// Copies the VM as it is now.
    pub async fn copy(
        &self,
        permit: &Permit,
        vm: VmId,
        clone: CloneVm,
    ) -> Result<VmCreated, Problem> {
        let seen = self.vm(vm).await.metadata.resource_version;
        self.vms.clone_vm(permit, clone, &seen).await
    }

    pub fn a_clone(&self, called: &str) -> CloneVm {
        CloneVm {
            id: Some(self.new_id()),
            name: name(called),
            project: None,
            labels: Labels::default(),
        }
    }

    /// Waits until the VM is in the phase, and nothing works on it.
    pub async fn settled(&self, vm: VmId, phase: VmPhase) -> Vm {
        self.eventually(&format!("the VM is {phase}"), async || {
            let now = self.vm(vm).await;
            (now.status.phase == phase && now.status.lock.is_none()).then_some(now)
        })
        .await
    }

    /// Changes what the node wrote down about a VM.
    pub async fn rewrite(&self, vm: VmId, change: impl FnOnce(&mut Value) + Send + 'static) {
        let write = self.deps.store.write(move |tx| {
            let mut row = tx.get::<RawVm>(&vm.to_string())?.unwrap().record;
            change(&mut row.0);
            tx.put(&row, Expect::Any)
        });
        write.await.unwrap();
    }

    /// Writes the record of `operation` down as that of `count` others.
    pub async fn repeat(
        &self,
        operation: OperationId,
        count: usize,
        change: impl Fn(&mut Value) + Send + 'static,
    ) -> Vec<OperationId> {
        let now = self.deps.clock.now();
        let write = self.deps.store.write(move |tx| {
            let row = tx.get::<RawOperation>(&operation.to_string())?.unwrap();
            let mut ids = Vec::new();
            for _ in 0..count {
                let id = OperationId::new(now, rand::random());
                let mut row = row.record.0.clone();
                row["operation"]["id"] = json!(id);
                change(&mut row);
                tx.put(&RawOperation(row), Expect::Absent)?;
                ids.push(id);
            }
            Ok(ids)
        });
        write.await.unwrap()
    }

    pub async fn audit(&self) -> Vec<AuditRecord> {
        let audit = (self.deps.store).read(|tx| tx.audit_since(UnixMillis(0), 1_000));
        audit.await.unwrap()
    }
}

pub fn id(vm: &Vm) -> VmId {
    vm.metadata.id.parse().unwrap()
}

/// The record of a VM as it is stored.
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct RawVm(Value);

impl Record for RawVm {
    const KIND: &'static str = "vm";
    const SCHEMA: u16 = 10;
    fn upgrade(from: u16, row: Value) -> Result<Value, roost_store::StoreError> {
        assert_eq!(from, 9);
        Ok(row)
    }

    fn key(&self) -> String {
        self.0["id"].as_str().unwrap().to_owned()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct RawOperation(Value);

impl Record for RawOperation {
    const KIND: &'static str = "operation";
    const SCHEMA: u16 = 9;
    fn upgrade(from: u16, row: Value) -> Result<Value, roost_store::StoreError> {
        assert_eq!(from, 8);
        Ok(row)
    }

    fn key(&self) -> String {
        self.0["operation"]["id"].as_str().unwrap().to_owned()
    }
}

/// Images and volumes that a test puts there.
pub struct Storage {
    host: Arc<TestHost>,
    node: NodeId,
    images: Mutex<BTreeMap<Name, ImageFacts>>,
    volumes: Mutex<Vec<Volume>>,
    bases: Mutex<BTreeMap<VolumeId, VolumeBase>>,
    identities: Mutex<BTreeMap<VolumeId, GuestIdentity>>,
    /// A volume that cannot be recorded.
    pub unkeepable: Mutex<Option<Name>>,
    pools: Mutex<Vec<StoragePool>>,
    /// Holds the next image that the node gets.
    pub slow: Mutex<Option<Arc<Gate>>>,
}

impl Storage {
    /// An image that this node can get, with a size in GiB.
    pub fn add_image(&self, called: &str, size: u64) -> Sha256 {
        let digest = Sha256::of(called.as_bytes());
        let facts = ImageFacts {
            digest,
            format: ImageFormat::Raw,
            arch: None,
            size: called.len() as u64,
            virtual_size: size << 30,
        };
        self.images.lock().unwrap().insert(name(called), facts);
        digest
    }

    pub fn add_raw_image(&self, called: &str) -> Sha256 {
        let mut bytes = called.as_bytes().to_vec();
        bytes.resize(512, 0);
        let digest = Sha256::of(&bytes);
        let facts = ImageFacts {
            digest,
            format: ImageFormat::Raw,
            arch: None,
            size: 512,
            virtual_size: 512,
        };
        self.images.lock().unwrap().insert(name(called), facts);
        digest
    }

    pub async fn add_pool(&self, called: &str) -> PoolId {
        let pool = PoolId(name(called));
        let make = StorageRequest::PutPool {
            pool: pool.clone(),
            path: None,
        };
        self.host.call(make.into()).await.unwrap();
        self.pools.lock().unwrap().push(StoragePool {
            kind: Kind::StoragePool,
            metadata: metadata(called.to_owned(), name(called), None),
            spec: StoragePoolSpec::default(),
            status: StoragePoolStatus {
                node: self.node,
                capabilities: [roost_types::StorageCapability::Snapshot].into(),
                lacking: Default::default(),
                total: 0,
                used: 0,
                free: 0,
                problem: None,
            },
        });
        pool
    }

    /// The VMs that have disks of them keep those.
    pub fn forget_images(&self) {
        self.images.lock().unwrap().clear();
    }

    async fn add_volume(&self, called: &str, project: UniqueName, size: u64) -> VolumeId {
        let id = VolumeId::new(UnixMillis(1), rand::random());
        let (storage, size) = (Name::default_storage(), GiB(size));
        let make = VolumeOp::CreateBlank {
            id,
            vm: None,
            pool: PoolId(storage.clone()),
            size,
        };
        self.host.call(make.into()).await.unwrap();
        self.record_volume(
            id,
            name(called),
            project,
            VolumeSpec { size, storage },
            None,
        );
        id
    }

    fn record_volume(
        &self,
        id: VolumeId,
        called: Name,
        project: UniqueName,
        spec: VolumeSpec,
        attached_to: Option<VmId>,
    ) {
        self.volumes.lock().unwrap().push(Volume {
            kind: Kind::Volume,
            metadata: metadata(id.to_string(), called, Some(project)),
            spec,
            status: VolumeStatus {
                id,
                node: self.node,
                attached_to,
                allocated: 0,
            },
        });
    }
}

fn metadata(id: String, name: Name, project: Option<UniqueName>) -> Metadata {
    Metadata {
        id,
        name,
        project: project.as_ref().map(|project| project.name.clone()),
        project_id: project.map(|project| project.id),
        labels: Labels::default(),
        generation: Generation(1),
        resource_version: "1".into(),
        managed_by: None,
        created_at: UnixMillis(1),
        owner: None,
        partial: false,
    }
}

fn unused<T>() -> Result<T, Problem> {
    Err(Problem::not_implemented("a service that the test needs"))
}

#[async_trait]
impl StorageService for Storage {
    fn join_fleet(&self, _: &mut Tx<'_>, _: &mut ProjectsAfterJoin<'_>) -> Result<(), StoreError> {
        Ok(())
    }

    async fn image_target(&self, _image: &ImageRef) -> Result<Target, Problem> {
        unused()
    }

    async fn images(&self, _principal: &Principal) -> Result<Vec<Image>, Problem> {
        let images = self.images.lock().unwrap();
        let images = images.iter().map(|(name, facts)| Image {
            kind: Kind::Image,
            metadata: metadata(facts.digest.to_string(), name.clone(), None),
            spec: ImageSpec {
                url: None,
                sha256: facts.digest,
                format: facts.format,
                arch: facts.arch,
                storage: Name::default_storage(),
            },
            status: ImageStatus {
                state: ImageState::Ready,
                node: self.node,
                size: facts.size,
                virtual_size: facts.virtual_size,
                imported_at: None,
                used_by: Vec::new(),
            },
        });
        Ok(images.collect())
    }

    async fn image(&self, _permit: &Permit) -> Result<Image, Problem> {
        unused()
    }

    async fn put_image(
        &self,
        _permit: &Permit,
        _image: PutRequest<ImageSpec>,
        _options: WriteOptions,
    ) -> Result<Applied<Image>, Problem> {
        unused()
    }

    async fn import_image(
        &self,
        _permit: &Permit,
        _import: ImportImage,
        _bytes: BoxRead,
        _options: WriteOptions,
    ) -> Result<Image, Problem> {
        unused()
    }

    async fn delete_image(&self, _permit: &Permit, _options: WriteOptions) -> Result<(), Problem> {
        unused()
    }

    async fn pin_images(&self, names: &BTreeSet<Name>) -> Result<BTreeMap<Name, Sha256>, Problem> {
        let images = self.images.lock().unwrap();
        let pins = names.iter().map(|name| (name.clone(), images[name].digest));
        Ok(pins.collect())
    }

    async fn ensure_image(
        &self,
        image: &ImageRef,
        pin: Sha256,
        storage: &Name,
        _sources: &[ImageSource],
    ) -> Result<ImageFacts, Problem> {
        let gate = self.slow.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.reached.notify_one();
            gate.open.notified().await;
        }
        let found = {
            let images = self.images.lock().unwrap();
            let mut images = images.iter();
            images
                .find(|(_, facts)| facts.digest == pin)
                .map(|(name, facts)| (name.clone(), facts.clone()))
        };
        let Some((called, facts)) = found else {
            let detail = format!("nobody has {image}");
            return Err(Problem::new(ProblemCode::NotFound, detail));
        };
        let pool = PoolId(storage.clone());
        let staged = self.host.paths().staging(&pool).join(called.as_str());
        let mut bytes = called.as_str().as_bytes().to_vec();
        bytes.resize(usize::try_from(facts.size).unwrap(), 0);
        std::fs::write(staged, bytes).unwrap();
        let admit = StorageRequest::AdmitImage(AdmitImage {
            pool,
            staged: called,
            sha256: facts.digest,
            format: facts.format,
            virtual_size: facts.virtual_size,
        });
        self.host.fake.call(admit.into()).await.unwrap();
        Ok(facts)
    }

    async fn raw_image(&self, digest: Sha256, _storage: &Name) -> Result<Sha256, Problem> {
        let images = self.images.lock().unwrap();
        assert!(
            images
                .values()
                .any(|image| image.digest == digest && image.format == ImageFormat::Raw)
        );
        Ok(digest)
    }

    async fn open_content(
        &self,
        _permit: &Permit,
        _digest: &Sha256,
        _name: Option<&Name>,
    ) -> Result<ImageContent, Problem> {
        unused()
    }

    async fn volume_target(&self, _volume: &VolumeRef, _project: &Name) -> Result<Target, Problem> {
        unused()
    }

    fn keep_volume(&self, _: &mut Tx<'_>, volume: KeptVolume) -> Result<(), StoreError> {
        let KeptVolume {
            id,
            vm,
            name,
            project,
            storage,
            size,
            base,
            identity,
            ..
        } = volume;
        if self.unkeepable.lock().unwrap().as_ref() == Some(&name) {
            let detail = format!("no record for {name}");
            return Err(Problem::new(ProblemCode::Unavailable, detail).into());
        }
        let mut volumes = self.volumes.lock().unwrap().clone().into_iter();
        if volumes.all(|volume| volume.status.id != id) {
            self.record_volume(id, name, project, VolumeSpec { size, storage }, Some(vm));
            self.bases
                .lock()
                .unwrap()
                .extend(base.map(|base| (id, base)));
            let mut identities = self.identities.lock().unwrap();
            identities.extend(identity.map(|identity| (id, identity)));
        }
        Ok(())
    }

    fn let_go(&self, _: &mut Tx<'_>, volume: VolumeId) -> Result<(), StoreError> {
        let mut volumes = self.volumes.lock().unwrap();
        for free in volumes.iter_mut().filter(|has| has.status.id == volume) {
            free.status.attached_to = None;
        }
        Ok(())
    }

    fn has_grown(&self, _: &mut Tx<'_>, volume: VolumeId, size: GiB) -> Result<(), StoreError> {
        let mut volumes = self.volumes.lock().unwrap();
        for grown in volumes.iter_mut().filter(|has| has.status.id == volume) {
            grown.spec.size = grown.spec.size.max(size);
        }
        Ok(())
    }

    async fn volume_base(&self, volume: VolumeId) -> Result<Option<VolumeBase>, Problem> {
        Ok(self.bases.lock().unwrap().get(&volume).copied())
    }

    fn remember(
        &self,
        _: &mut Tx<'_>,
        volume: VolumeId,
        identity: GuestIdentity,
    ) -> Result<(), StoreError> {
        self.identities.lock().unwrap().insert(volume, identity);
        Ok(())
    }

    async fn remembered(&self, volume: VolumeId) -> Result<Option<GuestIdentity>, Problem> {
        Ok(self.identities.lock().unwrap().get(&volume).cloned())
    }

    async fn volumes(&self, _principal: &Principal) -> Result<Vec<Volume>, Problem> {
        Ok(self.volumes.lock().unwrap().clone())
    }

    async fn volume(&self, _permit: &Permit) -> Result<Volume, Problem> {
        unused()
    }

    async fn put_volume(
        &self,
        _permit: &Permit,
        _volume: PutRequest<VolumeSpec>,
        _options: WriteOptions,
    ) -> Result<Applied<Volume>, Problem> {
        unused()
    }

    async fn delete_volume(&self, _permit: &Permit, _options: WriteOptions) -> Result<(), Problem> {
        unused()
    }

    async fn pool_target(&self, _pool: &Name) -> Result<Target, Problem> {
        unused()
    }

    async fn pools(&self, _principal: &Principal) -> Result<Vec<StoragePool>, Problem> {
        Ok(self.pools.lock().unwrap().clone())
    }

    async fn pool(&self, _permit: &Permit) -> Result<StoragePool, Problem> {
        unused()
    }

    async fn put_pool(
        &self,
        _permit: &Permit,
        _pool: PutRequest<StoragePoolSpec>,
        _options: WriteOptions,
    ) -> Result<Applied<StoragePool>, Problem> {
        unused()
    }

    async fn delete_pool(&self, _permit: &Permit, _options: WriteOptions) -> Result<(), Problem> {
        unused()
    }

    async fn build_seed(
        &self,
        metadata: &GuestMetadata,
        _cloud_init: &CloudInitSpec,
        agent: Option<&Path>,
    ) -> Result<Vec<u8>, Problem> {
        Ok(serde_json::to_vec(&json!({ "metadata": metadata, "agent": agent })).unwrap())
    }
}

/// Remembers what it was told.
#[derive(Default)]
pub struct Workload {
    /// The VMs whose grants cannot be told anything.
    pub unreachable: Mutex<BTreeSet<VmId>>,
    pub released: Mutex<Vec<VmId>>,
    pub refused: Mutex<Vec<GuestRefusals>>,
    pub attached: Mutex<Vec<(VmId, Incarnation, BoxIo)>>,
}

#[async_trait]
impl WorkloadService for Workload {
    async fn attach(&self, vm: VmId, incarnation: Incarnation, conn: BoxIo) {
        self.attached.lock().unwrap().push((vm, incarnation, conn));
    }

    async fn identity(&self, _vm: VmId, _incarnation: Incarnation) -> Result<WorkloadId, Problem> {
        unused()
    }

    async fn refused(&self, refusals: GuestRefusals) -> Result<(), Problem> {
        self.refused.lock().unwrap().push(refusals);
        Ok(())
    }

    async fn self_info(&self, _permit: &Permit) -> Result<SelfInfo, Problem> {
        unused()
    }

    async fn metadata(&self, _permit: &Permit) -> Result<SelfMetadata, Problem> {
        unused()
    }

    async fn quota(&self, _permit: &Permit) -> Result<Quota, Problem> {
        unused()
    }

    async fn ready(&self, _permit: &Permit) -> Result<(), Problem> {
        unused()
    }

    async fn delete_self(&self, _permit: &Permit) -> Result<Operation, Problem> {
        unused()
    }

    async fn lease(
        &self,
        _who: &WorkloadId,
        _grant: Option<&Name>,
        _demand: &Demand,
    ) -> Result<Signed<Lease>, Problem> {
        unused()
    }

    async fn settle(&self, _record: Signed<VmRecord>) -> Result<(), Problem> {
        unused()
    }

    async fn release(&self, vm: VmId) -> Result<(), Problem> {
        if self.unreachable.lock().unwrap().contains(&vm) {
            let detail = "the home node does not answer";
            return Err(Problem::new(ProblemCode::Unavailable, detail));
        }
        self.released.lock().unwrap().push(vm);
        Ok(())
    }

    async fn grant_lease(
        &self,
        _permit: &Permit,
        _request: LeaseRequest,
    ) -> Result<LeaseReply, Problem> {
        unused()
    }

    async fn settle_lease(&self, _permit: &Permit, _request: SettleRequest) -> Result<(), Problem> {
        unused()
    }

    async fn end_lease(&self, _permit: &Permit, _request: UnleaseRequest) -> Result<(), Problem> {
        unused()
    }
}

/// Plays the proxy of a VM.
pub struct Proxy {
    pub vm: VmId,
    reader: FrameReader,
    writer: FrameWriter,
    seq: u64,
}

impl Proxy {
    /// Answers the next connection for the VM, and drops those for others.
    pub async fn serve(world: &World, vm: VmId) -> Self {
        Self::with_caps(world, vm, Cap::ALL.iter().copied().collect()).await
    }

    pub async fn with_caps(world: &World, vm: VmId, caps: CapSet) -> Self {
        Self::with_version(world, vm, caps, PROTO).await
    }

    pub async fn with_version(
        world: &World,
        vm: VmId,
        caps: CapSet,
        proto: roost_vmm_proto::ProtoVersion,
    ) -> Self {
        loop {
            let (of, socket) = world.host.fake.accept_ctl().await.unwrap();
            if of != vm {
                continue;
            }
            let (mut reader, mut writer) = split(socket);
            let hello = reader.read().await.unwrap();
            let hello = hello.message::<ToBackend>().unwrap();
            let Some(ToBackend::Hello { client, .. }) = hello else {
                panic!("{hello:?}");
            };
            assert_eq!(client, ClientRole::Controller);
            let record = read_start(world.host.fake.paths(), &vm).unwrap().unwrap();
            let hello = EndpointHello {
                proto,
                endpoint: "test".into(),
                backend: "fake".parse().unwrap(),
                hosting: Hosting::PerVmProxy,
                vm,
                generation: record.generation,
                incarnation: record.incarnation,
                caps: caps.clone(),
            };
            let hello = FromBackend::Hello(hello);
            // Fails for a client that left while it waited here.
            if writer.write(&hello).await.is_ok() {
                return Self {
                    vm,
                    reader,
                    writer,
                    seq: 0,
                };
            }
        }
    }

    /// Hangs up on whoever connects to a VM.
    pub async fn refuse(world: &World, reason: CloseReason) {
        loop {
            let (_, socket) = world.host.fake.accept_ctl().await.unwrap();
            let closing = FromBackend::Closing {
                reason: reason.clone(),
            };
            // Fails for a client that left while it waited here.
            let _ = split(socket).1.write(&closing).await;
        }
    }

    pub async fn next(&mut self) -> ToBackend {
        let message = self.reader.read().await.unwrap();
        message.message().unwrap().unwrap()
    }

    pub async fn tell(&mut self, event: VmmEvent) {
        self.seq += 1;
        let event = FromBackend::Event {
            vm: self.vm,
            epoch: Epoch(1),
            seq: self.seq,
            event,
        };
        self.send(&event).await;
    }

    pub async fn send(&mut self, message: &FromBackend) {
        self.writer.write(message).await.unwrap();
    }

    /// Returns what the node fetches after this message.
    pub async fn offer(&mut self, world: &World, message: &FromBackend) -> UnixStream {
        self.send(message).await;
        loop {
            let (of, mut stream) = world.host.fake.accept_ctl().await.unwrap();
            if of != self.vm {
                continue;
            }
            let first = read_first(&mut stream).await.unwrap();
            let Some(ToBackend::Fetch { what, .. }) = first else {
                panic!("{first:?}");
            };
            assert_eq!(Some(what), message.offer());
            return stream;
        }
    }
}
