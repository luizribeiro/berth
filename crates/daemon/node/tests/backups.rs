//! Backups of VMs, and VMs that come out of backups. The disks are files with real content, and
//! everything between them and the store is what a node runs.
#![allow(clippy::unwrap_used)]

mod common;

use std::{
    fs::{self, File},
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::{LazyLock, atomic::Ordering},
    time::Duration,
};

use roost_age::{Key, Recipients};
use roost_api::{
    Backup, BackupAccess, BackupKeySpec, BackupVm, CloneVm, DesiredPower, OpKind, OpState,
    Operation, Problem, ProblemCode, PutRequest, RestoreBackup, Vm, VmCreated,
};
use roost_auth::{Permit, Principal, Privilege, Target};
use roost_backup_core::BackedUpVm;
use roost_host::HostEffects as _;
use roost_privd_proto::{CoreRequest, HostRefusal, HostRequest, PoolId, RefusalKind, UnitVerb};
use roost_service::{PowerOptions, PowerVerb, WriteOptions};
use roost_spec::{DiskSource, VmPhase};
use roost_types::{
    BackupId, BackupRoot, Bytes64, GiB, HowTaken, Labels, Millis, Name, VmId, VolumeId,
};
use serde_json::{Value, json};

use common::{
    Node, World, apart_from_idle,
    guest::{Guest, connected},
    id, killed_everywhere, name, roostd, roostd_alone,
};

static OWNER: LazyLock<Key> = LazyLock::new(Key::generate);

const LAST: u64 = (1 << 30) - 1;

fn vault(world: &World) -> PathBuf {
    world.host.paths().daemon().join("vault")
}

/// Its node has a directory for backups.
fn world() -> World {
    let mut world = World::new();
    let vault = vault(&world);
    fs::create_dir_all(&vault).unwrap();
    let root = BackupRoot::new(vault.to_str().unwrap().to_owned());
    world.config.backup_roots.insert(name("vault"), root);
    world
}

fn spec() -> Value {
    json!({
        "disks": { "root": { "source": "blank", "size": 1 }, "data": { "source": "blank", "size": 1 } },
        "nics": { "lan": { "forwards": { "ssh": { "guestPort": 22 } } } },
        "cloudInit": { "hostname": "web" },
    })
}

fn disk(world: &World, volume: VolumeId) -> File {
    let paths = world.host.paths();
    let path = paths.volume(&PoolId(Name::default_storage()), &volume);
    File::options().read(true).write(true).open(path).unwrap()
}

fn byte(world: &World, volume: VolumeId, at: u64) -> u8 {
    let mut byte = [0];
    disk(world, volume).read_exact_at(&mut byte, at).unwrap();
    byte[0]
}

/// How many keys the backups in a directory have.
fn keys(directory: &Path) -> usize {
    let entries = fs::read_dir(directory).unwrap();
    let keys = entries.map(|entry| match entry.unwrap().path() {
        path if path.is_dir() => keys(&path),
        path => usize::from(path.ends_with("key.age")),
    });
    keys.sum()
}

/// Puts a mark on each disk of a VM, at its first and its last byte.
async fn mark(world: &World, node: &Node, vm: VmId, mark: u8) {
    for (n, volume) in (0..).zip(node.volumes(vm).await.into_values()) {
        for at in [0, LAST] {
            disk(world, volume).write_all_at(&[mark + n], at).unwrap();
        }
    }
}

async fn marks(world: &World, node: &Node, vm: VmId) -> Vec<u8> {
    let volumes = node.volumes(vm).await.into_values();
    let marks = volumes.map(|volume| {
        let first = byte(world, volume, 0);
        assert_eq!(first, byte(world, volume, LAST));
        first
    });
    marks.collect()
}

async fn add_key(node: &Node) {
    let permit = node.permit("backup.key.put", &Target::fleet());
    let key = PutRequest {
        labels: Labels::default(),
        spec: BackupKeySpec {
            recipient: OWNER.recipient(),
            project: None,
        },
    };
    let access = node.deps.late.access().unwrap();
    let put = access.put_backup_key(&permit, name("owner"), key, WriteOptions::default());
    put.await.unwrap();
}

async fn a_vm(world: &World, node: &Node) -> VmId {
    add_key(node).await;
    let vm = id(&node.create("web", spec()).await);
    mark(world, node, vm, 1).await;
    vm
}

async fn begin(node: &Node, vm: VmId, backup: BackupVm) -> Result<Operation, Problem> {
    let permit = node.on_with("vm.backup", vm, &[Privilege::VmPower]).await;
    let backup = BackupVm {
        same_disk: true,
        ..backup
    };
    node.vms.back_up(&permit, backup).await
}

fn stop() -> BackupVm {
    BackupVm {
        stop: true,
        ..BackupVm::default()
    }
}

async fn back_up(node: &Node, vm: VmId) -> BackupId {
    let operation = begin(node, vm, stop()).await.unwrap();
    let operation = node.finished(&operation).await;
    assert_eq!(operation.error, None);
    operation.backup.unwrap()
}

async fn backups(node: &Node) -> Vec<Backup> {
    let (backups, problems) = node.deps.late.backups().unwrap().list().await.unwrap();
    assert_eq!(problems, [""; 0]);
    backups
}

async fn on_backup(node: &Node, op: &str, backup: BackupId) -> Permit {
    on_backup_as(node, &node.admin(), op, backup).await
}

async fn on_backup_as(node: &Node, who: &Principal, op: &str, backup: BackupId) -> Permit {
    let new = Target::new_vm(Name::default_project(), node.me());
    on_backup_with(node, who, op, backup, &[(Privilege::VmPersist, new)]).await
}

async fn on_backup_with(
    node: &Node,
    who: &Principal,
    op: &str,
    backup: BackupId,
    also: &[(Privilege, Target)],
) -> Permit {
    let service = node.deps.late.backups().unwrap();
    let target = service.target(backup).await.unwrap();
    let uses = [Privilege::VmConfigure, Privilege::VmCredentials];
    let mut uses = uses.map(|privilege| (privilege, target.clone())).to_vec();
    uses.extend(also.iter().cloned());
    let roster = node.deps.late.fleet().unwrap().roster();
    let context = roster.auth(node.me(), node.deps.clock.now());
    node.permit_for(&context, who, op, &target, &uses, None)
}

/// What the computer of the owner does with the recovery key.
async fn unlocked(node: &Node, backup: BackupId) -> (BackedUpVm, BackupAccess) {
    let service = node.deps.late.backups().unwrap();
    let permit = on_backup(node, "backup.open", backup).await;
    let opened = service.open(&permit).await.unwrap();
    let key = OWNER.open(&opened.key.0).unwrap();
    let secret = Key::parse(str::from_utf8(&key).unwrap()).unwrap();
    let definition = secret.open(&opened.definition.0).unwrap();
    let door = opened.door.peek_unverified().unwrap().recipient;
    let sealed = Recipients::parse([door.as_str()]).unwrap().seal(&key);
    let access = BackupAccess {
        door,
        key: Bytes64(sealed.unwrap()),
        force: false,
    };
    (BackedUpVm::parse(&definition).unwrap(), access)
}

async fn restore_beside(
    node: &Node,
    backup: BackupId,
    called: &str,
    change: impl FnOnce(&mut RestoreBackup),
) -> Result<VmCreated, Problem> {
    let restore = request(node, backup, called, change).await;
    send(node, backup, restore).await
}

async fn request(
    node: &Node,
    backup: BackupId,
    called: &str,
    change: impl FnOnce(&mut RestoreBackup),
) -> RestoreBackup {
    let (definition, access) = unlocked(node, backup).await;
    let mut spec = definition.spec;
    for disk in spec.disks.values_mut() {
        disk.source = DiskSource::Blank;
        disk.size = Some(GiB(1));
    }
    let mut restore = RestoreBackup {
        id: Some(node.new_id()),
        name: name(called),
        project: Name::default_project(),
        labels: definition.labels,
        spec,
        identity: definition.identity,
        access,
    };
    change(&mut restore);
    restore
}

async fn send(node: &Node, backup: BackupId, restore: RestoreBackup) -> Result<VmCreated, Problem> {
    let permit = on_backup(node, "backup.restore", backup).await;
    node.vms.restore_beside(&permit, restore).await
}

async fn restore_over(node: &Node, vm: VmId, backup: BackupId) -> Result<Operation, Problem> {
    let (_, access) = unlocked(node, backup).await;
    let also = [Privilege::VmConfigure, Privilege::VmCredentials];
    let permit = node.on_with("vm.restore", vm, &also).await;
    let opens = on_backup(node, "backup.open", backup).await;
    node.vms.restore_over(&permit, &opens, access).await
}

async fn restored(node: &Node, created: VmCreated) -> Vm {
    let operation = node.finished(&created.operation).await;
    assert_eq!(operation.error, None);
    node.vm(id(&created.vm)).await
}

async fn kept(node: &Node) -> Vec<(String, VolumeId)> {
    let storage = node.deps.late.storage().unwrap();
    let volumes = storage.volumes(&node.admin()).await.unwrap();
    let volumes = volumes.iter().map(|volume| {
        // Otherwise nobody could look into it from another VM, or delete it.
        assert_eq!(volume.status.attached_to, None);
        (volume.metadata.name.to_string(), volume.status.id)
    });
    volumes.collect()
}

#[test]
fn a_restored_vm_is_persistent_only_from_a_permit_that_includes_it() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        let backup = back_up(&node, vm).await;
        let restore = async |called: &str, end: Option<u64>| {
            let restore = request(&node, backup, called, |restore| {
                restore.spec.persistent = Some(end.is_none());
                restore.spec.delete_after_seconds = end;
                restore.spec.protected = None;
            });
            let restore = restore.await;
            let admin = node.admin();
            let permit = on_backup_with(&node, &admin, "backup.restore", backup, &[]).await;
            node.vms.restore_beside(&permit, restore).await
        };
        let refused = restore("stays", None).await.unwrap_err();
        assert_eq!(refused.code, ProblemCode::Forbidden, "{refused:?}");
        assert!(refused.detail.contains("vm.persist"), "{refused:?}");
        let made = restored(&node, restore("ends", Some(3600)).await.unwrap()).await;
        assert_eq!(made.spec.persistent, Some(false));
    });
}

/// Otherwise one every night would keep a VM for ever that nobody wants.
#[test]
fn whoever_copies_a_stopped_vm_does_not_start_its_count_over() {
    let world = world();
    let days = Millis(500_000_000);
    let vms = roostd_alone(async {
        let node = world.boot().await;
        add_key(&node).await;
        let mut vms = Vec::new();
        for called in ["backup", "copy", "stop"] {
            let vm = id(&node.create(called, spec()).await);
            node.power(vm, PowerVerb::Stop).await;
            let timers = json!({ "idleTimeoutSeconds": 3_600, "keepStoppedSeconds": 604_800 });
            node.lives(vm, timers).await;
            vms.push(vm);
        }
        vms
    });
    roostd_alone(world.were_stopped_for(&vms, days));
    roostd_alone(async {
        let node = world.boot().await;
        world.host.looked().await;
        let [backup, copy, stop] = vms[..] else {
            panic!("{vms:?}");
        };
        let operation = begin(&node, backup, BackupVm::default()).await.unwrap();
        assert_eq!(node.finished(&operation).await.error, None);
        let also = [Privilege::VmCredentials, Privilege::VmPersist];
        let permit = node.on_with("vm.clone", copy, &also).await;
        let stays = CloneVm {
            persistent: Some(true),
            ..node.a_clone("second")
        };
        let made = node.copy(&permit, copy, stays).await;
        assert_eq!(node.finished(&made.unwrap().operation).await.error, None);
        node.power(stop, PowerVerb::Stop).await;
        // The node writes the count down only once it is off by minutes.
        for _ in 0..80 {
            world.clock.pass(Millis(5_000));
            world.host.looked().await;
        }
        for vm in [backup, copy] {
            assert!(node.stopped_for(vm).await.unwrap() > days);
        }
        assert!(node.stopped_for(stop).await.unwrap() < days);
    });
}

#[test]
fn a_backup_is_no_use_of_a_vm_that_runs() {
    let world = world();
    roostd_alone(async {
        let node = world.boot().await;
        add_key(&node).await;
        let mut guest = Guest::start(&world, &node, spec()).await;
        guest.tell_all().await;
        let before = guest.counts().await;
        let backup = BackupVm {
            graceful_seconds: Some(0),
            ..stop()
        };
        let operation = begin(&node, guest.vm, backup).await.unwrap();
        guest.proxy = connected(&world, guest.vm).await;
        assert_eq!(node.finished(&operation).await.error, None);
        guest.tell_all().await;
        assert!(guest.counts().await > before);
        assert_eq!(guest.last_use().await, None);
    });
}

#[test]
fn a_vm_that_runs_is_backed_up_while_it_is_down() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        let before = apart_from_idle(node.vm(vm).await);
        let refused = begin(&node, vm, BackupVm::default()).await.unwrap_err();
        assert_eq!(refused.code, ProblemCode::Conflict);
        assert!(refused.hint.unwrap().contains("--stop"));
        assert_eq!(apart_from_idle(node.vm(vm).await), before);

        let backup = back_up(&node, vm).await;
        let after = node.settled(vm, VmPhase::Running).await;
        assert_ne!(after.status.incarnation, before.status.incarnation);
        assert_eq!(after.spec, before.spec);
        assert_eq!(after.status.desired_power, DesiredPower::Running);
        let [listed] = &backups(&node).await[..] else {
            panic!("one backup");
        };
        assert_eq!(
            (listed.id, listed.vm, listed.how),
            (backup, vm, HowTaken::Stopped)
        );
        assert_eq!(listed.vm_name, Some(name("web")));
        let sizes: Vec<_> = listed.disks.values().copied().collect();
        assert_eq!(sizes, [1 << 30, 1 << 30]);
    });
}

#[test]
fn a_vm_that_is_down_stays_down_when_it_is_backed_up() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        node.power(vm, PowerVerb::Stop).await;
        let starts = world.host.starts();
        let operation = begin(&node, vm, BackupVm::default()).await.unwrap();
        assert_eq!(operation.kind, OpKind::Backup);
        assert_eq!(node.finished(&operation).await.error, None);
        assert_eq!(world.host.starts(), starts);
        assert_eq!(node.vm(vm).await.status.phase, VmPhase::Stopped);
    });
}

/// Whoever restores such a backup has to know that the file system may need a repair.
#[test]
fn a_backup_says_that_the_guest_did_not_shut_down() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        cut_power(&node, vm).await;
        let backup = back_up(&node, vm).await;
        let listed = backups(&node).await;
        assert_eq!((listed[0].id, listed[0].how), (backup, HowTaken::PowerCut));
    });
}

/// Nobody has started the VM since, so nothing repaired its file systems.
#[test]
fn a_backup_of_what_was_restored_says_how_that_was_taken() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        let clean = back_up(&node, vm).await;
        cut_power(&node, vm).await;
        let cut = back_up(&node, vm).await;
        let how = async |vm: VmId| {
            let backup = back_up(&node, vm).await;
            let listed = backups(&node).await.into_iter();
            let mut listed = listed.filter(|listed| listed.id == backup);
            listed.next().unwrap().how
        };
        let created = restore_beside(&node, cut, "web-old", |_| {}).await;
        let copy = id(&restored(&node, created.unwrap()).await);
        assert_eq!(how(copy).await, HowTaken::PowerCut);
        let permit = node.on_credentials("vm.clone", copy).await;
        let created = node.copy(&permit, copy, node.a_clone("web-older")).await;
        let clone = id(&restored(&node, created.unwrap()).await);
        assert_eq!(how(clone).await, HowTaken::PowerCut);
        node.power(copy, PowerVerb::Start).await;
        assert_eq!(how(copy).await, HowTaken::Stopped);

        // How it stopped last is nothing that its new disks know.
        for (from, expected) in [(clean, HowTaken::Stopped), (cut, HowTaken::PowerCut)] {
            let operation = restore_over(&node, vm, from).await.unwrap();
            assert_eq!(node.finished(&operation).await.error, None);
            assert_eq!(how(vm).await, expected);
        }
    });
}

async fn cut_power(node: &Node, vm: VmId) {
    let permit = node.on("vm.stop", vm).await;
    let force = PowerOptions {
        force: true,
        graceful: None,
    };
    let stop = node.vms.power(&permit, PowerVerb::Stop, force).await;
    assert_eq!(node.finished(&stop.unwrap()).await.error, None);
}

/// The guest does not shut down, and somebody needs the VM down now.
#[test]
fn whoever_stops_a_vm_by_force_does_not_wait_for_its_backup() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        world.host.deaf.store(true, Ordering::SeqCst);
        let backup = begin(&node, vm, stop()).await.unwrap();
        let waits = async || node.now(&backup).await.steps.last()?.gives_up_at;
        node.eventually("the guest was asked", waits).await;
        cut_power(&node, vm).await;
        let backup = node.finished(&backup).await;
        let problem = backup.error.unwrap();
        assert!(problem.detail.contains("took its place"), "{problem}");
        assert_eq!(node.vm(vm).await.status.phase, VmPhase::Stopped);
        assert_eq!(backups(&node).await, []);
    });
}

#[test]
fn a_restore_beside_makes_another_vm_with_the_same_disks() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        let backup = back_up(&node, vm).await;
        mark(&world, &node, vm, 50).await;
        let created = restore_beside(&node, backup, "web-old", |request| {
            let nics = request.spec.nics.as_mut().unwrap();
            let mac = *request.identity.macs.values().next().unwrap();
            nics.get_mut(&name("lan")).unwrap().mac = Some(mac);
        })
        .await;
        let copy = restored(&node, created.unwrap()).await;
        assert_ne!(id(&copy), vm);
        assert_eq!(copy.spec.cloud_init.as_ref().unwrap().hostname, None);
        assert_eq!(copy.metadata.name, name("web-old"));
        assert_eq!(marks(&world, &node, id(&copy)).await, [1, 2]);
        // The original goes on, and nobody started another guest that is called the same.
        assert_eq!(marks(&world, &node, vm).await, [50, 51]);
        assert_eq!(copy.status.phase, VmPhase::Stopped);
        assert_eq!(copy.status.desired_power, DesiredPower::Stopped);
        let [old, new] = [vm, id(&copy)].map(async |vm| node.definition(vm).await);
        let (old, new) = (old.await["identity"].take(), new.await["identity"].take());
        for own in ["smbios_uuid", "vmgenid", "macs", "disk_serials"] {
            assert!(!old[own].is_null());
            assert_ne!(old[own], new[own], "{own}");
        }
        // Where its devices are does not change, or the guest would call them something else.
        assert!(!old["ports"].is_null());
        assert_eq!(old["ports"], new["ports"]);
        assert_eq!(copy.spec.cpu, node.vm(vm).await.spec.cpu);
        node.power(id(&copy), PowerVerb::Start).await;
    });
}

/// Nothing in the backup says `persistent` then.
#[test]
fn a_backup_of_a_vm_from_an_older_version_can_be_restored() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        for (then, persistent, delete_after) in [
            (json!({ "onExpire": "stop" }), true, None),
            (
                json!({ "onExpire": "delete", "ttlSeconds": 7200 }),
                false,
                Some(7200),
            ),
        ] {
            node.rewrite(vm, move |row| {
                let spec = row["definition"]["spec"].as_object_mut().unwrap();
                spec.remove("persistent");
                spec.extend(then.as_object().unwrap().clone());
                spec["protected"] = persistent.into();
            })
            .await;
            let backup = back_up(&node, vm).await;
            let called = format!("web-{persistent}");
            let created = restore_beside(&node, backup, &called, |_| {}).await;
            let copy = restored(&node, created.unwrap()).await;
            assert_eq!(copy.spec.persistent, Some(persistent));
            assert_eq!(copy.spec.delete_after_seconds, delete_after);
            assert_eq!(copy.status.expires_at.is_some(), !persistent);
        }
    });
}

/// The answer to the first request may be lost, together with everything that roostd remembers.
#[test]
fn a_restore_that_is_asked_for_twice_makes_one_vm() {
    let world = world();
    let (backup, asked, copy) = roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        let backup = back_up(&node, vm).await;
        let asked = request(&node, backup, "web-old", |_| {}).await;
        let created = send(&node, backup, asked.clone()).await.unwrap();
        (backup, asked, id(&restored(&node, created).await))
    });
    roostd(async {
        let node = world.boot().await;
        let mut larger = asked.clone();
        larger.spec.disks.get_mut(&name("root")).unwrap().size = Some(GiB(2));
        let refused = send(&node, backup, larger).await.unwrap_err();
        assert_eq!(refused.code, ProblemCode::AlreadyExists);
        let created = send(&node, backup, asked).await.unwrap();
        assert_eq!(id(&restored(&node, created).await), copy);
        assert_eq!(node.vms.list(&node.admin()).await.unwrap().len(), 2);
    });
}

#[test]
fn the_id_of_a_restored_vm_serves_one_request_of_one_caller() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        let backup = back_up(&node, vm).await;
        let asked = request(&node, backup, "web-old", |_| {}).await;
        let mut old = asked.clone();
        old.id = Some(node.old_id());
        let refused = send(&node, backup, old).await.unwrap_err();
        assert_eq!(refused.code, ProblemCode::Invalid);

        let created = send(&node, backup, asked.clone()).await.unwrap();
        let copy = id(&restored(&node, created).await);
        let permit = on_backup_as(&node, &node.another_admin(), "backup.restore", backup).await;
        let refused = node.vms.restore_beside(&permit, asked.clone()).await;
        assert_eq!(refused.unwrap_err().code, ProblemCode::AlreadyExists);
        assert_eq!(node.vms.list(&node.admin()).await.unwrap().len(), 2);

        let permit = node.on("vm.delete", copy).await;
        let deleted = node.vms.delete(&permit, Default::default()).await;
        assert_eq!(node.finished(&deleted.unwrap()).await.error, None);
        let refused = send(&node, backup, asked).await.unwrap_err();
        assert_eq!(refused.code, ProblemCode::AlreadyExists);
    });
}

/// A guest from an image looks for its settings, such as those of the network, on the disk that roost
/// makes for cloud-init. An old system without one would be set up anew if it had one.
#[test]
fn a_restored_guest_has_a_disk_for_cloud_init_if_it_had_one() {
    let world = world();
    world.host.has_guest_agent();
    roostd(async {
        let node = world.boot().await;
        add_key(&node).await;
        let image = format!("sha256:{}", world.storage.add_image("system", 1));
        let image = json!({ "disks": { "root": { "source": { "image": image }, "size": 1 } } });
        let blank = json!({ "disks": { "root": { "source": "blank", "size": 1 } } });
        for (called, spec, has_one) in [("web", image, true), ("old", blank, false)] {
            let vm = id(&node.create(called, spec).await);
            let backup = back_up(&node, vm).await;
            let created = restore_beside(&node, backup, &format!("{called}-2"), |_| {}).await;
            let copy = restored(&node, created.unwrap()).await;
            let [before, after] = [vm, id(&copy)].map(async |vm| node.definition(vm).await);
            let (before, after) = (before.await, after.await);
            assert_eq!(before["seed"].is_string(), has_one, "{before}");
            assert_eq!(after["seed"].is_string(), has_one, "{after}");
            assert_eq!(after["agent"], before["agent"]);
        }
    });
}

#[test]
fn restoring_beside_checks_placement_before_using_the_key() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        let backup = back_up(&node, vm).await;
        let original = request(&node, backup, "copy", |request| {
            request.spec.arch = Some(roost_types::Arch::X86_64);
        })
        .await;
        let here = &node.deps.node.name;
        for (placement, why) in [
            (
                json!({ "require": { "notOn": [here] } }),
                "excluded by name",
            ),
            (
                json!({ "require": { "nodeLabels": { "rack": "west" } } }),
                "rack=west",
            ),
            (json!({ "target": { "node": "other-node" } }), "other-node"),
            (json!({ "target": { "pool": "other-pool" } }), "other-pool"),
        ] {
            let mut copy = original.clone();
            copy.spec.placement = serde_json::from_value(placement).unwrap();
            let problem = send(&node, backup, copy).await.unwrap_err();
            assert_eq!(problem.code, ProblemCode::Conflict);
            assert!(problem.detail.contains(why), "{problem}");
        }
        let mut copy = original.clone();
        copy.spec.placement.require.backend = Some("vz".parse().unwrap());
        let problem = send(&node, backup, copy).await.unwrap_err();
        assert_eq!(problem.code, ProblemCode::Unsupported);
        assert_eq!(node.vms.list(&node.admin()).await.unwrap().len(), 1);
        let copy = send(&node, backup, original).await.unwrap();
        let copy = restored(&node, copy).await;
        assert_eq!(copy.status.phase, VmPhase::Stopped);
        assert_eq!(copy.spec.arch, Some(roost_types::Arch::X86_64));
        assert_eq!(
            copy.spec.placement.target,
            roost_spec::PlacementTarget::Auto
        );
    });
}

#[test]
fn a_restore_beside_refuses_the_original_vm_id() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        let backup = back_up(&node, vm).await;
        let refused =
            restore_beside(&node, backup, "web-old", |request| request.id = Some(vm)).await;
        let refused = refused.unwrap_err();
        assert_eq!(refused.code, ProblemCode::Conflict);
        assert!(refused.detail.contains("its own id"), "{refused:?}");
        assert_eq!(node.vms.list(&node.admin()).await.unwrap().len(), 1);
    });
}

#[test]
fn neither_restore_path_can_discard_the_signed_firmware() {
    use roost_backup_core::{EfiStore, MANIFEST, Manifest, NVRAM, SIGNATURE, list_file};
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        let backup = back_up(&node, vm).await;
        let before = apart_from_idle(node.vm(vm).await);
        let original = node.volumes(vm).await;
        let path = files(&vault(&world))
            .into_iter()
            .map(PathBuf::from)
            .find(|path| path.ends_with(MANIFEST))
            .unwrap();
        let mut manifest: Manifest = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let old = list_file(NVRAM);
        let other = EfiStore::Vz.disk();
        let list = list_file(other);
        let digest = manifest.files.remove(&old).unwrap();
        let disk = manifest.disks.remove(NVRAM).unwrap();
        fs::rename(path.with_file_name(&old), path.with_file_name(&list)).unwrap();
        manifest.files.insert(list, digest);
        manifest.disks.insert(other.into(), disk);
        let (bytes, signature) = manifest.sign(&*node.deps.node.signer).unwrap();
        fs::write(&path, bytes).unwrap();
        fs::write(path.with_file_name(SIGNATURE), signature).unwrap();
        let beside =
            restore_beside(&node, backup, "web-old", |body| body.access.force = true).await;
        let over = restore_over(&node, vm, backup).await;
        for refused in [beside.unwrap_err(), over.unwrap_err()] {
            assert_eq!(refused.code, ProblemCode::Conflict);
            assert!(refused.detail.contains("backup EFI format"), "{refused:?}");
        }
        assert_eq!(apart_from_idle(node.vm(vm).await), before);
        assert_eq!(node.volumes(vm).await, original);
        assert_eq!(node.vms.list(&node.admin()).await.unwrap().len(), 1);
    });
}

/// Otherwise the next backup would store all disks again.
#[test]
fn a_restore_that_is_refused_leaves_the_backups_as_they_are() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        let backup = back_up(&node, vm).await;
        let service = node.deps.late.backups().unwrap();
        let permit = on_backup(&node, "backup.restore", backup).await;
        // Whoever takes over the node later finds no key in its memory.
        let has_key = async |asked: &RestoreBackup| {
            let has = service.check_access(&permit, &asked.access).await;
            has.is_ok()
        };
        let asked = request(&node, backup, "web", |_| {}).await;
        assert!(has_key(&asked).await);
        let refused = send(&node, backup, asked.clone()).await.unwrap_err();
        assert_eq!(refused.code, ProblemCode::AlreadyExists);
        assert!(
            refused.detail.contains("has a VM web already"),
            "{refused:?}"
        );
        assert!(!has_key(&asked).await);
        back_up(&node, vm).await;
        assert_eq!(keys(&vault(&world)), 1);
        let asked = request(&node, backup, "web-old", |_| {}).await;
        let created = send(&node, backup, asked.clone()).await;
        restored(&node, created.unwrap()).await;
        assert!(!has_key(&asked).await);
        back_up(&node, vm).await;
        assert_eq!(keys(&vault(&world)), 2);
    });
}

/// The host has started the VM by itself, and roostd looks only after the restore has begun.
#[test]
fn a_run_that_nobody_saw_says_nothing_about_restored_disks() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        cut_power(&node, vm).await;
        let backup = back_up(&node, vm).await;
        let start = CoreRequest::Unit {
            vm,
            verb: UnitVerb::Start,
        };
        world.host.call(start.into()).await.unwrap();
        world.host.fake.exit(&vm, 0).unwrap();
        let operation = restore_over(&node, vm, backup).await.unwrap();
        assert_eq!(node.finished(&operation).await.error, None);
        let last = back_up(&node, vm).await;
        let listed = backups(&node).await;
        let listed = listed.iter().find(|listed| listed.id == last).unwrap();
        assert_eq!(listed.how, HowTaken::PowerCut);
    });
}

/// Somebody has stopped the VM before, but nobody wants the end of what it is now.
#[test]
fn a_backup_or_a_restore_takes_back_that_a_vm_may_go_soon() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        let may_go = async || {
            let noted = node.activity(vm).await;
            noted.is_some_and(|noted| noted["endWasWanted"] == true)
        };
        let backup = back_up(&node, vm).await;
        node.power(vm, PowerVerb::Stop).await;
        assert!(may_go().await);
        let restore = restore_over(&node, vm, backup).await.unwrap();
        assert!(!may_go().await);
        assert_eq!(node.finished(&restore).await.error, None);
        assert!(!may_go().await);

        node.power(vm, PowerVerb::Stop).await;
        assert!(may_go().await);
        // The host starts it by itself, and the backup is to do that again.
        let gate = world.host.hold_a_look().await;
        let verb = UnitVerb::Start;
        let start = CoreRequest::Unit { vm, verb };
        world.host.call(start.into()).await.unwrap();
        let backup = begin(&node, vm, stop()).await.unwrap();
        assert!(!may_go().await);
        gate.open.notify_one();
        assert_eq!(node.finished(&backup).await.error, None);
    });
}

#[test]
fn a_restore_over_a_vm_keeps_what_was_there() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        let backup = back_up(&node, vm).await;
        mark(&world, &node, vm, 50).await;
        let refused = restore_over(&node, vm, backup).await.unwrap_err();
        assert!(refused.detail.contains("stop it first"), "{refused:?}");
        // The node did not see the key, and uses it for further backups.
        back_up(&node, vm).await;
        assert_eq!(keys(&vault(&world)), 1);
        node.power(vm, PowerVerb::Stop).await;
        let before = node.vm(vm).await;
        let mut old = node.definition(vm).await["identity"].take();
        let operation = restore_over(&node, vm, backup).await.unwrap();
        let operation = node.finished(&operation).await;
        assert_eq!((operation.error, operation.backup), (None, Some(backup)));

        assert_eq!(marks(&world, &node, vm).await, [1, 2]);
        let after = node.vm(vm).await;
        // Whoever manages the VM has nothing to undo.
        assert_eq!(
            (&after.spec, &after.metadata.name),
            (&before.spec, &before.metadata.name)
        );
        let mut new = node.definition(vm).await["identity"].take();
        // The guest hears that it went back in time, and knows its hardware.
        assert_ne!(old["vmgenid"].take(), new["vmgenid"].take());
        assert_eq!(old, new);
        let kept = kept(&node).await;
        let mut contents = Vec::new();
        for (called, volume) in &kept {
            assert!(
                called.starts_with("web-") && called.contains("-before-20"),
                "{called}"
            );
            contents.push(byte(&world, *volume, LAST));
        }
        contents.sort_unstable();
        assert_eq!(contents, [50, 51]);
        node.power(vm, PowerVerb::Start).await;
    });
}

#[test]
fn restoring_over_a_vm_rolls_back_only_before_publication() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        node.power(vm, PowerVerb::Stop).await;
        let nvram = async || {
            node.definition(vm).await["nvram"]
                .as_str()
                .unwrap()
                .parse::<VolumeId>()
                .unwrap()
        };
        let original = nvram().await;
        disk(&world, original).write_all_at(&[7], 0).unwrap();
        let backup = back_up(&node, vm).await;
        mark(&world, &node, vm, 50).await;
        disk(&world, original).write_all_at(&[9], 0).unwrap();
        let before = node.definition(vm).await;
        world.host.fake.refuse_next(
            |req| matches!(req, HostRequest::Core(CoreRequest::Apply { .. })),
            HostRefusal::new(RefusalKind::NoSpace, "no space"),
        );
        let refused = restore_over(&node, vm, backup).await.unwrap();
        assert!(node.finished(&refused).await.error.is_some());
        assert_eq!(node.definition(vm).await, before);
        assert_eq!(marks(&world, &node, vm).await, [50, 51]);
        assert_eq!(byte(&world, original, 0), 9);
        assert!(kept(&node).await.is_empty());

        world.host.fail_after_publish.store(true, Ordering::Relaxed);
        let restored = restore_over(&node, vm, backup).await.unwrap();
        assert_eq!(node.finished(&restored).await.error, None);
        assert_eq!(marks(&world, &node, vm).await, [1, 2]);
        let new = nvram().await;
        assert_ne!(new, original);
        assert_eq!(byte(&world, new, 0), 7);
        let mut previous = kept(&node)
            .await
            .into_iter()
            .map(|(_, volume)| byte(&world, volume, 0))
            .collect::<Vec<_>>();
        previous.sort_unstable();
        assert_eq!(previous, [50, 51]);
        node.power(vm, PowerVerb::Start).await;
    });
}

#[test]
fn a_restore_keeps_the_full_grown_disk_and_clears_the_tail_of_its_replacement() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        let backup = back_up(&node, vm).await;
        node.power(vm, PowerVerb::Stop).await;
        let grow = json!({ "disks": { "data": { "size": 2 } } });
        node.patch(vm, grow, WriteOptions::default()).await.unwrap();
        node.settled(vm, VmPhase::Stopped).await;
        node.power(vm, PowerVerb::Start).await;
        let data = async |vm| node.volumes(vm).await[&name("data")];
        let previous = data(vm).await;
        let end = (2 << 30) - 1;
        assert_eq!(disk(&world, previous).metadata().unwrap().len(), end + 1);
        disk(&world, previous).write_all_at(&[50], LAST).unwrap();
        disk(&world, previous).write_all_at(&[51], end).unwrap();
        node.power(vm, PowerVerb::Stop).await;
        let operation = restore_over(&node, vm, backup).await.unwrap();
        assert_eq!(node.finished(&operation).await.error, None);
        assert!(kept(&node).await.iter().any(|(_, id)| *id == previous));
        assert_eq!(byte(&world, previous, LAST), 50);
        assert_eq!(byte(&world, previous, end), 51);
        let larger = |new: &mut RestoreBackup| {
            new.spec.disks.get_mut(&name("data")).unwrap().size = Some(GiB(2));
        };
        let copy = restore_beside(&node, backup, "copy", larger).await.unwrap();
        let copy = id(&restored(&node, copy).await);
        for volume in [data(vm).await, data(copy).await] {
            assert_ne!(volume, previous);
            assert_eq!(disk(&world, volume).metadata().unwrap().len(), end + 1);
            assert_eq!(byte(&world, volume, LAST), 1);
            assert_eq!(byte(&world, volume, end), 0);
        }
    });
}

#[test]
fn a_restore_never_mixes_disks_from_different_dates() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        let backup = back_up(&node, vm).await;
        node.power(vm, PowerVerb::Stop).await;
        let extra = json!({ "disks": { "wal": { "source": "blank", "size": 1 } } });
        node.patch(vm, extra, WriteOptions::default())
            .await
            .unwrap();
        node.settled(vm, VmPhase::Stopped).await;
        node.power(vm, PowerVerb::Start).await;
        mark(&world, &node, vm, 50).await;
        node.power(vm, PowerVerb::Stop).await;
        let refused = restore_over(&node, vm, backup).await.unwrap_err();
        assert_eq!(refused.code, ProblemCode::Conflict);
        assert!(refused.detail.contains("wal"), "{refused:?}");
        assert!(refused.hint.unwrap().contains("--as"));
        assert_eq!(marks(&world, &node, vm).await, [50, 51, 52]);
        assert!(kept(&node).await.is_empty());
    });
}

#[test]
fn a_backup_takes_the_place_of_no_other_vm() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        let other = json!({ "disks": { "root": { "source": "blank", "size": 1 } } });
        let other = id(&node.create("other", other).await);
        node.power(other, PowerVerb::Stop).await;
        let backup = back_up(&node, vm).await;
        let refused = restore_over(&node, other, backup).await.unwrap_err();
        assert!(refused.detail.contains("another VM"), "{refused:?}");

        // The VM has fewer disks than it had.
        node.power(vm, PowerVerb::Stop).await;
        let fewer = json!({ "disks": { "data": null } });
        let patched = node.patch(vm, fewer, WriteOptions::default()).await;
        patched.unwrap();
        node.settled(vm, VmPhase::Stopped).await;
        let refused = restore_over(&node, vm, backup).await.unwrap_err();
        assert!(refused.hint.is_some(), "{refused:?}");
    });
}

/// The guest is worth more than its backup.
#[test]
fn a_vm_runs_again_after_a_backup_that_failed() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        let archive = |request: &HostRequest| {
            matches!(request, HostRequest::Core(CoreRequest::Archive { .. }))
        };
        let gate = world.host.hold_next(archive);
        let operation = begin(&node, vm, stop()).await.unwrap();
        gate.reached.notified().await;
        // Somebody pulls the disk out.
        let (vault, away) = (vault(&world), vault(&world).with_extension("away"));
        fs::rename(&vault, &away).unwrap();
        gate.open.notify_one();
        let operation = node.finished(&operation).await;
        assert_eq!(operation.state, OpState::Failed);
        node.settled(vm, VmPhase::Running).await;
        fs::rename(&away, &vault).unwrap();
        assert_eq!(backups(&node).await, []);
        back_up(&node, vm).await;
        assert_eq!(backups(&node).await.len(), 1);
    });
}

/// A full place is no reason to stop a VM.
/// Reading a large disk can take hours.
#[test]
fn a_vm_runs_until_the_disks_of_another_one_are_read() {
    let world = world();
    roostd(async {
        let node = world.boot().await;
        let first = a_vm(&world, &node).await;
        let second = id(&node.create("db", spec()).await);
        back_up(&node, first).await;
        let lock = format!("vm-{first}/lock");
        let mut files = files(&vault(&world)).into_iter();
        let lock = files.find(|path| path.ends_with(&lock)).unwrap();
        let in_use = File::open(lock).unwrap();
        in_use.lock().unwrap();
        let phase = async |vm| node.vm(vm).await.status.phase;
        let reads = begin(&node, first, stop()).await.unwrap();
        node.eventually("the first one is down", async || {
            (phase(first).await == VmPhase::Stopped).then_some(())
        })
        .await;
        let waits = begin(&node, second, stop()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(node.now(&waits).await.steps, []);
        assert_eq!(phase(second).await, VmPhase::Running);
        drop(in_use);
        for operation in [reads, waits] {
            assert_eq!(node.finished(&operation).await.error, None);
        }
        for vm in [first, second] {
            node.settled(vm, VmPhase::Running).await;
        }
    });
}

#[test]
fn a_vm_does_not_stop_for_a_backup_without_room() {
    let mut world = world();
    let root = world.config.backup_roots.get_mut(&name("vault")).unwrap();
    root.size_gib = Some(GiB(0));
    roostd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        let refused = begin(&node, vm, stop()).await.unwrap_err();
        assert_eq!(refused.code, ProblemCode::Conflict);
        assert_eq!(node.vm(vm).await.status.phase, VmPhase::Running);
    });
}

async fn no_operation_runs(node: &Node) -> Vec<Operation> {
    node.eventually("every operation ends", async || {
        let all = node.vms.operations(&node.admin()).await.unwrap();
        let is_over = |operation: &Operation| operation.state != OpState::Running;
        all.iter().all(is_over).then_some(all)
    })
    .await
}

#[test]
fn a_backup_survives_a_crash_at_any_point() {
    let kills = killed_everywhere(
        world,
        async |world, node| a_vm(world, node).await,
        async |node, vm| begin(node, vm, stop()).await.unwrap(),
        async |world, node, vm| {
            no_operation_runs(node).await;
            node.settled(vm, VmPhase::Running).await;
            // Whatever became of it, what is listed can be restored, and the next one works.
            let backup = back_up(node, vm).await;
            for listed in backups(node).await {
                assert_eq!(listed.problem, None);
            }
            let unfinished = files(&vault(world));
            let unfinished = unfinished.iter().filter(|path| path.contains("/.new-"));
            assert_eq!(unfinished.count(), 0);
            let created = restore_beside(node, backup, "web-old", |_| {}).await;
            let copy = restored(node, created.unwrap()).await;
            assert_eq!(marks(world, node, id(&copy)).await, [1, 2]);
        },
    );
    assert!(kills > 3, "{kills}");
}

fn files(directory: &std::path::Path) -> Vec<String> {
    let mut found = Vec::new();
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path));
        }
        found.push(path.display().to_string());
    }
    found
}

/// The key was only in the memory of the process that is gone.
#[test]
fn a_restore_beside_leaves_the_whole_vm_or_none() {
    let kills = killed_everywhere(
        world,
        async |world, node| {
            let vm = a_vm(world, node).await;
            back_up(node, vm).await;
            vm
        },
        async |node, _| {
            let backup = backups(node).await[0].id;
            let created = restore_beside(node, backup, "web-old", |_| {}).await;
            created.unwrap().operation
        },
        async |world, node, vm| {
            no_operation_runs(node).await;
            let all = node.vms.list(&node.admin()).await.unwrap();
            let copy = all.iter().map(id).find(|copy| *copy != vm);
            if let Some(copy) = copy {
                assert_eq!(marks(world, node, copy).await, [1, 2]);
                node.power(copy, PowerVerb::Start).await;
                let permit = node.on("vm.delete", copy).await;
                let delete = node.vms.delete(&permit, Default::default()).await;
                node.finished(&delete.unwrap()).await;
            }
            let backup = backups(node).await[0].id;
            let created = restore_beside(node, backup, "web-old", |_| {}).await;
            let copy = restored(node, created.unwrap()).await;
            assert_eq!(marks(world, node, id(&copy)).await, [1, 2]);
        },
    );
    assert!(kills > 3, "{kills}");
}

#[test]
fn a_restore_over_a_vm_happens_as_a_whole_or_not_at_all() {
    let kills = killed_everywhere(
        world,
        async |world, node| {
            let vm = a_vm(world, node).await;
            back_up(node, vm).await;
            node.power(vm, PowerVerb::Stop).await;
            mark(world, node, vm, 50).await;
            vm
        },
        async |node, vm| {
            let backup = backups(node).await[0].id;
            restore_over(node, vm, backup).await.unwrap()
        },
        async |world, node, vm| {
            let operations = no_operation_runs(node).await;
            let restore = operations
                .iter()
                .find(|operation| operation.kind == OpKind::Restore)
                .unwrap();
            let (now, kept) = (marks(world, node, vm).await, kept(node).await);
            if restore.state == OpState::Succeeded {
                assert_eq!((now, kept.len()), (vec![1, 2], 2));
            } else {
                assert_eq!((now, kept.len()), (vec![50, 51], 0));
            }
            node.power(vm, PowerVerb::Start).await;
            node.power(vm, PowerVerb::Stop).await;
            let backup = backups(node).await[0].id;
            let operation = restore_over(node, vm, backup).await.unwrap();
            assert_eq!(node.finished(&operation).await.error, None);
            assert_eq!(marks(world, node, vm).await, [1, 2]);
        },
    );
    assert!(kills > 3, "{kills}");
}
