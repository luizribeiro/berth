//! What the node does when nobody asks: after a crash, when a VM ends, and when its time is up.
#![allow(clippy::unwrap_used)]

mod common;

use berth_api::{DesiredPower, OpKind, OpState, Operation, PatchVm};
use berth_fleet_core::ReserveReply;
use berth_privd_proto::{CoreRequest, HostRefusal, HostRequest, RefusalKind};
use berth_service::{DeleteOptions, PowerOptions, PowerVerb, WriteOptions};
use berth_spec::VmPhase;
use berth_types::{OperationId, VmId};
use serde_json::{Value, json};

use common::{Cut, Node, World, berthd, create, id};

/// Kills berthd before and after every call that `act` makes, and starts it again. Returns how
/// often.
fn killed_everywhere(
    prepare: impl AsyncFn(&World, &Node) -> VmId,
    act: impl AsyncFn(&Node, VmId) -> Operation,
    check: impl AsyncFn(&World, &Node, VmId),
) -> usize {
    for calls_before in 0.. {
        for works in [false, true] {
            let world = World::new();
            let vm = berthd(async {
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
            berthd(async { check(&world, &world.boot().await, vm).await });
        }
    }
    unreachable!()
}

fn spec() -> Value {
    json!({
        "disks": { "data": { "source": "blank", "size": 1 } },
        "nics": { "lan": { "forwards": { "ssh": { "guestPort": 22 } } } },
        "cloudInit": { "hostname": "web" },
    })
}

async fn delete(node: &Node, vm: VmId) -> Operation {
    let permit = node.on("vm.delete", vm).await;
    let delete = node.vms.delete(&permit, DeleteOptions::default());
    delete.await.unwrap()
}

async fn begin_power(node: &Node, vm: VmId, verb: PowerVerb) -> Operation {
    let permit = node.on(verb.op(), vm).await;
    let power = node.vms.power(&permit, verb, PowerOptions::default());
    power.await.unwrap()
}

/// Every operation ended well, and deleting the VM leaves nothing.
async fn all_is_well(world: &World, node: &Node, vm: VmId) {
    node.settled(vm, VmPhase::Running).await;
    for operation in node.vms.operations(&node.admin()).await.unwrap() {
        assert_eq!(operation.state, OpState::Succeeded, "{operation:?}");
    }
    let operation = delete(node, vm).await;
    assert_eq!(node.finished(&operation).await.error, None);
    assert_eq!(world.leftovers(), Vec::<String>::new());
}

#[test]
fn a_create_survives_a_crash_at_any_point() {
    let body = create("web", spec());
    let kills = killed_everywhere(
        async |_, node| node.new_id(),
        async |node, vm| node.begin(vm, body.clone()).await.operation,
        async |world, node, vm| {
            // The client saw no answer, so it asks again.
            let again = node.reserve(vm, &body).await.unwrap();
            assert!(matches!(again, ReserveReply::Existing(_)), "{again:?}");
            all_is_well(world, node, vm).await;
        },
    );
    assert!(kills > 5, "{kills}");
}

#[test]
fn a_restart_with_new_hardware_survives_a_crash_at_any_point() {
    let kills = killed_everywhere(
        async |world, node| {
            world.storage.add_volume("photos", 1).await;
            let mut spec = spec();
            spec["disks"]["photos"] = json!({ "source": { "volume": "photos" } });
            let vm = id(&node.create("web", spec).await);
            let patch = json!({ "disks": { "photos": null } });
            let patched = node.patch(vm, patch, WriteOptions::default());
            patched.await.unwrap();
            vm
        },
        async |node, vm| begin_power(node, vm, PowerVerb::Restart).await,
        async |world, node, vm| {
            let vm = node.settled(vm, VmPhase::Running).await;
            assert_eq!(vm.status.pending_restart, Vec::<String>::new());
            let photos = json!({ "disks": { "photos": { "source": { "volume": "photos" } } } });
            let other = node.create("other", photos).await;
            let operation = delete(node, id(&other)).await;
            node.finished(&operation).await;
            let operation = delete(node, id(&vm)).await;
            assert_eq!(node.finished(&operation).await.error, None);
            assert_eq!(world.leftovers().len(), 2, "only the volume and its record");
        },
    );
    assert!(kills > 4, "{kills}");
}

#[test]
fn a_start_survives_a_crash_at_any_point() {
    let kills = killed_everywhere(
        async |_, node| {
            let mut spec = spec();
            spec["runStrategy"] = json!("manual");
            id(&node.create("web", spec).await)
        },
        async |node, vm| begin_power(node, vm, PowerVerb::Start).await,
        all_is_well,
    );
    assert!(kills > 1, "{kills}");
}

#[test]
fn a_stop_survives_a_crash_at_any_point() {
    let kills = killed_everywhere(
        async |_, node| id(&node.create("web", spec()).await),
        async |node, vm| begin_power(node, vm, PowerVerb::Stop).await,
        async |world, node, vm| {
            let stopped = node.settled(vm, VmPhase::Stopped).await;
            assert_eq!(stopped.status.desired_power, DesiredPower::Stopped);
            node.power(vm, PowerVerb::Start).await;
            all_is_well(world, node, vm).await;
        },
    );
    assert!(kills > 0, "{kills}");
}

#[test]
fn a_change_survives_a_crash_at_any_point() {
    let kills = killed_everywhere(
        async |_, node| id(&node.create("web", spec()).await),
        async |node, vm| {
            let patch = PatchVm {
                labels: None,
                spec: Some(json!({
                    "memory": { "mib": 512 },
                    "disks": { "more": { "source": "blank", "size": 1 } },
                })),
            };
            let (vms, permit) = (node.vms.clone(), node.on("vm.patch", vm).await);
            // It waits for its operation, which may never end.
            tokio::spawn(async move {
                let _ = vms.patch(&permit, patch, WriteOptions::default()).await;
            });
            node.eventually("the change begins", async || {
                let all = node.vms.operations(&node.admin()).await.unwrap();
                (all.into_iter()).find(|operation| operation.kind == OpKind::Reconfigure)
            })
            .await
        },
        async |world, node, vm| {
            let changed = node.settled(vm, VmPhase::Running).await;
            assert_eq!(changed.status.pending_restart, ["disks.more", "memory.mib"]);
            let restarted = node.power(vm, PowerVerb::Restart).await;
            assert_eq!(restarted.status.pending_restart, Vec::<String>::new());
            all_is_well(world, node, vm).await;
        },
    );
    assert!(kills > 1, "{kills}");
}

#[test]
fn a_delete_survives_a_crash_at_any_point() {
    let kills = killed_everywhere(
        async |_, node| id(&node.create("web", spec()).await),
        delete,
        async |world, node, vm| {
            node.eventually("the VM is gone", async || {
                let all = node.vms.list(&node.admin()).await.unwrap();
                all.is_empty().then_some(())
            })
            .await;
            assert_eq!(world.leftovers(), Vec::<String>::new());
            node.eventually("its grants know", async || {
                let released = world.workload.released.lock().unwrap();
                released.contains(&vm).then_some(())
            })
            .await;
        },
    );
    assert!(kills > 3, "{kills}");
}

#[test]
fn a_vm_outlives_berthd() {
    let world = World::new();
    let before = berthd(async { world.boot().await.create("web", spec()).await });
    let after = berthd(async {
        let node = world.boot().await;
        let vm = node.vm(id(&before)).await;
        // Its port is still its own.
        let other = node.create("other", spec()).await;
        assert_ne!(other.status.forwards[0].host, vm.status.forwards[0].host);
        vm
    });
    assert_eq!(after.status, before.status);
    assert_eq!(world.host.starts(), 2);
}

#[tokio::test]
async fn an_operation_ends_even_if_nobody_can_tell_why_the_vm_stopped() {
    let world = World::new();
    let node = world.boot().await;
    let vm = node.create("web", json!({})).await;
    world.host.fake.refuse_next(
        |request| matches!(request, HostRequest::Core(CoreRequest::ExitRecord { .. })),
        HostRefusal::new(RefusalKind::Io, "the disk is broken"),
    );
    let after = node.power(id(&vm), PowerVerb::Restart).await;
    assert_ne!(after.status.incarnation, vm.status.incarnation);
    assert_eq!(after.status.lock, None);
}

/// Leaves a VM with an operation that nobody drives, as if its end could not be written down.
async fn strand(node: &Node, vm: VmId) -> OperationId {
    let start = begin_power(node, vm, PowerVerb::Start).await;
    node.finished(&start).await;
    let unfinished = |row: &mut Value| {
        row["journal"] = json!([]);
        row["operation"]["state"] = json!("running");
        row["operation"]["steps"] = json!([]);
        row["operation"]["finishedAt"] = json!(null);
    };
    let stranded = node.repeat(start.id, 1, unfinished).await[0];
    let lock = json!({ "operation": stranded, "since": 1, "reason": "start" });
    node.rewrite(vm, move |row| row["lock"] = lock).await;
    stranded
}

#[tokio::test]
async fn an_operation_that_nobody_drives_is_picked_up() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    let stranded = strand(&node, vm).await;
    node.settled(vm, VmPhase::Running).await;
    let all = node.vms.operations(&node.admin()).await.unwrap();
    let ended = all.iter().find(|operation| operation.id == stranded);
    assert_eq!(ended.unwrap().state, OpState::Succeeded);
}
