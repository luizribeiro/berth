//! Backups of VMs. The disks are files with real content, and everything between them and the store is
//! what a node runs.
#![allow(clippy::unwrap_used)]

mod common;

use std::{
    fs::{self, File},
    os::unix::fs::FileExt,
    path::PathBuf,
    sync::{LazyLock, atomic::Ordering},
    time::Duration,
};

use berth_age::Key;
use berth_api::{
    Backup, BackupKeySpec, BackupVm, DesiredPower, OpKind, OpState, Operation, Problem,
    ProblemCode, PutRequest,
};
use berth_auth::{Privilege, Target};
use berth_host::HostEffects as _;
use berth_privd_proto::{CoreRequest, HostRequest, PoolId};
use berth_service::{PowerOptions, PowerVerb, WriteOptions};
use berth_spec::VmPhase;
use berth_types::{BackupId, BackupRoot, GiB, HowTaken, Labels, Name, VmId, VolumeId};
use serde_json::{Value, json};

use common::{Node, World, berthd, id, killed_everywhere, name};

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

/// Puts a mark on each disk of a VM, at its first and its last byte.
async fn mark(world: &World, node: &Node, vm: VmId, mark: u8) {
    for (n, volume) in (0..).zip(node.volumes(vm).await.into_values()) {
        for at in [0, LAST] {
            disk(world, volume).write_all_at(&[mark + n], at).unwrap();
        }
    }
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

#[test]
fn a_vm_that_runs_is_backed_up_while_it_is_down() {
    let world = world();
    berthd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        let before = node.vm(vm).await;
        let refused = begin(&node, vm, BackupVm::default()).await.unwrap_err();
        assert_eq!(refused.code, ProblemCode::Conflict);
        assert!(refused.hint.unwrap().contains("--stop"));
        assert_eq!(node.vm(vm).await, before);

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
    berthd(async {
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
    berthd(async {
        let node = world.boot().await;
        let vm = a_vm(&world, &node).await;
        cut_power(&node, vm).await;
        let backup = back_up(&node, vm).await;
        let listed = backups(&node).await;
        assert_eq!((listed[0].id, listed[0].how), (backup, HowTaken::PowerCut));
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
    berthd(async {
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

/// The guest is worth more than its backup.
#[test]
fn a_vm_runs_again_after_a_backup_that_failed() {
    let world = world();
    berthd(async {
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
    berthd(async {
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
    berthd(async {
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
            // Whatever became of it, what is listed is whole, and the next one works.
            back_up(node, vm).await;
            for listed in backups(node).await {
                assert_eq!(listed.problem, None);
            }
            let unfinished = files(&vault(world));
            let unfinished = unfinished.iter().filter(|path| path.contains("/.new-"));
            assert_eq!(unfinished.count(), 0);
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
