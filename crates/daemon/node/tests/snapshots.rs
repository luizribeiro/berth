#![allow(clippy::unwrap_used)]

mod common;

use std::{
    fs::{File, OpenOptions},
    os::unix::fs::FileExt,
    path::PathBuf,
};

use common::{Node, World, id, killed_everywhere, name};
use roost_api::{Operation, Problem, ProblemCode, SnapshotVm, VmSnapshots};
use roost_auth::{Permit, Privilege, Target};
use roost_host::HostEffects;
use roost_privd_proto::{
    CoreRequest, HostRefusal, HostRequest, PoolId, RefusalKind, StorageRequest, VolumeOp,
};
use roost_service::{DeleteOptions, PowerOptions, PowerVerb, WriteOptions};
use roost_spec::VmPhase;
use roost_types::{GiB, Name, VmId};
use serde_json::{Value, json};

const CREATE: &str = "vm.snapshot.create";
const RESTORE: &str = "vm.snapshot.restore";
const DELETE: &str = "vm.snapshot.delete";

async fn machine(world: &World, node: &Node) -> VmId {
    world
        .storage
        .add_pool(Name::default_storage().as_str())
        .await;
    id(&node
        .create(
            "web",
            json!({
                "runStrategy":"manual",
                "disks":{"data":{"source":"blank","size":1}},
            }),
        )
        .await)
}

fn request() -> SnapshotVm {
    SnapshotVm {
        name: name("before"),
    }
}

async fn snapshot_permit(node: &Node, vm: VmId, action: &str) -> Permit {
    let target = node.on(action, vm).await.target().clone();
    let fleet = node.deps.late.fleet().unwrap();
    let roster = fleet.roster();
    let context = roster.auth(node.me(), node.deps.clock.now());
    let mut uses = vec![(Privilege::VmCredentials, target.clone())];
    if action == RESTORE {
        uses.push((Privilege::VmPower, target.clone()));
        uses.push((Privilege::VmConfigure, target.clone()));
    }
    if action != DELETE {
        uses.push((
            Privilege::StorageUse,
            Target::storage(Name::default_storage(), node.me(), &fleet.node_facts()),
        ));
    }
    node.permit_for(&context, &node.admin(), action, &target, &uses, None)
}

async fn begin(node: &Node, vm: VmId, action: &str) -> Result<Operation, Problem> {
    let permit = snapshot_permit(node, vm, action).await;
    let seen = node.vm(vm).await.metadata.resource_version;
    node.vms.snapshot(&permit, request(), &seen).await
}

async fn perform(node: &Node, vm: VmId, action: &str) {
    let op = begin(node, vm, action).await.unwrap();
    assert_eq!(node.finished(&op).await.error, None);
}

async fn list(node: &Node, vm: VmId) -> VmSnapshots {
    let permit = node.on("vm.snapshot.list", vm).await;
    node.vms.snapshots(&permit).await.unwrap()
}

fn paths(world: &World, definition: &Value) -> [PathBuf; 2] {
    let pool = PoolId(Name::default_storage());
    [&definition["disks"]["data"]["volume"], &definition["nvram"]].map(|id| {
        world
            .host
            .paths()
            .volume(&pool, &serde_json::from_value(id.clone()).unwrap())
    })
}

fn write(world: &World, definition: &Value, data: &[u8]) {
    for path in paths(world, definition) {
        OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .write_all_at(data, 0)
            .unwrap();
    }
}

fn check(world: &World, definition: &Value, expected: &[u8]) {
    for path in paths(world, definition) {
        let mut bytes = vec![0; expected.len()];
        File::open(path)
            .unwrap()
            .read_exact_at(&mut bytes, 0)
            .unwrap();
        assert_eq!(bytes, expected);
    }
}

#[tokio::test]
async fn restoring_preserves_identity_and_takes_fresh_copies_of_disks_and_efi() {
    let world = World::new();
    let node = world.boot().await;
    let vm = machine(&world, &node).await;
    let first = node.definition(vm).await;
    let files = world.leftovers().len();
    write(&world, &first, b"before");
    perform(&node, vm, CREATE).await;
    let held = list(&node, vm).await;
    assert_eq!(held.vm, vm);
    assert_eq!(held.snapshots.len(), 1);
    assert!(held.snapshots[0].ready);
    assert_eq!(held.snapshots[0].size, GiB(1));
    assert!(begin(&node, vm, CREATE).await.is_err());
    let delete = node.on("vm.delete", vm).await;
    assert!(
        node.vms
            .delete(&delete, DeleteOptions::default())
            .await
            .is_err()
    );
    let other = id(&node
        .create(
            "elsewhere",
            json!({"runStrategy":"manual","disks":{"data":{"source":"blank","size":1}}}),
        )
        .await);
    assert!(list(&node, other).await.snapshots.is_empty());
    assert_eq!(
        begin(&node, other, RESTORE).await.unwrap_err().code,
        ProblemCode::NotFound
    );
    let delete = node.on("vm.delete", other).await;
    let op = node
        .vms
        .delete(&delete, DeleteOptions::default())
        .await
        .unwrap();
    assert_eq!(node.finished(&op).await.error, None);
    let mut current = first.clone();
    for _ in 0..2 {
        write(&world, &current, b"newest");
        perform(&node, vm, RESTORE).await;
        let after = node.definition(vm).await;
        check(&world, &after, b"before");
        assert_ne!(current["nvram"], after["nvram"]);
        assert_ne!(current["identity"]["vmgenid"], after["identity"]["vmgenid"]);
        for key in ["smbios_uuid", "macs", "disk_serials", "ports"] {
            assert_eq!(first["identity"][key], after["identity"][key]);
        }
        assert_eq!(after["spec"], first["spec"]);
        assert_eq!(after["has"], first["has"]);
        current = after;
    }
    perform(&node, vm, DELETE).await;
    assert_eq!(world.leftovers().len(), files);
    assert!(list(&node, vm).await.snapshots.is_empty());
    node.power(vm, PowerVerb::Start).await;
    assert!(begin(&node, vm, CREATE).await.is_err());
}

#[tokio::test]
async fn an_ephemeral_vm_has_no_snapshots() {
    let world = World::new();
    let node = world.boot().await;
    let vm = machine(&world, &node).await;
    let options = WriteOptions::default;
    let end = json!({ "deleteAfterSeconds": 3600, "protected": false });
    node.patch(vm, end.clone(), options()).await.unwrap();
    let refused = begin(&node, vm, CREATE).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Conflict);
    assert!(refused.detail.contains("--keep"), "{refused:?}");

    let stays = json!({ "persistent": true });
    node.patch(vm, stays, options()).await.unwrap();
    perform(&node, vm, CREATE).await;
    let refused = node.patch(vm, end, options()).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Conflict);
    assert!(refused.detail.contains("ephemeral"), "{refused:?}");
    perform(&node, vm, DELETE).await;
}

#[tokio::test]
async fn snapshot_capture_requires_version_and_credentials_and_excludes_concurrent_start() {
    let world = World::new();
    let node = world.boot().await;
    let vm = machine(&world, &node).await;
    let seen = node.vm(vm).await.metadata.resource_version;
    let no_credentials = node.on(CREATE, vm).await;
    assert!(
        node.vms
            .snapshot(&no_credentials, request(), &seen)
            .await
            .is_err()
    );
    let no_storage = node.on_credentials(CREATE, vm).await;
    assert!(
        node.vms
            .snapshot(&no_storage, request(), &seen)
            .await
            .is_err()
    );
    let create = snapshot_permit(&node, vm, CREATE).await;
    assert_eq!(
        node.vms
            .snapshot(&create, request(), "0")
            .await
            .unwrap_err()
            .code,
        ProblemCode::PreconditionFailed
    );
    let copy = world.host.hold_next(|req| {
        matches!(
            req,
            HostRequest::Storage(StorageRequest::Volume(VolumeOp::Copy { .. }))
        )
    });
    let op = node.vms.snapshot(&create, request(), &seen).await.unwrap();
    copy.reached.notified().await;
    assert!(!list(&node, vm).await.snapshots[0].ready);
    let outside = CoreRequest::Unit {
        vm,
        verb: roost_privd_proto::UnitVerb::Start,
    };
    assert_eq!(
        world.host.fake.call(outside.into()).await.unwrap_err().kind,
        RefusalKind::Busy
    );
    let start = node.on("vm.start", vm).await;
    assert!(
        node.vms
            .power(&start, PowerVerb::Start, PowerOptions::default())
            .await
            .is_err()
    );
    copy.open.notify_one();
    assert_eq!(node.finished(&op).await.error, None);
    let restore = node.on_credentials(RESTORE, vm).await;
    let latest = list(&node, vm).await.resource_version;
    assert!(
        node.vms
            .snapshot(&restore, request(), &latest)
            .await
            .is_err()
    );
    assert!(node.vms.snapshot(&create, request(), &seen).await.is_err());
}

#[tokio::test]
async fn a_refusal_before_publication_leaves_the_active_launch_and_snapshot_unchanged() {
    let world = World::new();
    let node = world.boot().await;
    let vm = machine(&world, &node).await;
    let before = node.definition(vm).await;
    write(&world, &before, b"past");
    perform(&node, vm, CREATE).await;
    let files = world.leftovers().len();
    write(&world, &before, b"live");
    world.host.fake.refuse_next(
        |req| matches!(req, HostRequest::Core(CoreRequest::Apply { .. })),
        HostRefusal::new(RefusalKind::NoSpace, "no space"),
    );
    let operation = begin(&node, vm, RESTORE).await.unwrap();
    assert!(node.finished(&operation).await.error.is_some());
    assert_eq!(before, node.definition(vm).await);
    check(&world, &before, b"live");
    assert!(list(&node, vm).await.snapshots[0].ready);
    assert_eq!(world.leftovers().len(), files);
    world
        .host
        .fail_after_publish
        .store(true, std::sync::atomic::Ordering::Relaxed);
    perform(&node, vm, RESTORE).await;
    check(&world, &node.definition(vm).await, b"past");
}

#[test]
fn snapshot_restoration_replays_after_interruptions_at_every_write() {
    let count = killed_everywhere(
        World::new,
        async |world, node| {
            let vm = machine(world, node).await;
            write(world, &node.definition(vm).await, b"past");
            perform(node, vm, CREATE).await;
            write(world, &node.definition(vm).await, b"live");
            vm
        },
        async |node, vm| begin(node, vm, RESTORE).await.unwrap(),
        async |world, node, vm| {
            node.settled(vm, VmPhase::Stopped).await;
            check(world, &node.definition(vm).await, b"past");
            assert!(list(node, vm).await.snapshots[0].ready);
            node.power(vm, PowerVerb::Start).await;
        },
    );
    assert!(count >= 5, "{count}");
}

#[tokio::test]
async fn partial_snapshot_deletion_is_unusable_and_can_be_retried() {
    let world = World::new();
    let node = world.boot().await;
    let vm = machine(&world, &node).await;
    let files = world.leftovers().len();
    perform(&node, vm, CREATE).await;
    let first = std::sync::atomic::AtomicBool::new(true);
    world.host.fake.refuse_next(
        move |req| {
            matches!(
                req,
                HostRequest::Storage(StorageRequest::Volume(VolumeOp::Remove { .. }))
            ) && !first.swap(false, std::sync::atomic::Ordering::Relaxed)
        },
        HostRefusal::new(RefusalKind::NoSpace, "no space"),
    );
    let op = begin(&node, vm, DELETE).await.unwrap();
    assert!(node.finished(&op).await.error.is_some());
    assert!(!list(&node, vm).await.snapshots[0].ready);
    assert!(begin(&node, vm, RESTORE).await.is_err());
    perform(&node, vm, DELETE).await;
    assert_eq!(world.leftovers().len(), files);
    assert!(list(&node, vm).await.snapshots.is_empty());
}

#[tokio::test]
async fn a_snapshot_can_be_deleted_after_its_pool_lost_the_capability() {
    let world = World::new();
    let node = world.boot().await;
    let vm = machine(&world, &node).await;
    let files = world.leftovers().len();
    perform(&node, vm, CREATE).await;
    world.storage.lose_capabilities();
    for action in [CREATE, RESTORE] {
        let refused = begin(&node, vm, action).await.unwrap_err();
        assert_eq!(refused.code, ProblemCode::Unsupported, "{action}");
    }
    perform(&node, vm, DELETE).await;
    assert_eq!(world.leftovers().len(), files);
    assert!(list(&node, vm).await.snapshots.is_empty());
}

#[tokio::test]
async fn a_snapshot_keeps_the_original_overlay_backing_and_size() {
    let world = World::new();
    let node = world.boot().await;
    world
        .storage
        .add_pool(Name::default_storage().as_str())
        .await;
    let digest = world.storage.add_image("debian", 1);
    let created = node
        .begin(
            node.new_id(),
            json!({
                "name":"overlay","pins":{"debian":digest},
                "spec":{"runStrategy":"manual","disks":{"root":{"source":{"image":"debian"}}}}
            }),
        )
        .await;
    assert_eq!(node.finished(&created.operation).await.error, None);
    let vm = id(&created.vm);
    let first = node.definition(vm).await;
    perform(&node, vm, CREATE).await;
    perform(&node, vm, RESTORE).await;
    let after = node.definition(vm).await;
    let disk = &after["disks"]["root"];
    assert!(!disk["base"].is_null());
    assert_eq!(first["disks"]["root"]["base"], disk["base"]);
    assert_eq!(first["disks"]["root"]["size"], disk["size"]);
    assert_ne!(first["disks"]["root"]["volume"], disk["volume"]);
    node.power(vm, PowerVerb::Start).await;
}

#[tokio::test]
async fn a_snapshot_uses_project_quota_and_cannot_reverse_disk_growth() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let vm = machine(&world, &node).await;
    let limit = |size| {
        let rule = json!({"limits":{"perNode":{"diskGib":size}}});
        fleet.put(
            "fleet",
            &roost_auth::PolicySpec::Settings(serde_json::from_value(rule).unwrap()),
        );
    };
    limit(1);
    assert_eq!(
        begin(&node, vm, CREATE).await.unwrap_err().code,
        ProblemCode::NoCapacity
    );
    assert!(list(&node, vm).await.snapshots.is_empty());
    limit(2);
    perform(&node, vm, CREATE).await;
    let grow = json!({"disks":{"data":{"size":2}}});
    assert_eq!(
        node.patch(vm, grow.clone(), Default::default())
            .await
            .unwrap_err()
            .code,
        ProblemCode::NoCapacity
    );
    limit(3);
    node.patch(vm, grow.clone(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        begin(&node, vm, RESTORE).await.unwrap_err().code,
        ProblemCode::Conflict
    );
    perform(&node, vm, DELETE).await;
    node.patch(vm, json!({"disks":{"data":{"size":3}}}), Default::default())
        .await
        .unwrap();
}

#[test]
fn snapshot_creation_replays_copy_and_detach_at_every_write() {
    let count = killed_everywhere(
        World::new,
        async |world, node| {
            let vm = machine(world, node).await;
            write(world, &node.definition(vm).await, b"past");
            vm
        },
        async |node, vm| begin(node, vm, CREATE).await.unwrap(),
        async |world, node, vm| {
            node.settled(vm, VmPhase::Stopped).await;
            assert!(list(node, vm).await.snapshots[0].ready);
            write(world, &node.definition(vm).await, b"live");
            perform(node, vm, RESTORE).await;
            check(world, &node.definition(vm).await, b"past");
        },
    );
    assert!(count >= 4, "{count}");
}
