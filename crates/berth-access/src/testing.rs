use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use async_trait::async_trait;
use berth_api::{Applied, Problem, ProjectContents};
use berth_auth::{
    AccessRequest, AclSpec, GuestExposure, Permit, PolicyKind, PolicySpec, Principal, Privilege,
    Signer as _, Subject, Target, UserSpec, UserVia, authorize,
};
use berth_fleet_core::{Assurance, KeyGrant, KeyOwner, Roster};
use berth_host::FakeEffects;
use berth_hostfx::Paths;
use berth_privd_proto::HostMode;
use berth_service::{
    AccessService as _, Backend, Clock, Deps, FleetService as _, Late, NamedPolicy, NodeConfig,
    NodeIdentity, PolicyVerb, SomeServices, SystemClock, WriteOptions, policy_op,
    testing::{TestFleet, key},
};
use berth_store::Store;
use berth_types::{DeviceId, Labels, Millis, Name, NodeId, UnixMillis};
use tempfile::TempDir;

use crate::{Access, accounts::Accounts, projects::Holdings};

/// The clock of the system, which a test can put forward.
#[derive(Default)]
pub struct TestClock {
    system: SystemClock,
    ahead: AtomicU64,
}

impl TestClock {
    pub fn pass(&self, time: Millis) {
        self.ahead.fetch_add(time.0, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now(&self) -> UnixMillis {
        let ahead = Millis(self.ahead.load(Ordering::SeqCst));
        self.system.now().after(ahead)
    }

    fn monotonic(&self) -> Millis {
        self.system.monotonic()
    }
}

pub struct Setup {
    _root: TempDir,
    pub access: Access,
    pub fleet: Arc<TestFleet>,
    pub clock: Arc<TestClock>,
    /// What this node has in every project.
    pub holdings: Arc<Mutex<ProjectContents>>,
}

struct TestHoldings(Arc<Mutex<ProjectContents>>);

#[async_trait]
impl Holdings for TestHoldings {
    async fn vms(&self, _project: &Name) -> Result<u64, Problem> {
        Ok(self.0.lock().unwrap().vms)
    }

    async fn volumes(&self, _project: &Name) -> Result<u64, Problem> {
        Ok(self.0.lock().unwrap().volumes)
    }
}

pub fn name(name: &str) -> Name {
    name.parse().unwrap()
}

pub fn node(setup: &Setup) -> NodeId {
    setup.access.deps.node.id
}

pub fn user_with_account(on: &str, uid: u32) -> PolicySpec {
    PolicySpec::User(UserSpec {
        local_uids: [(name(on), uid)].into(),
        ..UserSpec::default()
    })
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

pub fn device(of: &str, called: &str, n: u8) -> KeyGrant {
    KeyGrant {
        name: name(called),
        key: key(n).public(),
        owner: KeyOwner::Device { user: name(of) },
        assurance: Assurance::Software,
        roles_ceiling: None,
        not_after: None,
    }
}

/// Whoever has the device with the key `n`.
pub fn on_device(of: &str, n: u8) -> Principal {
    Principal::User {
        user: name(of),
        via: UserVia::Device(DeviceId::from_digest(&key(n).public().digest())),
    }
}

pub async fn setup() -> Setup {
    let root = tempfile::Builder::new()
        .prefix("berth-test-")
        .tempdir_in("/tmp")
        .unwrap();
    let home = root.path().to_str().unwrap().to_owned();
    let env = ["HOME", "XDG_RUNTIME_DIR"].map(|name| (name.to_owned(), home.clone()));
    let paths = Paths::new(HostMode::User, None, &BTreeMap::from(env)).unwrap();
    let own = key(1);
    let clock = Arc::<TestClock>::default();
    let deps = Deps {
        store: Store::in_memory().unwrap(),
        host: Arc::new(FakeEffects::new(paths).unwrap()),
        clock: clock.clone(),
        node: NodeIdentity {
            id: NodeId::from_digest(&own.public().digest()),
            name: name("home"),
            signer: Arc::new(own),
            transport_key: [1; 32],
        },
        config: Arc::new(NodeConfig::default()),
        backend: Backend::Fake,
        late: Late::default(),
    };
    let fleet = TestFleet::new(&deps);
    deps.late.fill_some(SomeServices {
        fleet: Some(fleet.clone()),
        ..SomeServices::default()
    });
    let holdings = Arc::<Mutex<ProjectContents>>::default();
    let accounts = Accounts::new(0, &[].into(), None);
    let ours = Box::new(TestHoldings(holdings.clone()));
    Setup {
        _root: root,
        access: Access::new(deps, accounts, ours),
        fleet,
        clock,
        holdings,
    }
}

impl Setup {
    pub fn roster(&self) -> Arc<Roster> {
        self.fleet.roster()
    }

    /// Root on this node.
    pub fn root(&self) -> Principal {
        Principal::LocalAdmin {
            node: node(self),
            uid: 0,
            manifest: None,
        }
    }

    pub async fn permit(
        &self,
        by: &Principal,
        verb: PolicyVerb,
        kind: PolicyKind,
        called: &str,
    ) -> Result<Permit, Problem> {
        let target = self.access.target(kind, &name(called)).await?;
        self.permit_on(by, verb, kind, &target)
    }

    fn permit_on(
        &self,
        by: &Principal,
        verb: PolicyVerb,
        kind: PolicyKind,
        target: &Target,
    ) -> Result<Permit, Problem> {
        let op = policy_op(kind, verb).unwrap();
        self.permit_for(by, op.id, op.privilege_for(target.kind).unwrap(), target)
    }

    pub fn permit_for(
        &self,
        by: &Principal,
        op: &'static str,
        privilege: Privilege,
        target: &Target,
    ) -> Result<Permit, Problem> {
        let roster = self.roster();
        let request = AccessRequest {
            op,
            privilege,
            guest: GuestExposure::Never,
            principal: by,
            target,
            uses: &[],
            demand: None,
            grant: None,
            manager: None,
        };
        let context = roster.auth(node(self), self.access.deps.clock.now());
        Ok(authorize(&context, &request)?)
    }

    pub async fn put(
        &self,
        by: &Principal,
        called: &str,
        spec: PolicySpec,
        options: WriteOptions,
    ) -> Result<Applied<NamedPolicy>, Problem> {
        let kind = spec.kind();
        let target = match &spec {
            // Only the grant says which project it is in.
            PolicySpec::Grant { spec, .. } => Target::grant(name(called), spec.project.clone()),
            _ => self.access.target(kind, &name(called)).await?,
        };
        let permit = self.permit_on(by, PolicyVerb::Put, kind, &target)?;
        let labels = Labels::default();
        self.access.put(&permit, labels, spec, None, options).await
    }

    pub async fn delete(
        &self,
        by: &Principal,
        kind: PolicyKind,
        called: &str,
    ) -> Result<(), Problem> {
        let permit = self.permit(by, PolicyVerb::Delete, kind, called).await?;
        self.access.delete(&permit, WriteOptions::default()).await
    }

    /// A user with a device whose key is `n`, and a role on a path.
    pub fn add_user(&self, called: &str, n: u8, path: &str, role: &str) -> Principal {
        self.fleet
            .put(called, &PolicySpec::User(UserSpec::default()));
        self.fleet
            .add_key(device(called, &format!("{called}-laptop"), n));
        let entry = acl(path, user(called), role);
        self.fleet.put(&format!("{called}-{role}"), &entry);
        on_device(called, n)
    }
}
