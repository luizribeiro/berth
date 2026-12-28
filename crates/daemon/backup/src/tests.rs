//! The service on real files with real encryption. The VMs are pretended.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::{FileExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use roost_age::{Key, Recipients};
use roost_api::{Backup, BackupAccess, BackupOrigin, OPS, OpenedBackup, Problem, ProblemCode};
use roost_archive::pretend::Pretend;
use roost_auth::{
    AccessRequest, AuthContext, GuestExposure, Permit, PolicyKind, PolicySpec, Principal,
    ProjectSpec, SoftwareKey, authorize,
};
use roost_backup_core::{
    BackedUpVm, EfiStore, KeyLabel, Manifest, NVRAM, PieceList, SavedIdentity,
};
use roost_fleet_core::{BackupKey, RosterOp};
use roost_host::{FakeEffects, HostEffects};
use roost_hostfx::{Env, Paths};
use roost_privd_proto::{CoreRequest, HostMode, HostRequest, PoolId, StorageRequest, VolumeOp};
use roost_service::{
    Backend, BackupService, Clock, Deps, DiskToTake, FillVolumes, FleetService, Late, NodeConfig,
    NodeIdentity, SomeServices, TakeBackup, WantedBackup, testing::TestFleet,
};
use roost_spec::VmSpec;
use roost_store::Store;
use roost_types::{
    BackupId, BackupRoot, Bytes64, GiB, HowTaken, Labels, Millis, Name, NodeId, Origins, Sha256,
    UniqueName, UnixMillis, VmId, VolumeId,
};

#[cfg(target_os = "macos")]
mod darwin;

const NOW: u64 = 1_790_000_000_000;
const DAY: u64 = 24 * 60 * 60 * 1_000;
const MIB: usize = 1 << 20;

struct TestClock(AtomicU64);

impl Clock for TestClock {
    fn now(&self) -> UnixMillis {
        UnixMillis(self.0.load(Ordering::Relaxed))
    }

    fn monotonic(&self) -> Millis {
        Millis(self.0.load(Ordering::Relaxed))
    }
}

struct TestEnv(PathBuf);

impl Env for TestEnv {
    fn var(&self, name: &str) -> Option<std::ffi::OsString> {
        ["HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR"]
            .contains(&name)
            .then(|| self.0.clone().into())
    }
}

fn name(text: &str) -> Name {
    text.parse().unwrap()
}

/// A node with a VM that is down.
struct Node {
    directory: tempfile::TempDir,
    deps: Deps,
    host: Arc<dyn HostEffects>,
    clock: Arc<TestClock>,
    fleet: Arc<TestFleet>,
    service: Arc<dyn BackupService>,
    owner: Key,
    vm: VmId,
    disks: BTreeMap<Name, VolumeId>,
    nvram: VolumeId,
    expected_efi: Option<EfiStore>,
    restored_nvram: std::sync::Mutex<Option<VolumeId>>,
    /// What the VM is called.
    called: std::sync::Mutex<Name>,
}

impl Node {
    async fn new() -> Self {
        Self::with(|_| {}).await
    }

    async fn with(change: impl FnOnce(&mut BackupRoot)) -> Self {
        Self::of_fleet(1, change).await
    }

    /// The first node of a fleet, whose key is the one of the fleet as well.
    async fn of_fleet(key: u8, change: impl FnOnce(&mut BackupRoot)) -> Self {
        Self::with_host(key, change, tempfile::tempdir().unwrap(), |paths| {
            let host = Arc::new(FakeEffects::new(paths).unwrap());
            host.play_archive(Pretend);
            host
        })
        .await
    }

    async fn with_host(
        key: u8,
        change: impl FnOnce(&mut BackupRoot),
        directory: tempfile::TempDir,
        host: impl FnOnce(Paths) -> Arc<dyn HostEffects>,
    ) -> Self {
        let env = TestEnv(directory.path().to_owned());
        let paths = Paths::new(HostMode::User, Some(&"test".parse().unwrap()), &env).unwrap();
        let host = host(paths);
        let clock = Arc::new(TestClock(AtomicU64::new(NOW)));
        let signer = SoftwareKey::from_secret(&[key; 32]).unwrap();
        let store = directory.path().join("vault");
        fs::create_dir(&store).unwrap();
        let mut root = BackupRoot::new(store.to_str().unwrap().to_owned());
        change(&mut root);
        let config = NodeConfig {
            backup_roots: [(name("vault"), root)].into(),
            ..NodeConfig::default()
        };
        let key = roost_auth::Signer::public(&signer);
        let deps = Deps {
            store: Store::in_memory().unwrap(),
            host: host.clone(),
            clock: clock.clone(),
            node: NodeIdentity {
                id: NodeId::from_digest(&key.digest()),
                name: name("attic"),
                signer: Arc::new(signer),
                transport_key: [0; 32],
            },
            config: Arc::new(config),
            backends: vec![Backend::Fake],
            late: Late::default(),
        };
        let fleet = TestFleet::new(&deps);
        deps.late.fill_some(SomeServices {
            fleet: Some(fleet.clone()),
            ..SomeServices::default()
        });
        let id = || VolumeId::new(UnixMillis(NOW), rand::random());
        let mut node = Self {
            service: crate::new(deps.clone()),
            directory,
            deps,
            host,
            clock,
            fleet,
            owner: Key::generate(),
            vm: VmId::new(UnixMillis(NOW), rand::random()),
            disks: [(name("root"), id()), (name("data"), id())].into(),
            nvram: id(),
            expected_efi: None,
            restored_nvram: std::sync::Mutex::default(),
            called: std::sync::Mutex::new(name("web")),
        };
        let pool = PoolId(Name::default_storage());
        node.storage(StorageRequest::PutPool { pool, path: None })
            .await;
        node.make_volumes(node.vm, &node.disks.clone(), node.nvram)
            .await;
        node.add_key("owner", &node.owner.recipient(), None);
        for (at, byte) in [(0, 1), (3 * MIB, 2), ((1 << 30) - 1, 3)] {
            node.write("root", at, byte);
        }
        node.write("data", 5 * MIB, 4);
        node.service = crate::new(node.deps.clone());
        node
    }

    async fn storage(&self, request: StorageRequest) {
        let done = self.host.call(HostRequest::Storage(request)).await;
        done.unwrap();
    }

    async fn make_volumes(&self, vm: VmId, disks: &BTreeMap<Name, VolumeId>, nvram: VolumeId) {
        let pool = || PoolId(Name::default_storage());
        let account = HostRequest::Core(CoreRequest::AllocateUid { vm });
        self.host.call(account).await.unwrap();
        for &id in disks.values() {
            self.storage(StorageRequest::Volume(VolumeOp::CreateBlank {
                id,
                vm: Some(vm),
                pool: pool(),
                size: GiB(1),
            }))
            .await;
        }
        let nvram = VolumeOp::CreateNvram {
            id: nvram,
            vm,
            pool: pool(),
        };
        self.storage(StorageRequest::Volume(nvram)).await;
    }

    fn volume(&self, id: VolumeId) -> fs::File {
        let path = (self.host.paths()).volume(&PoolId(Name::default_storage()), &id);
        fs::File::options()
            .read(true)
            .write(true)
            .open(path)
            .unwrap()
    }

    fn write(&self, disk: &str, at: usize, byte: u8) {
        let disk = self.volume(self.disks[&name(disk)]);
        disk.write_all_at(&[byte], at as u64).unwrap();
    }

    fn vault(&self) -> PathBuf {
        self.directory.path().join("vault")
    }

    fn project(&self) -> UniqueName {
        self.fleet.unique(PolicyKind::Project, "default")
    }

    fn add_key(&self, called: &str, recipient: &str, project: Option<&str>) {
        let key = BackupKey {
            recipient: recipient.to_owned(),
            project: project.map(|project| self.fleet.unique(PolicyKind::Project, project)),
        };
        let put = key.put(name(called), Labels::default(), None).unwrap();
        self.fleet.apply(put);
    }

    fn definition(&self) -> BackedUpVm {
        BackedUpVm {
            name: self.called.lock().unwrap().clone(),
            project: name("default"),
            labels: Labels::default(),
            spec: VmSpec::default(),
            origins: Origins::default(),
            has: roost_caps::Granted::default(),
            identity: SavedIdentity {
                smbios_uuid: "8a1b1ea2-3a57-4a39-a4c1-5d3f4b7b2d10".parse().unwrap(),
                vmgenid: "0f8fad5b-d9cb-469f-a165-70867728950e".parse().unwrap(),
                macs: BTreeMap::new(),
                disk_serials: BTreeMap::new(),
                ports: BTreeMap::new(),
            },
            unknown: BTreeSet::new(),
        }
    }

    async fn choose(
        &self,
        root: Option<&Name>,
        pools: &[Name],
        same_disk: bool,
    ) -> Result<Name, Problem> {
        let project = self.project();
        let wanted = WantedBackup {
            root,
            vm: self.vm,
            project: &project,
            pools,
            size: GiB(self.disks.len() as u64),
            same_disk,
        };
        self.service.choose_root(wanted).await
    }

    async fn take(&self) -> Result<BackupId, Problem> {
        let id = BackupId::new(self.deps.clock.now(), rand::random());
        let disks = self.disks.iter().map(|(name, volume)| {
            let disk = DiskToTake {
                volume: *volume,
                size: GiB(1),
                image: None,
            };
            (name.clone(), disk)
        });
        let backup = TakeBackup {
            id,
            root: name("vault"),
            vm: self.vm,
            project: self.project(),
            how: HowTaken::Stopped,
            definition: self.definition(),
            disks: disks.collect(),
            nvram: self.nvram,
            expected_efi: self.expected_efi,
        };
        self.service.take(backup).await?;
        Ok(id)
    }

    async fn finish(&self, backup: BackupId) -> Result<(), Problem> {
        let vault = name("vault");
        let finished = self.service.finish(&vault, self.vm, backup).await;
        if finished.is_err() {
            self.service.give_up(&vault, self.vm, backup).await;
        }
        finished
    }

    async fn back_up(&self) -> BackupId {
        let id = self.take().await.unwrap();
        self.finish(id).await.unwrap();
        id
    }

    async fn list(&self) -> Vec<Backup> {
        let (backups, problems) = self.service.list().await.unwrap();
        assert_eq!(problems, [""; 0]);
        backups
    }

    async fn permit(&self, op: &'static str, backup: BackupId) -> Result<Permit, Problem> {
        let target = self.service.target(backup).await?;
        let spec = OPS.iter().find(|spec| spec.id == op).unwrap();
        let request = AccessRequest {
            op,
            privilege: spec.privilege.unwrap(),
            guest: GuestExposure::Never,
            principal: &Principal::LocalAdmin {
                node: self.deps.node.id,
                uid: 0,
                manifest: None,
            },
            target: &target,
            uses: &[],
            demand: None,
            grant: None,
            manager: None,
        };
        let roster = self.fleet.roster();
        let context = AuthContext {
            fleet: roster.fleet_id(),
            policy: roster.policy(),
            nodes: roster.facts(),
            me: self.deps.node.id,
            home: roster.home(),
            now: self.deps.clock.now(),
        };
        Ok(authorize(&context, &request).unwrap())
    }

    async fn open(&self, backup: BackupId) -> Result<OpenedBackup, Problem> {
        let permit = self.permit("backup.open", backup).await?;
        self.service.open(&permit).await
    }

    /// What the owner's computer does with the recovery key.
    fn access(owner: &Key, opened: &OpenedBackup) -> BackupAccess {
        let door = opened.door.peek_unverified().unwrap();
        let key = owner.open(&opened.key.0).unwrap();
        let recipient = Recipients::parse([door.recipient.as_str()]).unwrap();
        BackupAccess {
            key: Bytes64(recipient.seal(&key).unwrap()),
            door: door.recipient,
            force: false,
        }
    }

    /// Restores into a VM of its own, and returns what its disks have.
    async fn restore(&self, backup: BackupId) -> Result<BTreeMap<Name, VolumeId>, Problem> {
        let opened = self.open(backup).await?;
        let access = Self::access(&self.owner, &opened);
        let door = access.door.clone();
        let permit = self.permit("backup.restore", backup).await?;
        self.service.accept_key(&permit, access).await?;
        self.fill(backup, door).await
    }

    async fn fill(
        &self,
        backup: BackupId,
        door: String,
    ) -> Result<BTreeMap<Name, VolumeId>, Problem> {
        let vm = VmId::new(UnixMillis(NOW), rand::random());
        self.fill_vm(backup, door, vm).await
    }

    async fn fill_vm(
        &self,
        backup: BackupId,
        door: String,
        vm: VmId,
    ) -> Result<BTreeMap<Name, VolumeId>, Problem> {
        let id = || VolumeId::new(UnixMillis(NOW), rand::random());
        let disks: BTreeMap<_, _> = self.disks.keys().map(|disk| (disk.clone(), id())).collect();
        let nvram = id();
        self.make_volumes(vm, &disks, nvram).await;
        *self.restored_nvram.lock().unwrap() = Some(nvram);
        let fill = FillVolumes {
            backup,
            door,
            vm,
            disks: disks.clone(),
            nvram,
            expected_efi: self.expected_efi,
        };
        self.service.fill(fill).await?;
        Ok(disks)
    }

    fn assert_same(&self, restored: &BTreeMap<Name, VolumeId>) {
        for (disk, volume) in restored {
            let (was, is) = (self.volume(self.disks[disk]), self.volume(*volume));
            let mut parts = [vec![0; MIB], vec![0; MIB]];
            for part in 0..1024 {
                for (file, content) in [&was, &is].into_iter().zip(&mut parts) {
                    file.read_exact_at(content, part * MIB as u64).unwrap();
                }
                assert!(parts[0] == parts[1], "part {part} of {disk}");
            }
        }
    }
}

fn files(below: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(below).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            found.push(path);
        }
    }
    found.sort();
    found
}

fn pieces(below: &Path) -> Vec<PathBuf> {
    let mut files = files(below);
    files.retain(|path| path.to_str().unwrap().contains("/chunks/"));
    files
}

fn find(below: &Path, called: &str) -> PathBuf {
    let mut files = files(below).into_iter();
    let found = files.find(|path| path.file_name().unwrap() == called);
    found.unwrap_or_else(|| panic!("no {called}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn what_was_backed_up_comes_back() {
    let node = Node::new().await;
    // Longer than what encryption makes by chance.
    *node.called.lock().unwrap() = name("payroll-server");
    let first = node.back_up().await;
    let list = node.list().await;
    let [backup] = list.as_slice() else {
        panic!("{list:?}");
    };
    assert_eq!(
        (backup.id, backup.number, backup.vm, &backup.root),
        (first, 1, node.vm, &name("vault"))
    );
    assert_eq!(backup.vm_name, Some(name("payroll-server")));
    assert_eq!(backup.project, Some(name("default")));
    assert_eq!(backup.origin, BackupOrigin::Member);
    assert_eq!(backup.disks[&name("root")], 1 << 30);
    assert_eq!(backup.stays_until, UnixMillis(NOW + 14 * DAY));
    assert_eq!(backup.problem, None);
    // A piece for each place that was written to, and maybe the variables of the firmware.
    assert!((4..=5).contains(&pieces(&node.vault()).len()));

    let restored = node.restore(first).await.unwrap();
    node.assert_same(&restored);

    let opened = node.open(first).await.unwrap();
    let key = String::from_utf8(node.owner.open(&opened.key.0).unwrap().to_vec()).unwrap();
    let json = Key::parse(&key).unwrap().open(&opened.definition.0);
    assert_eq!(
        BackedUpVm::parse(&json.unwrap()).unwrap(),
        node.definition()
    );
    for file in files(&node.vault()) {
        let content = fs::read(&file).unwrap();
        for secret in ["payroll", "8a1b1ea2"] {
            let has = content
                .windows(secret.len())
                .any(|at| at == secret.as_bytes());
            assert!(!has, "{} says {secret}", file.display());
        }
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o77, 0);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_next_backup_stores_only_what_changed() {
    let node = Node::new().await;
    node.back_up().await;
    let before = pieces(&node.vault());
    node.write("root", 3 * MIB, 9);
    let second = node.back_up().await;
    let after = pieces(&node.vault());
    assert_eq!(after.len(), before.len() + 1);
    let list = node.list().await;
    assert_eq!(list[1].number, 2);
    assert!(list[1].bytes < list[0].bytes);
    node.assert_same(&node.restore(second).await.unwrap());

    // Whoever loses what he remembers stores everything again, and has two good backups.
    fs::remove_dir_all(node.host.paths().daemon().join("backups")).unwrap();
    let third = node.back_up().await;
    node.assert_same(&node.restore(third).await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_that_a_node_has_seen_is_for_no_further_backup() {
    let node = Node::new().await;
    let first = node.back_up().await;
    let second = node.back_up().await;
    let series = |backup: BackupId| {
        let id = backup.to_string();
        let all = files(&node.vault()).into_iter();
        let mut dirs = all.map(|file| file.parent().unwrap().to_owned());
        let dir = dirs.find(|dir| dir.to_str().unwrap().ends_with(&id));
        dir.unwrap().parent().unwrap().to_owned()
    };
    assert_eq!(series(first), series(second));
    // Looking is not enough: until its key came, the node cannot read anything.
    node.open(second).await.unwrap();
    // Neither is a restore that ends before the node has used it.
    let opened = node.open(second).await.unwrap();
    let access = Node::access(&node.owner, &opened);
    let permit = node.permit("backup.restore", second).await.unwrap();
    let door = access.door.clone();
    let accept = async || node.service.accept_key(&permit, access.clone()).await;
    accept().await.unwrap();
    let again = accept().await.unwrap_err();
    assert!(again.detail.contains("begun already"), "{again:?}");
    node.service.forget_key(&door);
    accept().await.unwrap_err();
    node.fill(second, door).await.unwrap_err();
    let third = node.back_up().await;
    assert_eq!(series(first), series(third));
    node.restore(second).await.unwrap();
    let fourth = node.back_up().await;
    assert_ne!(series(first), series(fourth));

    // Another recovery key opens nothing earlier, and everything later.
    let second_owner = Key::generate();
    node.add_key("partner", &second_owner.recipient(), None);
    let fifth = node.back_up().await;
    assert_ne!(series(fourth), series(fifth));
    let opened = node.open(fifth).await.unwrap();
    Node::access(&second_owner, &opened);
    let opened = node.open(fourth).await.unwrap();
    assert!(second_owner.open(&opened.key.0).is_err());
}

/// Otherwise nobody could tell it from the key of another VM that a node has put there.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_says_whose_it_is() {
    let node = Node::new().await;
    let label = async |backup| {
        let opened = node.open(backup).await.unwrap();
        let key = node.owner.open(&opened.key.0).unwrap();
        KeyLabel::of_key(str::from_utf8(&key).unwrap()).unwrap()
    };
    let first = label(node.back_up().await).await;
    assert_eq!(first.series.vm, node.vm);
    assert_eq!(first.series.node, node.deps.node.id);
    assert_eq!(
        (first.project.as_str(), first.vm.as_str()),
        ("default", "web")
    );
    assert_eq!(label(node.back_up().await).await, first);

    *node.called.lock().unwrap() = name("shop");
    let second = label(node.back_up().await).await;
    assert_eq!(second.vm.as_str(), "shop");
    assert_ne!(second.series.series, first.series.series);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_of_a_project_opens_only_its_backups() {
    let node = Node::new().await;
    let other = PolicySpec::Project(ProjectSpec::default());
    node.fleet.put("lab", &other);
    let (lab, own) = (Key::generate(), Key::generate());
    node.add_key("lab", &lab.recipient(), Some("lab"));
    node.add_key("own", &own.recipient(), Some("default"));
    let backup = node.back_up().await;
    let opened = node.open(backup).await.unwrap();
    assert!(node.owner.open(&opened.key.0).is_ok());
    assert!(own.open(&opened.key.0).is_ok());
    assert!(lab.open(&opened.key.0).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_recovery_key_there_is_no_backup() {
    let node = Node::new().await;
    node.fleet.apply(BackupKey::delete(name("owner")).unwrap());
    let refused = node.choose(None, &[], true).await;
    let refused = refused.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Conflict);
    assert!(refused.hint.unwrap().contains("roost backup init"));
    node.take().await.unwrap_err();
    assert_eq!(
        files(&node.vault()).len(),
        3,
        "only what explains the store"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_or_missing_piece_is_noticed_before_the_backup_counts() {
    let node = Node::new().await;
    let first = node.back_up().await;
    type Damage = fn(&Path);
    let damages: [Damage; 3] = [
        |piece| fs::write(piece, "x").unwrap(),
        |piece| {
            let mut content = fs::read(piece).unwrap();
            *content.last_mut().unwrap() ^= 1;
            fs::write(piece, content).unwrap();
        },
        |piece| fs::remove_file(piece).unwrap(),
    ];
    for damage in damages {
        node.write("data", 5 * MIB, rand::random());
        let next = node.take().await.unwrap();
        let list = node.list().await;
        assert!(list.iter().all(|backup| backup.id != next), "not finished");
        // One of them may be from before the last change, and of no backup but the first.
        for piece in &pieces(&node.vault())[..2] {
            damage(piece);
        }
        let refused = node.finish(next).await.unwrap_err();
        assert!(refused.detail.contains("damaged"), "{}", refused.detail);
        assert!(node.list().await.iter().all(|backup| backup.id != next));

        // The next one does not count on the piece, whichever backup had it first.
        let next = node.back_up().await;
        node.assert_same(&node.restore(next).await.unwrap());
        fs::remove_dir_all(node.vault().join(format!("fleet-{}", fleet(&node)))).unwrap();
        node.back_up().await;
    }
    let gone = node.open(first).await.unwrap_err();
    assert_eq!(gone.code, ProblemCode::NotFound);
}

fn fleet(node: &Node) -> roost_types::FleetId {
    node.fleet.roster().fleet_id()
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_restored_from_a_store_that_somebody_changed() {
    let node = Node::new().await;
    let backup = node.back_up().await;
    let keep = |path: &Path| (path.to_owned(), fs::read(path).unwrap());
    let vault = node.vault();
    for changed in ["manifest.json", "manifest.sig", "root.list", "key.age"] {
        let (path, content) = keep(&find(&vault, changed));
        let mut other = content.clone();
        let middle = other.len() / 2;
        other[middle] ^= 1;
        fs::write(&path, &other).unwrap();
        let list = node.list().await;
        assert!(list[0].problem.is_some(), "{changed}");
        node.open(backup).await.unwrap_err();
        fs::write(&path, content).unwrap();
        assert_eq!(node.list().await[0].problem, None);
    }
    let (path, content) = keep(&find(&vault, "vm.json.age"));
    fs::write(&path, "x").unwrap();
    assert!(node.list().await[0].problem.is_some());
    node.open(backup).await.unwrap_err();
    fs::write(&path, content).unwrap();

    node.finish(backup).await.unwrap();
    // Pieces are compared while they are written.
    let opened = node.open(backup).await.unwrap();
    let access = Node::access(&node.owner, &opened);
    let door = access.door.clone();
    let permit = node.permit("backup.restore", backup).await.unwrap();
    node.service.accept_key(&permit, access).await.unwrap();
    let (path, content) = keep(&pieces(&vault)[1]);
    fs::write(&path, pieces(&vault)[0].to_str().unwrap()).unwrap();
    assert!(node.finish(backup).await.is_err());
    let refused = node.fill(backup, door.clone()).await.unwrap_err();
    assert!(
        refused.detail.contains("other content"),
        "{}",
        refused.detail
    );
    fs::remove_file(&path).unwrap();
    let refused = node.fill(backup, door.clone()).await.unwrap_err();
    assert!(refused.detail.contains("missing"), "{}", refused.detail);
    fs::write(&path, content).unwrap();
    node.assert_same(&node.fill(backup, door.clone()).await.unwrap());
    // The key is for one restore.
    node.service.forget_key(&door);
    let refused = node.fill(backup, door).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Conflict);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_short_disk_cannot_be_passed_off_as_the_whole_disk() {
    let node = Node::new().await;
    node.volume(node.disks[&name("root")])
        .set_len(MIB as u64)
        .unwrap();
    let refused = node.take().await.unwrap_err();
    assert!(
        refused
            .detail
            .contains("disk root has 1048576 bytes, expected 1073741824"),
        "{}",
        refused.detail
    );
    assert!(node.list().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_large_receipt_number_cannot_prevent_the_next_backup() {
    let node = Node::new().await;
    node.back_up().await;
    let file = find(&node.vault(), "received.json");
    let mut receipt: roost_backup_core::Received =
        serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    receipt.number = u64::MAX;
    fs::write(file, serde_json::to_vec(&receipt).unwrap()).unwrap();
    let next = node.back_up().await;
    assert_eq!(node.open(next).await.unwrap().backup.number, u64::MAX);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_efi_store_must_match_the_firmware_that_was_pinned_for_backup() {
    let mut node = Node::new().await;
    node.expected_efi = Some(EfiStore::Vz);
    node.volume(node.nvram)
        .set_len(roost_types::ARM_VIRT_FLASH_BANK_BYTES)
        .unwrap();
    let refused = node.take().await.unwrap_err();
    assert!(
        refused
            .detail
            .contains("EFI variable store has 67108864 bytes, expected 131072"),
        "{refused:?}"
    );
    assert!(node.list().await.is_empty());
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn qemu_requires_a_matching_signed_layout_before_accepting_the_key() {
    use roost_types::Arch;
    for (arch, source, size, compatible) in [
        (Arch::X86_64, None, 540_672, true),
        (Arch::X86_64, None, 128 << 10, false),
        (Arch::Aarch64, None, 64 << 20, false),
        (Arch::Aarch64, Some(EfiStore::Vz), 128 << 10, false),
        (Arch::Aarch64, Some(EfiStore::ArmVirt), 64 << 20, true),
        (Arch::X86_64, Some(EfiStore::ArmVirt), 64 << 20, false),
    ] {
        let mut node = Node::with_host(
            1,
            |_| {},
            tempfile::tempdir().unwrap(),
            |paths| {
                let host = Arc::new(FakeEffects::new(paths).unwrap().with_arch(arch));
                host.play_archive(Pretend);
                host
            },
        )
        .await;
        node.expected_efi = source;
        node.volume(node.nvram).set_len(size).unwrap();
        let backup = node.back_up().await;
        node.deps.backends = vec![Backend::Qemu];
        node.service = crate::new(node.deps.clone());
        let opened = node.open(backup).await.unwrap();
        let permit = node.permit("backup.restore", backup).await.unwrap();
        let mut access = Node::access(&node.owner, &opened);
        access.force = true;
        let check = node.service.check_access(&permit, &access).await;
        let accepted = node.service.accept_key(&permit, access).await;
        for result in [check, accepted] {
            if compatible {
                result.unwrap();
            } else {
                let error = result.unwrap_err();
                assert!(error.detail.contains("backup EFI format"), "{error:?}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires age >= 1.3, openssl, jq, zstd and GNU coreutils; shows backup.helper backup.archive on any"]
async fn the_trusted_helper_recovers_every_signed_firmware_layout() {
    use roost_backup_core::{MANIFEST, SCRIPT};
    for efi in [EfiStore::Ovmf, EfiStore::ArmVirt, EfiStore::Vz] {
        let mut node = Node::new().await;
        node.expected_efi = Some(efi);
        let vars = node.volume(node.nvram);
        vars.set_len(efi.bytes()).unwrap();
        vars.write_all_at(b"EFI marker", 256).unwrap();
        let id = node.back_up().await;
        let opened = node.open(id).await.unwrap();
        assert_eq!(opened.backup.disks.len(), 2);
        assert_eq!(node.list().await[0].disks.len(), 2);
        let path = find(&node.vault(), MANIFEST);
        let private = tempfile::tempdir().unwrap();
        let sheet = private.path().join("sheet");
        let restored = private.path().join("vars");
        fs::write(&sheet, node.owner.secret().as_bytes()).unwrap();
        let output = std::process::Command::new("sh")
            .args(["-c", SCRIPT, "restore.sh"])
            .arg(sheet)
            .arg(node.deps.node.signer.public().to_string())
            .arg(path.parent().unwrap())
            .arg(efi.disk())
            .arg(&restored)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let file = fs::File::open(restored).unwrap();
        assert_eq!(file.metadata().unwrap().len(), efi.bytes());
        let mut marker = [0; 10];
        file.read_exact_at(&mut marker, 256).unwrap();
        assert_eq!(&marker, b"EFI marker");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mac_requires_signed_complete_raw_disks_and_known_efi_even_with_force() {
    use roost_backup_core::{LeftOut, list_file};
    use roost_types::VZ_EFI_VARIABLE_STORE_BYTES;

    let mut node = Node::new().await;
    node.expected_efi = Some(EfiStore::Vz);
    let nvram = EfiStore::Vz.disk();
    node.volume(node.nvram)
        .set_len(VZ_EFI_VARIABLE_STORE_BYTES)
        .unwrap();
    let backup = node.back_up().await;
    let opened = node.open(backup).await.unwrap();
    let permit = node.permit("backup.restore", backup).await.unwrap();
    let access = Node::access(&node.owner, &opened);
    let checked = node
        .service
        .checked_mac_efi_bytes(&permit, &access)
        .await
        .unwrap();
    assert_eq!(checked, VZ_EFI_VARIABLE_STORE_BYTES);

    let path = find(&node.vault(), "manifest.json");
    let original: Manifest = serde_json::from_slice(&opened.manifest.0).unwrap();
    let mut cases = Vec::new();
    let mut omitted = original.clone();
    omitted.left_out.push(LeftOut {
        what: "serial".into(),
        why: "unknown".into(),
    });
    cases.push((omitted, "incomplete"));
    let mut unknown = original.clone();
    unknown.how = HowTaken::Unknown;
    cases.push((unknown, "unknown"));
    let mut overlay = original.clone();
    overlay.disks.get_mut("root").unwrap().image = Some(Sha256::of(b"base"));
    cases.push((overlay, "base image"));
    let mut absent = original.clone();
    absent.disks.remove(nvram);
    absent.files.remove(&list_file(nvram));
    cases.push((absent, "no EFI"));
    let mut invalid = original;
    let size = VZ_EFI_VARIABLE_STORE_BYTES + 512;
    let list = PieceList::new(size).to_text();
    invalid.disks.get_mut(nvram).unwrap().size = size;
    invalid
        .files
        .insert(list_file(nvram), Sha256::of(list.as_bytes()));
    cases.push((invalid, "requires a raw"));
    for (manifest, expected) in cases {
        if expected == "requires a raw" {
            fs::write(path.with_file_name(list_file(nvram)), &list).unwrap();
        }
        let (bytes, signature) = manifest.sign(&*node.deps.node.signer).unwrap();
        fs::write(&path, bytes).unwrap();
        fs::write(path.with_file_name("manifest.sig"), signature).unwrap();
        let opened = node.open(backup).await.unwrap();
        let mut access = Node::access(&node.owner, &opened);
        access.force = true;
        node.service
            .check_access(&permit, &access)
            .await
            .unwrap_err();
        let problem = node
            .service
            .checked_mac_efi_bytes(&permit, &access)
            .await
            .unwrap_err();
        assert!(problem.detail.contains(expected), "{problem:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mac_cannot_restore_from_a_peer_in_the_same_fleet() {
    let mut node = Node::new().await;
    let backup = node.back_up().await;
    node.deps.node.id = node.fleet.add_node("cellar", 7);
    node.deps.node.signer = Arc::new(roost_service::testing::key(7));
    node.service = crate::new(node.deps.clone());
    let opened = node.open(backup).await.unwrap();
    assert_eq!(opened.backup.origin, BackupOrigin::Member);
    let mut access = Node::access(&node.owner, &opened);
    access.force = true;
    let permit = node.permit("backup.restore", backup).await.unwrap();
    let problem = node
        .service
        .checked_mac_efi_bytes(&permit, &access)
        .await
        .unwrap_err();
    assert!(problem.detail.contains("made by this node"), "{problem:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restore_stays_with_the_manifest_that_was_opened() {
    let node = Node::new().await;
    let backup = node.back_up().await;
    let opened = node.open(backup).await.unwrap();
    let access = Node::access(&node.owner, &opened);
    let permit = node.permit("backup.restore", backup).await.unwrap();

    // Both versions are valid, and even the signer and the backup id agree.
    let mut other: Manifest = serde_json::from_slice(&opened.manifest.0).unwrap();
    let blank = PieceList::new(other.disks["root"].size).to_text();
    other
        .files
        .insert("root.list".into(), Sha256::of(blank.as_bytes()));
    let (json, signature) = other.sign(&*node.deps.node.signer).unwrap();
    let manifest = find(&node.vault(), "manifest.json");
    let list = manifest.with_file_name("root.list");
    let original = fs::read(&list).unwrap();
    let switch = |changed| {
        let (bytes, sig, disk) = if changed {
            (&json, &signature, blank.as_bytes())
        } else {
            (&opened.manifest.0, &opened.signature.0, original.as_slice())
        };
        fs::write(&manifest, bytes).unwrap();
        fs::write(manifest.with_file_name("manifest.sig"), sig).unwrap();
        fs::write(&list, disk).unwrap();
    };

    switch(true);
    assert!(node.list().await[0].problem.is_none());
    assert!(node.service.check_access(&permit, &access).await.is_err());
    let problem = node
        .service
        .checked_mac_efi_bytes(&permit, &access)
        .await
        .unwrap_err();
    assert!(
        problem.detail.contains("missing or has changed"),
        "{problem:?}"
    );
    assert!(
        node.service
            .accept_key(&permit, access.clone())
            .await
            .is_err()
    );
    switch(false);
    let door = access.door.clone();
    node.service.accept_key(&permit, access).await.unwrap();
    switch(true);
    let refused = node.fill(backup, door.clone()).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Conflict);
    switch(false);
    let restored = node.fill(backup, door).await.unwrap();
    let mut first = [0];
    node.volume(restored[&name("root")])
        .read_exact_at(&mut first, 0)
        .unwrap();
    assert_eq!(first, [1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_copy_does_not_hide_the_whole_one() {
    let mut node = Node::new().await;
    let backup = node.back_up().await;
    let copy = node.directory.path().join("copy");
    for file in files(&node.vault()) {
        let to = copy.join(file.strip_prefix(node.vault()).unwrap());
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::copy(file, to).unwrap();
    }
    let root = BackupRoot::new(copy.to_str().unwrap().to_owned());
    Arc::make_mut(&mut node.deps.config)
        .backup_roots
        .insert(name("copy"), root);
    node.service = crate::new(node.deps.clone());
    let missing = pieces(&copy)[0].clone();
    let saved = fs::read(&missing).unwrap();
    fs::remove_file(&missing).unwrap();
    let list = node.list().await;
    let damaged = list
        .iter()
        .find(|backup| backup.root == name("copy"))
        .unwrap();
    assert!(damaged.problem.as_ref().unwrap().contains("missing"));
    assert_eq!(damaged.vm_name, Some(name("web")));
    assert_eq!(damaged.project, Some(name("default")));
    assert_eq!(node.open(backup).await.unwrap().backup.root, name("vault"));
    fs::write(&missing, b"damaged").unwrap();
    assert_eq!(node.open(backup).await.unwrap().backup.root, name("copy"));
    node.restore(backup).await.unwrap();
    fs::write(&missing, saved).unwrap();
    let list = find(&node.vault(), "root.list");
    let series = list.parent().unwrap().parent().unwrap();
    let away = node.directory.path().join("away");
    fs::rename(series, &away).unwrap();
    fs::write(series, b"broken directory").unwrap();
    assert_eq!(node.open(backup).await.unwrap().backup.root, name("copy"));
    fs::remove_file(series).unwrap();
    fs::rename(away, series).unwrap();
    fs::write(&list, b"cut").unwrap();
    assert_eq!(node.open(backup).await.unwrap().backup.root, name("copy"));
    let restored = node.restore(backup).await.unwrap();
    let mut first = [0];
    node.volume(restored[&name("root")])
        .read_exact_at(&mut first, 0)
        .unwrap();
    assert_eq!(first, [1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_deletes_a_backup_too_early() {
    let node = Node::new().await;
    let first = node.back_up().await;
    node.write("root", 3 * MIB, 9);
    let second = node.back_up().await;
    let permit = node.permit("backup.delete", first).await.unwrap();
    let refused = node.service.delete(&permit).await.unwrap_err();
    assert!(refused.detail.contains("14 days"), "{}", refused.detail);
    // Damaging what says it does not help either.
    fs::remove_file(find(&node.vault(), "received.json")).unwrap();
    node.service.delete(&permit).await.unwrap_err();
    assert_eq!(node.list().await.len(), 2);

    node.clock.0.fetch_add(14 * DAY, Ordering::Relaxed);
    let before = pieces(&node.vault()).len();
    let permit = node.permit("backup.delete", first).await.unwrap();
    node.service.delete(&permit).await.unwrap();
    assert_eq!(pieces(&node.vault()).len(), before - 1);
    assert_eq!(node.list().await.len(), 1);
    node.assert_same(&node.restore(second).await.unwrap());
    let permit = node.permit("backup.delete", second).await.unwrap();
    node.service.delete(&permit).await.unwrap();
    assert!(pieces(&node.vault()).is_empty());
    assert!(node.list().await.is_empty());
    let third = node.back_up().await;
    node.assert_same(&node.restore(third).await.unwrap());
}

/// It may lead to the only backups that somebody has.
#[tokio::test(flavor = "multi_thread")]
async fn no_piece_goes_while_a_backup_cannot_be_read() {
    let node = Node::new().await;
    let first = node.back_up().await;
    node.write("root", 3 * MIB, 9);
    node.back_up().await;
    let id = first.to_string();
    let directories = files(&node.vault()).into_iter();
    let mut directories = directories.map(|file| file.parent().unwrap().to_owned());
    let directory = directories.find(|at| at.to_str().unwrap().ends_with(&id));
    let directory = directory.unwrap();
    let moved = node.directory.path().join("moved");
    fs::rename(&directory, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &directory).unwrap();
    let before = pieces(&node.vault());
    node.back_up().await;
    let after = pieces(&node.vault());
    assert!(before.iter().all(|piece| after.contains(piece)));
    fs::remove_file(&directory).unwrap();
    fs::rename(&moved, &directory).unwrap();
    node.restore(first).await.unwrap();
}

/// A file manager leaves files of its own in every directory that somebody looks at.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_looks_at_the_disk_may_leave_files_there() {
    let node = Node::new().await;
    let first = node.back_up().await;
    for file in files(&node.vault()) {
        let own_name = file.file_name().unwrap().to_str().unwrap();
        fs::write(file.with_file_name(format!("._{own_name}")), "Mac OS X").unwrap();
        for directory in file.ancestors().skip(1) {
            fs::write(directory.join(".DS_Store"), "Bud1").unwrap();
            if directory == node.vault() {
                break;
            }
        }
    }
    node.write("root", 3 * MIB, 9);
    let second = node.back_up().await;
    assert_eq!(node.list().await.len(), 2);
    node.clock.0.fetch_add(14 * DAY, Ordering::Relaxed);
    let before = pieces(&node.vault()).len();
    let permit = node.permit("backup.delete", first).await.unwrap();
    node.service.delete(&permit).await.unwrap();
    assert!(pieces(&node.vault()).len() < before);
    assert_eq!(node.list().await.len(), 1);
    node.assert_same(&node.restore(second).await.unwrap());
}

/// Nobody could remove it, because the disk was gone or roostd was killed.
#[tokio::test(flavor = "multi_thread")]
async fn a_first_backup_that_was_never_finished_does_not_harm_the_next_one() {
    let node = Node::new().await;
    node.take().await.unwrap();
    let backup = node.back_up().await;
    node.assert_same(&node.restore(backup).await.unwrap());
    assert_eq!(node.list().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_vm_takes_more_room_than_it_may() {
    let node = Node::with(|root| root.per_vm = 1).await;
    // More than its disks ever hold, from an earlier backup.
    node.back_up().await;
    let junk = pieces(&node.vault())[0].with_file_name("junk");
    let junk = fs::File::create(junk).unwrap();
    junk.set_len(2 << 30).unwrap();
    node.write("root", 0, 9);
    let refused = node.take().await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Conflict);
    assert!(refused.detail.contains("the VM"), "{}", refused.detail);
    // Whoever asks hears it before the VM stops for nothing.
    let refused = node.choose(None, &[], true).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Conflict);

    let node = Node::with(|root| root.size_gib = Some(GiB(1))).await;
    let elsewhere = node.vault().join("lost+found");
    fs::create_dir(&elsewhere).unwrap();
    fs::File::create(elsewhere.join("other"))
        .unwrap()
        .set_len(2 << 30)
        .unwrap();
    node.choose(None, &[], true).await.unwrap();
    let other = node.vault().join(format!("fleet-{}", fleet(&node)));
    fs::create_dir_all(&other).unwrap();
    let other = fs::File::create(other.join("other")).unwrap();
    other.set_len((1 << 30) - 100_000).unwrap();
    node.volume(node.disks[&name("root")])
        .write_all_at(&noise(4 * MIB), 0)
        .unwrap();
    let refused = node.take().await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Conflict);
    let id = BackupId::new(UnixMillis(NOW), [0; 10]);
    node.service.give_up(&name("vault"), node.vm, id).await;
    assert!(node.list().await.is_empty());
}

/// Nothing that could be compressed.
fn noise(length: usize) -> Vec<u8> {
    let mut noise = Vec::with_capacity(length);
    while noise.len() < length {
        noise.extend(rand::random::<[u8; 32]>());
    }
    noise
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_that_is_gone_is_not_an_empty_one() {
    let node = Node::new().await;
    let backup = node.back_up().await;
    let (vault, away) = (node.vault(), node.directory.path().join("away"));
    fs::rename(&vault, &away).unwrap();
    let problems = node.service.list().await.unwrap().1;
    assert!(
        problems[0].starts_with("backups in vault: "),
        "{problems:?}"
    );
    let unknown = node.open(backup).await.unwrap_err();
    assert_eq!(unknown.code, ProblemCode::Unavailable);

    // This is what is left where a disk was mounted.
    fs::create_dir(&vault).unwrap();
    let refused = node.take().await.unwrap_err();
    assert!(refused.detail.contains("not mounted"), "{}", refused.detail);
    assert!(files(&vault).is_empty());
    let problems = node.service.list().await.unwrap().1;
    assert!(problems[0].contains("not mounted"), "{problems:?}");

    // Somebody has bought a new disk.
    fs::write(vault.join("format"), "roost backup store 1\n").unwrap();
    let again = node.back_up().await;
    node.assert_same(&node.restore(again).await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_attempt_that_failed_leaves_nothing_behind() {
    let node = Node::new().await;
    let first = node.back_up().await;
    let before = files(&node.vault());
    node.write("root", 3 * MIB, 9);
    // roostd was killed before it could give up.
    node.take().await.unwrap();
    assert!(files(&node.vault()).len() > before.len());
    let next = node.back_up().await;
    node.write("root", 3 * MIB, 8);
    let given_up = node.take().await.unwrap();
    node.service
        .give_up(&name("vault"), node.vm, given_up)
        .await;
    let series = pieces(&node.vault());
    assert_eq!(series.len(), pieces_of(&before) + 1);
    // Finishing twice is what a restart does.
    node.finish(next).await.unwrap();
    assert_eq!(node.list().await.len(), 2);
    node.assert_same_after_undo(first, next).await;
}

fn pieces_of(files: &[PathBuf]) -> usize {
    let is_piece = |path: &&PathBuf| path.to_str().unwrap().contains("/chunks/");
    files.iter().filter(is_piece).count()
}

impl Node {
    async fn assert_same_after_undo(&self, first: BackupId, next: BackupId) {
        let first = self.restore(first).await.unwrap();
        let next = self.restore(next).await.unwrap();
        for (restored, byte) in [(first, 2), (next, 9)] {
            let mut found = [0];
            let root = self.volume(restored[&name("root")]);
            root.read_exact_at(&mut found, 3 * MIB as u64).unwrap();
            assert_eq!(found, [byte]);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_node_of_this_fleet_is_believed() {
    let node = Node::new().await;
    let backup = node.back_up().await;
    // The same store at a node of another fleet.
    let other = Node::of_fleet(2, |_| {}).await;
    fs::remove_dir(other.vault()).unwrap();
    fs::rename(node.vault(), other.vault()).unwrap();
    assert_eq!(other.list().await[0].origin, BackupOrigin::OtherFleet);
    let opened = other.open(backup).await.unwrap();
    let access = Node::access(&node.owner, &opened);
    let permit = other.permit("backup.restore", backup).await.unwrap();
    let refused = other.service.accept_key(&permit, access.clone()).await;
    let refused = refused.unwrap_err();
    assert!(refused.detail.contains("another fleet"));
    let door = access.door.clone();
    let forced = BackupAccess {
        force: true,
        ..access
    };
    let refused = other
        .service
        .checked_mac_efi_bytes(&permit, &forced)
        .await
        .unwrap_err();
    assert!(refused.detail.contains("current fleet"), "{refused:?}");
    other.service.accept_key(&permit, forced).await.unwrap();
    other.fill(backup, door).await.unwrap();

    // Whoever has only read the store misses it as well when its disk is gone.
    fs::remove_dir_all(other.vault()).unwrap();
    fs::create_dir(other.vault()).unwrap();
    let problems = other.service.list().await.unwrap().1;
    assert!(problems[0].contains("not mounted"), "{problems:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_directory_that_somebody_named_has_to_exist() {
    let node = Node::new().await;
    assert_eq!(node.service.list().await.unwrap(), (vec![], vec![]));
    fs::remove_dir(node.vault()).unwrap();
    let problems = node.service.list().await.unwrap().1;
    assert!(problems[0].contains("opening "), "{problems:?}");
    let refused = node.choose(None, &[name("default")], false).await;
    let refused = refused.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Unavailable, "{refused:?}");
    assert!(refused.hint.unwrap().contains("mount its disk"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_dated_after_its_node_left_is_doubted() {
    let node = Node::new().await;
    let backup = node.back_up().await;
    let other = node.fleet.add_node("cellar", 7);
    node.fleet.move_home(other);
    let removed = RosterOp::RemoveNode {
        node: node.deps.node.id,
    };
    node.fleet.apply(removed);
    let list = node.list().await;
    assert_eq!(list[0].origin, BackupOrigin::Former);
    node.clock.0.fetch_add(DAY, Ordering::Relaxed);
    let later = node.back_up().await;
    let list = node.list().await;
    let origins: Vec<_> = list.iter().map(|backup| backup.origin).collect();
    assert_eq!(origins, [BackupOrigin::Former, BackupOrigin::AfterRemoval]);
    let opened = node.open(later).await.unwrap();
    let access = Node::access(&node.owner, &opened);
    let permit = node.permit("backup.restore", later).await.unwrap();
    let refused = node.service.accept_key(&permit, access).await.unwrap_err();
    assert!(refused.detail.contains("removed"), "{}", refused.detail);
    let _ = backup;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_place_on_the_disk_of_the_vm_has_to_be_wanted() {
    let node = Node::new().await;
    let pools = [Name::default_storage()];
    let refused = node.choose(None, &pools, false).await;
    let refused = refused.unwrap_err();
    assert!(
        refused.detail.contains("lost together"),
        "{}",
        refused.detail
    );
    let chosen = node.choose(None, &pools, true).await;
    assert_eq!(chosen.unwrap(), name("vault"));
    let unknown = name("cellar");
    let unknown = node.choose(Some(&unknown), &pools, true);
    assert_eq!(unknown.await.unwrap_err().code, ProblemCode::NotFound);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_variables_of_the_firmware_come_back() {
    let node = Node::new().await;
    let template = node.volume(node.nvram);
    let size = usize::try_from(template.metadata().unwrap().size()).unwrap();
    let variables = vec![7; size];
    template.write_all_at(&variables, 0).unwrap();
    let backup = node.back_up().await;
    let list = find(&node.vault(), &format!("{NVRAM}.list"));
    let list = fs::read_to_string(list).unwrap();
    assert!(list.contains(&format!("size {size}\n")), "{list}");
    node.restore(backup).await.unwrap();
    let restored = || {
        let volume = node.restored_nvram.lock().unwrap().unwrap();
        let path = node
            .host
            .paths()
            .volume(&PoolId(Name::default_storage()), &volume);
        fs::read(path).unwrap()
    };
    assert_eq!(restored(), variables);

    template.set_len(size as u64 + 512).unwrap();
    let backup = node.back_up().await;
    let failure = node.restore(backup).await.unwrap_err();
    assert!(failure.detail.contains("backup EFI format"), "{failure:?}");
    assert_eq!(restored().len(), size);
    assert_ne!(restored(), variables);
}
