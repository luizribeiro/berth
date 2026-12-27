//! The service on real files, with pretended VMs and a web server of its own.

use std::{
    collections::BTreeSet,
    io,
    path::Path,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use async_trait::async_trait;
use roost_api::{ImageSettings, Problem, ProblemCode, PutRequest, Vm};
use roost_auth::{
    AccessRequest, AuthContext, GuestExposure, NodeFacts, Nodes, Permit, Policy, PolicyKind,
    PolicyObject, PolicySpec, Principal, Privilege, PrivilegeSet, ProjectSpec, ScopePath,
    SoftwareKey, Target, authorize, effective_on,
};
use roost_host::FakeEffects;
use roost_hostfx::{Env, Paths};
use roost_privd_proto::{HostMode, HostRefusal, HostRequest, PoolId, RefusalKind, StorageRequest};
use roost_service::{
    Backend, Clock, Deps, Growth, ImageContent, Late, NodeConfig, NodeIdentity, StorageService,
    WriteOptions, projects::project_named,
};
use roost_spec::{Asker, GuestIdentity, VmSpec, mint, resolve};
use roost_store::Store;
use roost_types::{
    FleetId, Labels, Millis, Name, NodeId, ObjectId, Sha256, UniqueName, UnixMillis, VmId,
};
use serde_json::json;

use crate::{
    inspect::InProcess,
    service::{Handle, Storage, lock},
    world::World,
};

mod images;
mod server;
mod volumes;

use server::Server;

const NOW: u64 = 1_700_000_000_000;
const ME: NodeId = NodeId::new([1; 16]);

fn identity() -> GuestIdentity {
    let spec = resolve(&VmSpec::default(), Asker::Person, &[]);
    mint(None, &spec.unwrap().spec, &mut rand::rng())
}

#[test]
fn rows_of_every_version_can_be_read() {
    roost_forms::check_rows!(
        crate::volumes::VolumeRow,
        crate::pools::PoolRow,
        crate::images::ImageRow,
        crate::images::ContentRow,
    );
}

struct TestClock(AtomicU64);

impl Clock for TestClock {
    fn now(&self) -> UnixMillis {
        UnixMillis(self.0.load(Ordering::Relaxed))
    }

    fn monotonic(&self) -> Millis {
        Millis(self.0.load(Ordering::Relaxed))
    }
}

/// The user 0 may do everything, and others only what is in `rights`.
#[derive(Clone, Default)]
struct TestWorld {
    vms: Arc<Mutex<Vec<Vm>>>,
    rights: Arc<Mutex<Vec<(Privilege, ScopePath)>>>,
    policy: Arc<Mutex<Policy>>,
    settings: Arc<Mutex<ImageSettings>>,
    peer: Arc<Mutex<Option<Peer>>>,
    /// What the VMs heard of volumes that became larger. Those that are busy refuse it.
    growths: Arc<Mutex<Vec<Growth>>>,
    are_busy: Arc<Mutex<bool>>,
    records: Arc<Mutex<Option<Records>>>,
}

/// Where a VM that uses a volume writes down that it grew.
#[derive(Clone)]
struct Records {
    store: Store,
    storage: Arc<Storage>,
}

/// Another node that has images.
#[derive(Clone)]
struct Peer {
    storage: Arc<Storage>,
    sends: Sends,
}

#[derive(Clone, Copy, PartialEq)]
enum Sends {
    Image,
    SomethingElse,
    Nothing,
}

struct Silent;

impl tokio::io::AsyncRead for Silent {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Pending
    }
}

const PEER: NodeId = NodeId::new([2; 16]);

fn nodes() -> Nodes {
    let facts = NodeFacts {
        id: ME,
        name: name("attic"),
        labels: Labels::default(),
        pools: BTreeSet::new(),
        explicit_only: false,
    };
    Nodes::from([(ME, facts)])
}

#[async_trait]
impl World for TestWorld {
    async fn vms(&self) -> Result<Vec<Vm>, Problem> {
        Ok(self.vms.lock().unwrap().clone())
    }

    async fn all_vms(&self) -> Result<Vec<Vm>, Problem> {
        self.vms().await
    }

    async fn grow_volume(&self, growth: Growth, dry_run: bool) -> Result<(), Problem> {
        if *lock(&self.are_busy) {
            return Err(Problem::new(ProblemCode::Locked, "the VM is busy"));
        }
        if !dry_run {
            lock(&self.growths).push(growth);
        }
        let records = lock(&self.records).clone().filter(|_| !dry_run);
        if let Some(Records { store, storage }) = records {
            let Growth { volume, size, .. } = growth;
            store
                .write(move |tx| storage.has_grown(tx, volume, size))
                .await?;
        }
        Ok(())
    }

    fn privileges(&self, who: &Principal, target: &Target) -> Result<PrivilegeSet, Problem> {
        if *who == user(0) {
            return Ok(with_policy(|context| effective_on(context, who, target)));
        }
        let rights = lock(&self.rights);
        let rights = rights
            .iter()
            .filter(|(_, path)| target.paths.contains(path));
        Ok(rights.map(|(privilege, _)| *privilege).collect())
    }

    fn pool_target(&self, pool: Name) -> Result<Target, Problem> {
        Ok(Target::storage(pool, ME, &nodes()))
    }

    fn policy(&self) -> Result<Arc<Policy>, Problem> {
        Ok(Arc::new(lock(&self.policy).clone()))
    }

    fn settings(&self) -> Result<ImageSettings, Problem> {
        Ok(lock(&self.settings).clone())
    }

    async fn policy_about(&self, _project: &Name) -> Result<Arc<Policy>, Problem> {
        self.policy()
    }

    async fn peer_image(
        &self,
        node: NodeId,
        digest: &Sha256,
        name: Option<&Name>,
    ) -> Result<ImageContent, Problem> {
        let peer = lock(&self.peer).clone().filter(|_| node == PEER);
        let peer = peer.ok_or_else(|| Problem::new(ProblemCode::Unavailable, "no such node"))?;
        let mut content = peer.storage.open_content(digest, name).await?;
        match peer.sends {
            Sends::Image => {}
            Sends::SomethingElse => content.bytes = Box::pin(io::Cursor::new(b"lies")),
            Sends::Nothing => content.bytes = Box::pin(Silent),
        }
        Ok(content)
    }
}

fn with_policy<R>(f: impl FnOnce(&AuthContext<'_>) -> R) -> R {
    let (policy, nodes) = (Policy::default(), nodes());
    f(&AuthContext {
        fleet: FleetId::new([9; 16]),
        policy: &policy,
        nodes: &nodes,
        me: ME,
        home: ME,
        now: UnixMillis(NOW),
    })
}

fn name(text: &str) -> Name {
    text.parse().unwrap()
}

fn user(uid: u32) -> Principal {
    Principal::LocalAdmin {
        node: ME,
        uid,
        manifest: None,
    }
}

fn permit(uid: u32, op: &'static str, target: &Target) -> Permit {
    let spec = roost_api::OPS.iter().find(|spec| spec.id == op).unwrap();
    let request = AccessRequest {
        op,
        privilege: spec.privilege.unwrap(),
        guest: GuestExposure::Never,
        principal: &user(uid),
        target,
        uses: &[],
        demand: None,
        grant: None,
        manager: target.managed_by.as_ref(),
    };
    with_policy(|context| authorize(context, &request)).unwrap()
}

/// Waits for something that has to happen soon.
async fn until(what: &str, mut happened: impl AsyncFnMut() -> bool) {
    for _ in 0..1000 {
        if happened().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what}: this never happens");
}

struct Fixture {
    directory: tempfile::TempDir,
    service: Handle,
    host: Arc<FakeEffects>,
    clock: Arc<TestClock>,
    world: TestWorld,
    server: Server,
    store: Store,
    #[cfg(target_os = "macos")]
    _runtime_directory: tempfile::TempDir,
}

struct TestEnv<'a> {
    state: &'a Path,
    runtime: &'a Path,
}

impl Env for TestEnv<'_> {
    fn var(&self, name: &str) -> Option<std::ffi::OsString> {
        let path = match name {
            "HOME" | "XDG_STATE_HOME" => self.state,
            "XDG_RUNTIME_DIR" => self.runtime,
            _ => return None,
        };
        Some(path.as_os_str().to_owned())
    }
}

fn paths(state: &Path, runtime: &Path) -> Paths {
    let env = TestEnv { state, runtime };
    let instance = "test".parse().unwrap();
    Paths::new(HostMode::User, Some(&instance), &env).unwrap()
}

impl Fixture {
    async fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        // Darwin's usual temporary path leaves too little room for per-VM socket names.
        #[cfg(target_os = "macos")]
        let runtime_directory = tempfile::tempdir_in("/tmp").unwrap();
        #[cfg(target_os = "macos")]
        let runtime = runtime_directory.path();
        #[cfg(not(target_os = "macos"))]
        let runtime = directory.path();
        let host = Arc::new(FakeEffects::new(paths(directory.path(), runtime)).unwrap());
        let clock = Arc::new(TestClock(AtomicU64::new(NOW)));
        let world = TestWorld::default();
        put_lab(&mut lock(&world.policy), 1);
        let store = Store::in_memory().unwrap();
        let server = Server::start().await;
        let service = service(&host, &clock, &world, &store, &server);
        let pool = PoolId(Name::default_storage());
        let make = StorageRequest::PutPool { pool, path: None };
        service.0.ask(make).await.unwrap();
        Self {
            directory,
            service,
            host,
            clock,
            world,
            server,
            store,
            #[cfg(target_os = "macos")]
            _runtime_directory: runtime_directory,
        }
    }

    /// The project of the name that is there now.
    fn lab(&self) -> UniqueName {
        project_named(&lock(&self.world.policy), &name("lab")).unwrap()
    }

    fn next_lab(&self) {
        let mut policy = lock(&self.world.policy);
        policy.delete(PolicyKind::Project, &name("lab"));
        put_lab(&mut policy, 2);
    }

    fn files(&self, part: &str) -> usize {
        let state = self.directory.path();
        let pool = state.join("roost/test/pools/default");
        let entries = pool.join(part).read_dir().unwrap();
        entries.count()
    }

    /// Only the disks matter.
    fn add_vm(&self, created_at: u64, disks: serde_json::Value) -> VmId {
        let id = VmId::new(UnixMillis(created_at), rand::random());
        let vm = json!({
            "kind": "vm",
            "metadata": {
                "id": id, "name": "web", "project": "lab",
                "projectId": self.lab().id, "labels": {}, "generation": 1,
                "resourceVersion": "1", "managedBy": null, "createdAt": created_at, "owner": null,
            },
            "spec": { "disks": disks },
            "status": {
                "phase": "running", "desiredPower": "running",
                "node": { "id": ME, "name": "attic" }, "observedGeneration": 1,
                "incarnation": null, "lastStop": null, "agent": roost_api::AgentStatus::default(),
                "forwards": [], "pendingRestart": [], "expiresAt": null, "lock": null,
                "conditions": [], "missing": [], "userDataDigest": null, "abi": null,
            },
        });
        self.world
            .vms
            .lock()
            .unwrap()
            .push(serde_json::from_value(vm).unwrap());
        id
    }
}

fn put_lab(policy: &mut Policy, n: u8) {
    let lab = PolicySpec::Project(ProjectSpec::default());
    let object = PolicyObject::new(name("lab"), Labels::default(), None, &lab).unwrap();
    policy.put(&object, lab, ObjectId::new([n; 16]), UnixMillis(NOW));
}

fn service(
    host: &Arc<FakeEffects>,
    clock: &Arc<TestClock>,
    world: &TestWorld,
    store: &Store,
    server: &Server,
) -> Handle {
    let deps = Deps {
        store: store.clone(),
        host: host.clone(),
        clock: clock.clone(),
        node: NodeIdentity {
            id: ME,
            name: name("attic"),
            signer: Arc::new(SoftwareKey::from_secret(&[1; 32]).unwrap()),
            transport_key: [0; 32],
        },
        config: Arc::new(NodeConfig::default()),
        backends: vec![Backend::Fake],
        late: Late::default(),
    };
    let world = Box::new(world.clone());
    Handle(Storage::new(
        deps,
        world,
        Box::new(InProcess),
        &server.roots,
    ))
}
