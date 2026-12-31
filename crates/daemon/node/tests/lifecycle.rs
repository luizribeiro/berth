//! What happens to a VM between its create and its end.
#![allow(clippy::unwrap_used)]

mod common;

use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddr, TcpListener},
    sync::atomic::Ordering,
    time::Duration,
};

use roost_api::{
    Applied, CloneVm, DesiredPower, DiskStatus, EventAction, EventQuery, LocateRequest,
    NodeSettings, OpKind, OpState, Operation, PatchVm, Problem, ProblemCode, PutVm, StopReason, Vm,
    VmLog,
};
use roost_auth::{ChannelPrincipal, Permit, PolicySpec, Principal, Privilege, Target, WorkloadId};
use roost_fleet_core::{RefusalClass, ReserveReply, ReserveRequest};
use roost_host::HostEffects as _;
use roost_hostfx::{Ring, UnitKind, UnitManager as _, find_volume};
use roost_privd_proto::{
    ActiveState, CoreRequest, HostRefusal, HostRequest, LaunchResourceKind, RefusalKind,
    RenderedLaunch, StorageRequest, UnitVerb, VolumeFormat, VolumeOp,
};
use roost_service::{
    Clock as _, DeleteOptions, Growth, PowerOptions, PowerVerb, StorageService as _, StreamRequest,
    WriteOptions,
};
use roost_spec::{CompleteSpec, VmPhase, VmSpec, merge, spec_hash};
use roost_types::{
    Blake3, Bytes64, DeviceSlot, GiB, Incarnation, Labels, Manager, MiB, Millis, NodeId,
    UnixMillis, VmId, VmRef, VolumeId,
};
use serde_json::{Value, json};

use common::{Node, World, apart_from_idle, create, id, is_look, name, roostd};

impl Node {
    async fn delete(&self, vm: VmId) {
        let permit = self.on("vm.delete", vm).await;
        let operation = self.vms.delete(&permit, DeleteOptions::default()).await;
        let operation = self.finished(&operation.unwrap()).await;
        assert_eq!(operation.error, None);
    }

    async fn try_clone(&self, vm: VmId, clone: CloneVm) -> Result<Vm, Problem> {
        let permit = self.on_credentials("vm.clone", vm).await;
        let created = self.copy(&permit, vm, clone).await?;
        let operation = self.finished(&created.operation).await;
        assert_eq!(operation.error, None);
        Ok(self.vm(id(&created.vm)).await)
    }

    /// Whether nobody holds the host port, going by what the node promises.
    async fn is_free(&self, port: u16) -> bool {
        let body = create("probe", json!({ "nics": forward(json!(port)) }));
        let vm = self.new_id();
        match self.reserve(vm, &body).await.unwrap() {
            ReserveReply::Reserved(_) => true,
            ReserveReply::Refuse(_) => false,
            reply => panic!("{reply:?}"),
        }
    }
}

fn forward(port: Value) -> Value {
    json!({ "lan": { "forwards": { "ssh": { "guestPort": 22, "hostPort": port } } } })
}

fn applies(world: &World) -> usize {
    let requests = world.host.fake.requests();
    let applies = requests
        .iter()
        .filter(|request| matches!(request, HostRequest::Core(CoreRequest::Apply { .. })));
    applies.count()
}

fn asked_for_ends(world: &World) -> usize {
    let asked = world.host.fake.requests().into_iter();
    let ends = asked
        .filter(|request| matches!(request, HostRequest::Core(CoreRequest::ExitRecord { .. })));
    ends.count()
}

#[tokio::test]
async fn a_list_does_not_ask_again_why_a_vm_ended() {
    let world = World::new();
    let node = world.boot().await;
    let stopped = id(&node.create("stopped", json!({})).await);
    node.power(stopped, PowerVerb::Stop).await;
    let manual = json!({ "runStrategy": "manual" });
    let ended = id(&node.create("ended", manual.clone()).await);
    node.power(ended, PowerVerb::Start).await;
    world.host.fake.exit(&ended, 1).unwrap();
    node.create("new", manual).await;
    world.host.looked().await;

    let look = world.host.hold_a_look().await;
    let before = asked_for_ends(&world);
    let all = node.vms.list(&node.admin()).await.unwrap();
    assert_eq!(asked_for_ends(&world), before);
    let ends = all.iter().map(|vm| vm.status.last_stop.as_ref());
    let reasons: Vec<_> = ends.map(|end| end.map(|end| end.reason)).collect();
    let expected = [Some(StopReason::Requested), Some(StopReason::Crashed), None];
    assert_eq!(reasons, expected);
    look.open.notify_one();
}

/// The host does one thing after the other, and may be away for a moment.
#[tokio::test]
async fn whose_vms_they_are_is_known_without_the_host() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    let one = (node.vms.target(&VmRef::Id(vm), &name("default")).await).unwrap();
    assert!(one.incarnation.is_some());
    let look = world.host.hold_a_look().await;
    let before = world.host.fake.requests().len();
    let all = node.vms.targets().await.unwrap();
    assert_eq!(world.host.fake.requests().len(), before);
    let expected = Target {
        incarnation: None,
        ..one
    };
    assert_eq!(all.into_iter().collect::<Vec<_>>(), [(vm, expected)]);
    look.open.notify_one();
}

#[tokio::test]
async fn nobody_waits_for_the_host_to_see_a_vm_that_is_worked_on() {
    let world = World::new();
    let node = world.boot().await;
    let is_start = |request: &HostRequest| {
        let HostRequest::Core(CoreRequest::Unit { verb, .. }) = request else {
            return false;
        };
        *verb == UnitVerb::Start
    };
    let start = world.host.hold_next(is_start);
    let created = node.begin(node.new_id(), create("web", json!({}))).await;
    start.reached.notified().await;
    let all = node.vms.list(&node.admin()).await.unwrap();
    assert!(all[0].status.lock.is_some());
    assert_eq!(asked_for_ends(&world), 0);
    start.open.notify_one();
    assert_eq!(node.finished(&created.operation).await.error, None);
}

/// Between the decision and the change somebody else could have switched it off.
#[tokio::test]
async fn a_vm_gets_nesting_only_from_a_permit_that_includes_it() {
    let world = World::new();
    let node = world.boot().await;
    let web = id(&node.create("web", json!({})).await);
    let nest = async |also: &[Privilege], nested: bool| {
        let permit = node.on_with("vm.patch", web, also).await;
        let patch = PatchVm {
            switch_backend: None,
            labels: None,
            spec: Some(json!({ "cpu": { "nested": nested } })),
        };
        let changed = node.vms.patch(&permit, patch, WriteOptions::default());
        let changed = changed.await.map_err(|problem| problem.code)?;
        Ok((changed.changed, changed.object.status.pending_restart))
    };
    assert_eq!(nest(&[], true).await, Err(ProblemCode::Forbidden));
    let pending = vec!["cpu.nested".to_owned()];
    let right = [Privilege::VmNest];
    assert_eq!(nest(&right, true).await, Ok((true, pending)));
    assert_eq!(nest(&[], true).await.map(|(changed, _)| changed), Ok(false));
    // It never ran with it.
    assert_eq!(nest(&[], false).await, Ok((true, vec![])));
    assert_eq!(nest(&[], true).await, Err(ProblemCode::Forbidden));
}

/// Between the decision and this, a limit or a default could have been taken back that made such VMs
/// ephemeral.
#[tokio::test]
async fn a_new_vm_is_persistent_only_from_a_permit_that_includes_it() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let ask_for = async |manager: Option<&str>, called: &str, spec: Value| {
        let vm = node.new_id();
        let body = create(called, spec).to_string().into_bytes();
        let who = ChannelPrincipal::LocalAdmin {
            uid: 0,
            manifest: None,
        };
        let request = ReserveRequest {
            vm,
            evidence: node.evidence(who, &body, "/v1/vms"),
            create: Bytes64(body),
            manager: manager.map(|manager| name(manager).into()),
        };
        let target = Target::new_vm(name("default"), node.me());
        let permit = node.permit("vm.create", &target);
        node.admission.reserve(&permit, request).await.unwrap()
    };
    let ask = async |called: &str, spec: Value| ask_for(None, called, spec).await;
    // As an error, it would look like something that went wrong on the node.
    let ReserveReply::Refuse(refusal) = ask("web", json!({})).await else {
        panic!("nobody may keep this VM");
    };
    assert_eq!(refusal.class, RefusalClass::Policy);
    assert!(refusal.reason.contains("vm.persist"), "{}", refusal.reason);
    let ends = json!({ "deleteAfterSeconds": 3600 });
    let reply = ask("job", ends).await;
    assert!(matches!(reply, ReserveReply::Reserved(_)), "{reply:?}");

    let by_default = |persistent| {
        let settings = json!({ "defaults": { "persistent": persistent } });
        let settings = PolicySpec::Settings(serde_json::from_value(settings).unwrap());
        fleet.put("fleet", &settings);
    };
    by_default(false);
    let reply = ask("plain", json!({})).await;
    assert!(matches!(reply, ReserveReply::Reserved(_)), "{reply:?}");
    let reply = ask_for(Some("tofu"), "declared", json!({})).await;
    assert!(matches!(reply, ReserveReply::Refuse(_)), "{reply:?}");
    by_default(true);
    let reply = ask("web", json!({})).await;
    assert!(matches!(reply, ReserveReply::Refuse(_)), "{reply:?}");
}

#[tokio::test]
async fn a_vm_reaches_its_host_only_from_a_permit_that_includes_it() {
    let world = World::new();
    let node = world.boot().await;
    let web = id(&node.create("web", json!({})).await);
    let open = async |also: &[Privilege], reach: &str| {
        let permit = node.on_with("vm.patch", web, also).await;
        let patch = PatchVm {
            switch_backend: None,
            labels: None,
            spec: Some(json!({ "nics": { "lan": { "reach": reach } } })),
        };
        let changed = node.vms.patch(&permit, patch, WriteOptions::default());
        let changed = changed.await.map_err(|problem| problem.code)?;
        Ok((changed.changed, changed.object.status.pending_restart))
    };
    assert_eq!(open(&[], "all").await, Err(ProblemCode::Forbidden));
    let pending = vec!["nics.lan.reach".to_owned()];
    let right = [Privilege::NetworkExpose];
    assert_eq!(open(&right, "all").await, Ok((true, pending.clone())));
    assert_eq!(
        open(&[], "all").await.map(|(changed, _)| changed),
        Ok(false)
    );
    assert_eq!(open(&[], "internet").await, Ok((true, pending)));
    assert_eq!(open(&[], "all").await, Err(ProblemCode::Forbidden));
}

/// Whoever may only change a VM could otherwise have roost stop or delete it.
#[tokio::test]
async fn an_earlier_end_needs_the_right_to_end_the_vm_now() {
    let world = World::new();
    let node = world.boot().await;
    let spec = json!({ "onExpire": "delete", "ttlSeconds": 7200 });
    let short = id(&node.create("short", spec).await);
    let long = id(&node.create("long", json!({})).await);
    let change = async |vm, spec: &Value, also: &[Privilege]| {
        let permit = node.on_with("vm.patch", vm, also).await;
        let patch = PatchVm {
            switch_backend: None,
            labels: None,
            spec: Some(spec.clone()),
        };
        let changed = node.vms.patch(&permit, patch, WriteOptions::default());
        changed.await.map(drop).map_err(|problem| problem.code)
    };
    let denied = Err(ProblemCode::Forbidden);
    let to = |after: u64, end: &str| json!({ "ttlSeconds": after, "onExpire": end });
    for (vm, sooner, right, other) in [
        (
            long,
            to(7200, "stop"),
            Privilege::VmPower,
            Privilege::VmDelete,
        ),
        (
            long,
            to(3600, "stop"),
            Privilege::VmPower,
            Privilege::VmDelete,
        ),
        (
            long,
            to(7200, "delete"),
            Privilege::VmDelete,
            Privilege::VmPower,
        ),
        // An hour, because it does not say when.
        (
            short,
            json!({ "onExpire": "delete", "ttlSeconds": null }),
            Privilege::VmDelete,
            Privilege::VmPower,
        ),
        (
            short,
            json!({ "deleteAfterSeconds": 60 }),
            Privilege::VmDelete,
            Privilege::VmPower,
        ),
    ] {
        for also in [&[][..], &[other]] {
            assert_eq!(change(vm, &sooner, also).await, denied, "{sooner}");
        }
        assert_eq!(change(vm, &sooner, &[right]).await, Ok(()), "{sooner}");
    }
    // It stops sooner than it would have been deleted, and is persistent from now on.
    let stops = to(30, "stop");
    let both = [Privilege::VmPersist, Privilege::VmPower];
    for one in both {
        let also = [Privilege::VmDelete, one];
        assert_eq!(change(short, &stops, &also).await, denied, "{one}");
    }
    assert_eq!(change(short, &stops, &both).await, Ok(()));
    for later in [to(7200, "stop"), json!({ "ttlSeconds": null })] {
        assert_eq!(change(short, &later, &[]).await, Ok(()), "{later}");
    }
    // Nobody waits for the end of the other one any more.
    let stays = json!({ "persistent": true });
    for (also, expected) in [
        (&[][..], denied),
        (&[Privilege::VmPersist], Ok(())),
        (&[], Ok(())),
    ] {
        assert_eq!(change(long, &stays, also).await, expected, "{also:?}");
    }
}

#[tokio::test]
async fn a_protected_vm_is_deleted_only_after_a_second_decision() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({ "protected": null })).await);
    let delete = async |force| {
        let permit = node.on("vm.delete", vm).await;
        let mut options = DeleteOptions {
            power_off: true,
            ..DeleteOptions::default()
        };
        options.write.force = force;
        node.vms.delete(&permit, options).await
    };
    for force in [false, true] {
        let refused = delete(force).await.unwrap_err();
        assert_eq!(refused.code, ProblemCode::Conflict);
    }
    let off = json!({ "protected": false });
    let changed = node.patch(vm, off, WriteOptions::default()).await.unwrap();
    assert!(changed.object.status.pending_restart.is_empty());
    delete(false).await.unwrap();
}

#[tokio::test]
async fn to_remove_the_entry_of_a_vm_is_the_decision_unless_the_entry_protects_it() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({ "protected": null })).await);
    let nix = |of| WriteOptions {
        adopt: true,
        force: true,
        manager: Some(Manager::on(name("nix"), of)),
        ..WriteOptions::default()
    };
    // The converger writes the whole entry, and roost would have protected the VM anyway.
    let entry_of = async |of, spec| {
        let entry = PutVm {
            labels: Labels::default(),
            spec: serde_json::from_value(spec).unwrap(),
        };
        let permit = node.on("vm.put", vm).await;
        node.vms.put(&permit, entry, nix(of)).await.unwrap()
    };
    let entry = async |spec| entry_of(node.me(), spec).await;
    entry(json!({})).await;
    assert!(entry(json!({ "protected": true })).await.changed);
    assert!(!entry(json!({ "protected": true })).await.changed);
    let delete_from = async |of: NodeId, manifest: Option<&str>| {
        let by = Principal::LocalAdmin {
            node: node.me(),
            uid: 0,
            manifest: manifest.map(name),
        };
        let target = node.vms.target(&VmRef::Id(vm), &name("default")).await;
        let roster = node.deps.late.fleet().unwrap().roster();
        let context = roster.auth(node.me(), node.deps.clock.now());
        let target = target.unwrap();
        let permit = node.permit_for(&context, &by, "vm.delete", &target, &[], None);
        let options = DeleteOptions {
            write: nix(of),
            ..DeleteOptions::default()
        };
        node.vms.delete(&permit, options).await
    };
    let delete = async |manifest| delete_from(node.me(), manifest).await;
    let code = |result: Result<_, Problem>| result.map(drop).unwrap_err().code;
    assert_eq!(code(delete(Some("nix")).await), ProblemCode::Conflict);

    assert!(entry(json!({})).await.changed);
    // Anybody can say who manages the VM, but only the node itself says that a manifest asks.
    for by in [None, Some("other")] {
        assert_eq!(code(delete(by).await), ProblemCode::Conflict);
    }
    let elsewhere = NodeId::new([9; 16]);
    entry_of(elsewhere, json!({})).await;
    let refused = delete_from(elsewhere, Some("nix")).await;
    assert_eq!(code(refused), ProblemCode::Conflict);
    entry(json!({})).await;
    delete(Some("nix")).await.unwrap();
}

#[tokio::test]
async fn a_finished_operation_leaves_the_version_alone() {
    let world = World::new();
    let node = world.boot().await;
    let created = node.create("web", json!({})).await;
    world.host.looked().await;
    let later = node.vm(id(&created)).await;
    let version = |vm: &Vm| vm.metadata.resource_version.clone();
    assert_eq!(version(&later), version(&created));
}

#[tokio::test]
async fn a_running_vm_gets_new_hardware_at_its_next_start() {
    let world = World::new();
    let node = world.boot().await;
    let vm = node
        .create("web", json!({ "memory": { "mib": 256 } }))
        .await;
    let (vm, first) = (id(&vm), vm.status.incarnation);

    let change = json!({
        "memory": { "mib": 512 },
        "disks": { "data": { "source": "blank", "size": 1 } },
        "ttlSeconds": 1_000_000,
    });
    let changed = node
        .patch(vm, change.clone(), WriteOptions::default())
        .await;
    let Applied { changed, object } = changed.unwrap();
    assert!(changed);
    assert_eq!(object.status.pending_restart, ["disks.data", "memory.mib"]);
    assert_eq!(
        (
            object.metadata.generation.0,
            object.status.observed_generation.0
        ),
        (2, 1)
    );
    assert_eq!(object.status.incarnation, first, "nobody restarted the VM");
    assert!(object.status.expires_at.is_some());
    let again = node
        .patch(vm, change, WriteOptions::default())
        .await
        .unwrap();
    assert!(!again.changed);

    let back = json!({ "memory": { "mib": 256 }, "disks": null });
    let object = node
        .patch(vm, back, WriteOptions::default())
        .await
        .unwrap()
        .object;
    assert_eq!(object.status.pending_restart, Vec::<String>::new());

    let more = json!({ "memory": { "mib": 512 } });
    node.patch(vm, more, WriteOptions::default()).await.unwrap();
    let after = node.power(vm, PowerVerb::Restart).await;
    assert_ne!(after.status.incarnation, first);
    assert_eq!(after.status.pending_restart, Vec::<String>::new());
    assert_eq!(after.status.observed_generation, after.metadata.generation);

    node.delete(vm).await;
    assert_eq!(world.leftovers(), Vec::<String>::new());
}

#[tokio::test]
async fn what_the_guest_cannot_see_changes_at_once() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    let before = applies(&world);
    let change = json!({ "runStrategy": "manual", "ttlSeconds": 60 });
    let after = node
        .patch(vm, change, WriteOptions::default())
        .await
        .unwrap();
    assert_eq!(after.object.status.pending_restart, Vec::<String>::new());
    assert_eq!(after.object.metadata.generation.0, 2);
    assert_eq!(after.object.status.observed_generation.0, 2);
    assert_eq!(applies(&world), before);
}

/// The host must know it too, because it also stops VMs without roostd.
#[tokio::test]
async fn a_changed_stop_time_reaches_the_host_without_a_restart() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    let change = json!({ "stop": { "gracefulTimeoutSeconds": 600 } });
    let changed = node.patch(vm, change, WriteOptions::default()).await;
    let status = changed.unwrap().object.status;
    assert_eq!(status.pending_restart, Vec::<String>::new());
    let requests = world.host.fake.requests();
    let last = requests.iter().rev().find_map(|request| match request {
        HostRequest::Core(CoreRequest::Apply { launch, .. }) => Some(launch.stop.graceful),
        _ => None,
    });
    assert_eq!(last, Some(Millis(600_000)));
}

/// The weights that the host was told, the latest one last.
fn weights(world: &World) -> Vec<u16> {
    let requests = world.host.fake.requests().into_iter();
    let weights = requests.filter_map(|request| match request {
        HostRequest::Core(CoreRequest::Apply { launch, .. }) => Some(launch.limits.cpu_weight),
        _ => None,
    });
    weights.collect()
}

#[tokio::test]
async fn a_changed_weight_reaches_the_host_without_a_restart() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    let change = async |weight: Value| {
        let change = json!({ "cpu": { "weight": weight } });
        let changed = node.patch(vm, change, WriteOptions::default()).await;
        let changed = changed.unwrap().object;
        assert_eq!(changed.status.pending_restart, Vec::<String>::new());
        assert_eq!(changed.status.conditions, []);
        changed.spec.cpu.weight
    };
    assert_eq!(change(json!(400)).await, Some(400));
    assert_eq!(change(json!(50)).await, Some(50));
    assert_eq!(change(Value::Null).await, Some(100));
    assert_eq!(weights(&world), [100, 400, 50, 100]);
}

#[tokio::test]
async fn a_disk_keeps_its_data_and_a_vm_its_class() {
    let world = World::new();
    let node = world.boot().await;
    let spec = json!({ "disks": { "data": { "source": "blank", "size": 2 } } });
    let vm = id(&node.create("web", spec).await);
    for (change, path) in [
        (
            json!({ "disks": { "data": { "size": 1 } } }),
            "disks.data.size",
        ),
        (
            json!({ "disks": { "data": { "storage": "fast" } } }),
            "disks.data.storage",
        ),
    ] {
        let problem = node
            .patch(vm, change, WriteOptions::default())
            .await
            .unwrap_err();
        assert_eq!(problem.code, ProblemCode::Unprocessable, "{problem:?}");
        assert!(
            problem.fields.iter().any(|field| field.path == path),
            "{problem:?}"
        );
    }
    let named = json!({ "disks": { "root": { "source": { "image": "debian" } } } });
    let problem = node
        .patch(vm, named, WriteOptions::default())
        .await
        .unwrap_err();
    assert_eq!(problem.fields[0].path, "disks.root.source");
}

/// The disks that the host was last told to give to a VM.
fn launched_disks(world: &World) -> BTreeMap<DeviceSlot, (VolumeId, VolumeFormat)> {
    let launch = launches(world).pop().unwrap();
    let disks = launch.resources.into_iter().filter_map(|resource| {
        let LaunchResourceKind::Volume {
            volume,
            disk,
            format,
            ..
        } = resource.kind
        else {
            return None;
        };
        Some((disk, (volume, format)))
    });
    disks.collect()
}

#[tokio::test]
async fn a_disk_grows_and_never_gets_smaller() {
    let world = World::new();
    let node = world.boot().await;
    let digest = world.storage.add_image("debian", 3);
    let spec = json!({
        "disks": {
            "root": { "source": { "image": format!("sha256:{digest}") } },
            "data": { "source": "blank", "size": 1 },
        },
        "runStrategy": "manual",
    });
    let vm = id(&node.create("web", spec).await);
    let size = async |root: Value| {
        let change = json!({ "disks": { "root": { "size": root } } });
        let options = WriteOptions::default();
        Ok::<_, Problem>(node.patch(vm, change, options).await?.changed)
    };
    // As large as the image, which the spec did not say so far.
    assert!(size(json!(3)).await.unwrap());
    assert!(size(json!(5)).await.unwrap());
    assert!(!size(json!(5)).await.unwrap());
    let (_, format) = &launched_disks(&world)[&DeviceSlot::disk(&name("root"))];
    let grown = GiB(5);
    assert!(matches!(format, VolumeFormat::Overlay { size, .. } if *size == grown));
    for smaller in [json!(4), json!(null)] {
        let refused = size(smaller).await.unwrap_err();
        assert_eq!(refused.fields[0].path, "disks.root.size");
        assert!(refused.fields[0].message.contains("5 GiB"), "{refused:?}");
    }
    let options = WriteOptions::default();
    let more = json!({ "disks": { "data": { "size": 2 } } });
    node.patch(vm, more, options).await.unwrap();
    for (disk, (volume, wanted)) in launched_disks(&world) {
        let (file, record) = find_volume(world.host.fake.paths(), &volume)
            .unwrap()
            .unwrap();
        assert_eq!(record.unwrap().format, wanted);
        if disk == DeviceSlot::disk(&name("data")) {
            assert_eq!(file.metadata().unwrap().len(), 2 << 30);
        }
    }

    let locked = json!({ "disks": { "root": { "size": 6, "readOnly": true } } });
    let options = WriteOptions::default();
    let refused = node.patch(vm, locked, options).await.unwrap_err();
    assert!(
        refused.fields[0].message.contains("readOnly"),
        "{refused:?}"
    );
}

#[tokio::test]
async fn a_read_only_overlay_may_still_have_the_size_from_before() {
    let world = World::new();
    let node = world.boot().await;
    let digest = world.storage.add_image("debian", 3);
    let root = json!({ "source": { "image": format!("sha256:{digest}") }, "size": 3 });
    let spec = json!({ "disks": { "root": root }, "runStrategy": "manual" });
    let vm = id(&node.create("web", spec).await);
    let patch = async |disk: Value| {
        let patch = json!({ "disks": { "root": disk } });
        node.patch(vm, patch, WriteOptions::default())
            .await
            .unwrap();
    };
    let pending = async || {
        let vm = node.vm(vm).await;
        assert_eq!(vm.spec.disks[&name("root")].size, Some(GiB(5)));
        assert_eq!(vm.status.disks[0].size, None);
        assert!(vm.status.conditions.iter().any(|condition| {
            condition.kind == "diskSize" && condition.message.contains("writable")
        }));
    };
    patch(json!({ "size": 5 })).await;
    patch(json!({ "readOnly": true })).await;
    pending().await;
    node.power(vm, PowerVerb::Start).await;
    pending().await;
    patch(json!({ "readOnly": false })).await;
    pending().await;
    node.power(vm, PowerVerb::Restart).await;
    let status = node.vm(vm).await.status;
    assert_eq!(status.disks[0].size, Some(GiB(5)));
    assert!(
        status
            .conditions
            .iter()
            .all(|condition| condition.kind != "diskSize")
    );
}

#[tokio::test]
async fn a_change_that_fails_leaves_the_vm_as_it_was() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node
        .create("web", json!({ "memory": { "mib": 256 } }))
        .await);
    let before = node.vm(vm).await;
    let volumes = world.leftovers().len();
    world.host.fake.refuse_next(
        |request| matches!(request, HostRequest::Core(CoreRequest::Apply { .. })),
        HostRefusal::new(RefusalKind::NoSpace, "the disk is full"),
    );
    let change = json!({
        "memory": { "mib": 512 },
        "disks": { "data": { "source": "blank", "size": 1 } },
    });
    let problem = node
        .patch(vm, change, WriteOptions::default())
        .await
        .unwrap_err();
    assert!(problem.detail.contains("the disk is full"), "{problem:?}");
    let after = node.vm(vm).await;
    assert_eq!(after.spec, before.spec);
    assert_eq!(after.metadata.generation, before.metadata.generation);
    assert!(!after.status.conditions.is_empty());
    let restarted = node.power(vm, PowerVerb::Restart).await;
    assert_eq!(restarted.status.conditions, []);
    assert_eq!(world.leftovers().len(), volumes, "the new disk is gone");
}

/// Whoever waits long enough hears that such a change worked before it fails.
#[tokio::test]
async fn who_kept_a_vm_has_it_also_if_the_host_fails() {
    for is_old in [false, true] {
        a_vm_that_is_kept_while_the_host_fails(is_old).await;
    }
}

/// `is_old` if a version of roost stored the VM that had other words for its lifetime.
async fn a_vm_that_is_kept_while_the_host_fails(is_old: bool) {
    let world = World::new();
    let node = world.boot().await;
    let fail = async |vm, mut change: Value| {
        world.host.fake.refuse_next(
            |request| matches!(request, HostRequest::Core(CoreRequest::Apply { .. })),
            HostRefusal::new(RefusalKind::NoSpace, "the disk is full"),
        );
        change["memory"] = json!({ "mib": 512 });
        let failed = node.patch(vm, change, WriteOptions::default()).await;
        (failed.unwrap_err(), node.vm(vm).await)
    };
    let record = async |vm: VmId| {
        let records = node.vms.records().await.unwrap();
        let mut records = records
            .iter()
            .map(|record| record.peek_unverified().unwrap());
        records.find(|record| record.vm == vm).unwrap().spec_hash
    };
    let spec = json!({ "onExpire": "delete", "memory": { "mib": 256 } });
    let vm = id(&node.create("web", spec).await);
    if is_old {
        node.rewrite(vm, |row| {
            let spec = row["definition"]["spec"].as_object_mut().unwrap();
            spec.remove("persistent");
            let end = spec.remove("deleteAfterSeconds").unwrap();
            spec.extend([
                ("onExpire".into(), "delete".into()),
                ("ttlSeconds".into(), end),
            ]);
            let origins = row["definition"]["origins"].as_object_mut().unwrap();
            let origin = origins.remove("deleteAfterSeconds").unwrap();
            origins.insert("ttlSeconds".into(), origin);
        })
        .await;
    }
    let (before, hash) = (node.vm(vm).await, record(vm).await);
    let keep = json!({ "onExpire": "stop", "ttlSeconds": null, "protected": true });
    let (problem, kept) = fail(vm, keep.clone()).await;
    let hint = "the VM has this of the change: deleteAfterSeconds, persistent, protected";
    assert_eq!(problem.hint.unwrap(), hint);
    let mut expected = serde_json::to_value(&before.spec).unwrap();
    let kept_so = json!({ "persistent": true, "deleteAfterSeconds": null, "protected": true });
    merge(&mut expected, kept_so);
    assert_eq!(serde_json::to_value(&kept.spec).unwrap(), expected);
    assert!(before.status.origins.contains_key("deleteAfterSeconds"));
    // Or a later default would take back what somebody chose, or a value would be shown as a default
    // that the VM does not have.
    for chosen in [
        "persistent",
        "deleteAfterSeconds",
        "ttlSeconds",
        "onExpire",
        "protected",
    ] {
        assert!(!kept.status.origins.contains_key(chosen), "{chosen}");
    }
    assert!(kept.metadata.generation > before.metadata.generation);
    assert_ne!(record(vm).await, hash);
    world.clock.pass(Millis(3_601_000));
    world.host.looked().await;
    assert_eq!(node.vm(vm).await.status.phase, VmPhase::Running);

    // Nobody loses a VM because of a change that he thinks did not happen.
    let give_up = json!({ "onExpire": "delete", "ttlSeconds": 7200, "protected": false });
    let (problem, after) = fail(vm, give_up).await;
    assert_eq!((problem.hint, &after.spec), (None, &kept.spec));
    assert_eq!(after.metadata.generation, kept.metadata.generation);
}

#[tokio::test]
async fn a_write_respects_versions_managers_and_dry_runs() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    let change = json!({ "ttlSeconds": 60 });
    let code = |result: Result<Applied<Vm>, Problem>| result.unwrap_err().code;

    let stale = WriteOptions {
        if_match: Some("1".into()),
        ..WriteOptions::default()
    };
    let result = node.patch(vm, change.clone(), stale).await;
    assert_eq!(code(result), ProblemCode::PreconditionFailed);

    let dry = WriteOptions {
        dry_run: true,
        ..WriteOptions::default()
    };
    let before = apart_from_idle(node.vm(vm).await);
    let memory = json!({ "memory": { "mib": 512 } });
    let result = node.patch(vm, memory, dry).await.unwrap();
    assert!(result.changed);
    assert_eq!(result.object.spec.memory.mib, Some(MiB(512)));
    assert_eq!(apart_from_idle(node.vm(vm).await), before);

    let by = |manager: Option<&str>| WriteOptions {
        manager: manager.map(|manager| name(manager).into()),
        ..WriteOptions::default()
    };
    let result = node.patch(vm, change.clone(), by(Some("nix"))).await;
    assert_eq!(code(result), ProblemCode::ExistsUnmanaged);
    let adopt = WriteOptions {
        adopt: true,
        ..by(Some("nix"))
    };
    let before = [
        node.on("vm.patch", vm).await,
        node.on("vm.delete", vm).await,
    ];
    let adopted = node.patch(vm, change.clone(), adopt).await.unwrap().object;
    assert_eq!(adopted.metadata.managed_by, Some(name("nix").into()));

    let other = json!({ "ttlSeconds": 90 });
    for manager in [None, Some("terraform")] {
        let result = node.patch(vm, other.clone(), by(manager)).await;
        assert_eq!(code(result), ProblemCode::ManagedByOther);
    }
    let permit = node.on("vm.delete", vm).await;
    let deleted = node.vms.delete(&permit, DeleteOptions::default()).await;
    assert_eq!(deleted.unwrap_err().code, ProblemCode::ManagedByOther);
    // Whoever asked before it had a manager was not asked whether he may override one.
    let force = WriteOptions {
        force: true,
        ..by(None)
    };
    let patch = PatchVm {
        switch_backend: None,
        labels: None,
        spec: Some(other.clone()),
    };
    let patched = node
        .vms
        .patch(&before[0], patch.clone(), force.clone())
        .await;
    assert_eq!(code(patched), ProblemCode::ManagedByOther);
    let delete = DeleteOptions {
        write: force.clone(),
        ..DeleteOptions::default()
    };
    let deleted = node.vms.delete(&before[1], delete).await;
    assert_eq!(deleted.unwrap_err().code, ProblemCode::ManagedByOther);
    let permit = node.on("vm.patch", vm).await;
    node.vms.patch(&permit, patch, force).await.unwrap();
    node.patch(vm, other.clone(), by(Some("nix")))
        .await
        .unwrap();
    // A verb is not a change of the object.
    node.power(vm, PowerVerb::Restart).await;

    let release = WriteOptions {
        release: true,
        ..by(Some("nix"))
    };
    let permit = node.on("vm.put", vm).await;
    let put = PutVm {
        labels: Labels::default(),
        spec: VmSpec::default(),
    };
    let released = node.vms.put(&permit, put, release).await.unwrap().object;
    assert_eq!(released.metadata.managed_by, None);
    assert_eq!(
        released.spec.ttl_seconds,
        Some(90),
        "only the manager changed"
    );
}

/// The node compares the change with what it has stored, so it finds out by itself what the API
/// should have asked for.
#[tokio::test]
async fn who_gets_into_a_vm_changes_only_with_a_permit_for_it() {
    let world = World::new();
    let node = world.boot().await;
    let spec = json!({
        "runStrategy": "manual",
        "cloudInit": { "user": "ops", "sshAuthorizedKeys": ["ssh-ed25519 AAAA vera"] },
    });
    let vm = id(&node.create("web", spec).await);
    let before = apart_from_idle(node.vm(vm).await);
    let patch = async |permit, spec| {
        let labels = None;
        let patch = PatchVm {
            switch_backend: None,
            labels,
            spec: Some(spec),
        };
        node.vms
            .patch(&permit, patch, WriteOptions::default())
            .await
    };
    let keys = json!({ "sshAuthorizedKeys": ["ssh-ed25519 AAAA oscar"] });
    for change in [
        keys.clone(),
        json!({ "user": "root" }),
        json!({ "user": null, "sshAuthorizedKeys": [], "userData": "#cloud-config" }),
    ] {
        let permit = node.on("vm.patch", vm).await;
        let refused = patch(permit, json!({ "cloudInit": change })).await;
        assert_eq!(refused.unwrap_err().code, ProblemCode::Forbidden);
    }
    let put = PutVm {
        labels: Labels::default(),
        spec: VmSpec::default(),
    };
    let permit = node.on("vm.put", vm).await;
    let refused = node.vms.put(&permit, put, WriteOptions::default()).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::Forbidden);
    let permit = node.on("vm.clone", vm).await;
    let refused = node.copy(&permit, vm, node.a_clone("copy")).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::Forbidden);
    assert_eq!(apart_from_idle(node.vm(vm).await), before);

    let permit = node.on("vm.patch", vm).await;
    let changed = patch(permit, json!({ "cpu": { "vcpus": 3 } })).await;
    assert!(changed.unwrap().changed);
    let permit = node.on_credentials("vm.patch", vm).await;
    let changed = patch(permit, json!({ "cloudInit": keys })).await;
    assert!(changed.unwrap().changed);
}

/// What the copy may have was decided by the VM as it was then.
#[tokio::test]
async fn a_vm_that_changed_after_the_decision_is_not_copied() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    node.power(vm, PowerVerb::Stop).await;
    let seen = node.vm(vm).await.metadata.resource_version;
    let permit = node.on_credentials("vm.clone", vm).await;
    let more = json!({ "cpu": { "vcpus": 3 } });
    let changed = node.patch(vm, more, WriteOptions::default()).await;
    assert!(changed.unwrap().changed);
    let ask = node.a_clone("copy");
    let refused = node.vms.clone_vm(&permit, ask.clone(), &seen).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::PreconditionFailed);
    let copy = node.try_clone(vm, ask).await.unwrap();
    assert_eq!(copy.spec.cpu.vcpus, Some(3));
}

#[tokio::test]
async fn a_clone_has_the_disks_and_nothing_that_identifies_the_guest() {
    let world = World::new();
    let node = world.boot().await;
    node.add_volume("photos", 1).await;
    let spec = json!({
        "disks": {
            "data": { "source": "blank", "size": 1 },
            "photos": { "source": { "volume": "photos" } },
        },
        "nics": { "lan": {} },
    });
    let source = node.create("web", spec).await;
    let vm = id(&source);
    let running = node.try_clone(vm, node.a_clone("copy")).await.unwrap_err();
    assert_eq!(running.code, ProblemCode::Conflict);

    node.power(vm, PowerVerb::Stop).await;
    let ask = node.a_clone("copy");
    let copy = node.try_clone(vm, ask.clone()).await.unwrap();
    assert_eq!(copy.status.phase, VmPhase::Stopped);
    assert_eq!(copy.status.desired_power, DesiredPower::Stopped);
    assert_eq!(
        apart_from_idle(node.try_clone(vm, ask.clone()).await.unwrap()),
        apart_from_idle(copy.clone()),
        "the same request"
    );
    let other = CloneVm {
        name: name("other"),
        ..ask
    };
    let reused = node.try_clone(vm, other).await.unwrap_err();
    assert_eq!(reused.code, ProblemCode::AlreadyExists);

    let source = node.power(vm, PowerVerb::Start).await;
    let copy = node.power(id(&copy), PowerVerb::Start).await;
    assert_ne!(copy.status.abi, None);
    assert_eq!(source.status.lock, None);
    // The arguments of the VMM hold the identity of the guest.
    let launches = launches(&world);
    assert!(launches.windows(2).all(|pair| pair[0].vmm != pair[1].vmm));

    node.delete(vm).await;
    let copy = node.power(id(&copy), PowerVerb::Restart).await;
    assert_eq!(
        copy.status.phase,
        VmPhase::Running,
        "it needs nothing of the source"
    );
}

#[tokio::test]
async fn the_id_of_a_copy_serves_one_request_of_one_caller() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    node.power(vm, PowerVerb::Stop).await;
    let old = CloneVm {
        id: Some(node.old_id()),
        ..node.a_clone("copy")
    };
    let refused = node.try_clone(vm, old).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Invalid);

    let ask = node.a_clone("copy");
    let copy = id(&node.try_clone(vm, ask.clone()).await.unwrap());
    let target = node.vms.target(&VmRef::Id(vm), &name("default")).await;
    let target = target.unwrap();
    let uses = [(Privilege::VmCredentials, target.clone())];
    let roster = node.deps.late.fleet().unwrap().roster();
    let context = roster.auth(node.me(), node.deps.clock.now());
    let by = node.another_admin();
    let permit = node.permit_for(&context, &by, "vm.clone", &target, &uses, None);
    let refused = node.copy(&permit, vm, ask.clone()).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::AlreadyExists);
    let again = node.try_clone(vm, ask.clone()).await.unwrap();
    assert_eq!(id(&again), copy);
    assert_eq!(node.vms.list(&node.admin()).await.unwrap().len(), 2);

    node.delete(copy).await;
    let refused = node.try_clone(vm, ask).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::AlreadyExists);
}

#[tokio::test]
async fn a_clone_needs_room_in_each_pool_for_the_disks_at_their_known_size() {
    let world = World::new();
    let node = world.boot().await;
    world.storage.add_pool("shed").await;
    let image = format!("sha256:{}", world.storage.add_image("system", 3));
    let disks = json!({
        "root": { "source": { "image": image }, "storage": "shed" },
        "data": { "source": "blank", "size": 1, "storage": "shed" },
        "other": { "source": "blank", "size": 1 },
    });
    let source = node.create("web", json!({ "disks": disks })).await;
    let vm = id(&source);
    node.power(vm, PowerVerb::Stop).await;
    world.storage.forget_images();

    *world.host.free_per_pool.lock().unwrap() = GiB(3);
    let refused = node.try_clone(vm, node.a_clone("copy")).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::NoCapacity);
    assert_eq!(
        refused.detail,
        "3 GiB are free in the storage pool shed, and 4 are needed"
    );

    *world.host.free_per_pool.lock().unwrap() = GiB(4);
    let copy = node.try_clone(vm, node.a_clone("copy")).await.unwrap();
    assert_eq!(copy.spec.disks[&name("root")].size, None);
}

#[tokio::test]
async fn a_clone_does_not_ask_for_the_image_of_the_original() {
    let world = World::new();
    let node = world.boot().await;
    let image = format!("sha256:{}", world.storage.add_image("system", 1));
    let spec = json!({ "disks": { "root": { "source": { "image": image }, "size": 2 } } });
    let vm = id(&node.create("web", spec).await);
    node.power(vm, PowerVerb::Stop).await;
    world.storage.forget_images();
    let copy = node.try_clone(vm, node.a_clone("copy")).await.unwrap();
    node.power(id(&copy), PowerVerb::Start).await;
}

#[tokio::test]
async fn the_disks_of_a_vm_say_what_the_guest_knows_them_by() {
    let world = World::new();
    let node = world.boot().await;
    let disks = json!({
        "root": { "source": "blank", "size": 1 },
        "data": { "source": "blank", "size": 1 },
    });
    let vm = node.create("web", json!({ "disks": disks })).await;
    let launch = format!("{:?}", launches(&world).last().unwrap().vmm);
    let names: Vec<_> = (vm.status.disks.iter())
        .map(|disk| disk.name.as_str())
        .collect();
    assert_eq!(names, ["data", "root"]);
    for DiskStatus { name, serial, .. } in &vm.status.disks {
        let slot = format!("{},", DeviceSlot::disk(name));
        let device = launch.split("device=").find(|text| text.starts_with(&slot));
        assert!(
            device.unwrap().contains(&format!("serial={serial}\"")),
            "{launch}"
        );
    }
}

#[tokio::test]
async fn a_disk_without_a_size_says_how_large_its_image_made_it() {
    let world = World::new();
    let node = world.boot().await;
    let image = world.storage.add_image("debian", 3);
    let disks = json!({ "root": { "source": { "image": "debian" } } });
    let mut body = create("web", json!({ "disks": disks }));
    body["pins"] = json!({ "debian": image });
    let created = node.begin(node.new_id(), body).await;
    node.finished(&created.operation).await;
    let vm = node.vm(id(&created.vm)).await;
    assert_eq!(vm.spec.disks[&name("root")].size, None);
    assert_eq!(vm.status.disks[0].size, Some(GiB(3)));
}

#[tokio::test]
async fn a_clone_has_its_devices_where_the_original_has_them() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({ "nics": { "lan": {} } })).await);
    let disk = json!({ "disks": { "data": { "source": "blank", "size": 1 } } });
    let changed = node.patch(vm, disk, WriteOptions::default()).await;
    changed.unwrap();
    node.power(vm, PowerVerb::Restart).await;
    node.power(vm, PowerVerb::Stop).await;
    let copy = node.try_clone(vm, node.a_clone("copy")).await.unwrap();
    node.power(id(&copy), PowerVerb::Start).await;

    let launches = launches(&world);
    let places = |launch: &RenderedLaunch| -> Vec<_> {
        let args = format!("{:?}", launch.vmm.argv);
        let devices = args.match_indices("device=").map(|(at, _)| &args[at..]);
        // The slot, the model and the port.
        let device = |text: &str| text.splitn(4, ',').take(3).collect::<Vec<_>>().join(",");
        devices.map(device).collect()
    };
    let (copy, original) = (launches.last().unwrap(), &launches[launches.len() - 2]);
    assert_ne!(copy.vm, original.vm);
    assert_eq!(places(original).len(), 2, "{:?}", places(original));
    assert_eq!(places(copy), places(original));
}

/// How a guest finds the network card of the VM: the model, the port and the address.
fn card(world: &World, vm: VmId) -> String {
    let launches = launches(world);
    let launch = launches.iter().rfind(|launch| launch.vm == vm).unwrap();
    let args = format!("{:?}", launch.vmm.argv);
    let (_, card) = args.split_once("device=nic-").unwrap();
    let (_, card) = card.split('"').next().unwrap().split_once(',').unwrap();
    card.to_owned()
}

fn launches(world: &World) -> Vec<RenderedLaunch> {
    let requests = world.host.fake.requests().into_iter();
    let launches = requests.filter_map(|request| match request {
        HostRequest::Core(CoreRequest::Apply { launch, .. }) => Some(*launch),
        _ => None,
    });
    launches.collect()
}

#[tokio::test]
async fn a_vm_starts_with_its_host_or_not_without_a_new_launch_file() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    let options = WriteOptions::default;
    let on = json!({ "autostart": { "enabled": true, "order": 3 } });
    let refused = node.patch(vm, on.clone(), options()).await.unwrap_err();
    assert!(refused.detail.contains("nothing can start with the host"));
    assert_eq!(node.vm(vm).await.spec.autostart.enabled, Some(false));

    world.host.has_autostart();
    let changed = node.patch(vm, on, options()).await.unwrap().object;
    assert!(world.host.starts_with_host(vm));
    assert_eq!(changed.status.pending_restart, Vec::<String>::new());
    let off = json!({ "autostart": null });
    node.patch(vm, off, options()).await.unwrap();
    assert!(!world.host.starts_with_host(vm));
    assert_eq!(launches(&world).len(), 1);
}

#[tokio::test]
async fn deleting_a_vm_spares_the_volumes_of_others() {
    let world = World::new();
    let node = world.boot().await;
    let photos = node.add_volume("photos", 1).await;
    let spec = json!({ "disks": { "photos": { "source": { "volume": "photos" } } } });
    let vm = id(&node.create("web", spec.clone()).await);
    let early = id(&node.create("early", json!({})).await);
    let unreachable = || world.workload.unreachable.lock().unwrap();
    unreachable().insert(early);
    node.delete(early).await;
    node.delete(vm).await;
    let left = world.leftovers();
    let photos = photos.to_string();
    assert!(
        !left.is_empty() && left.iter().all(|path| path.contains(&photos)),
        "{left:?}"
    );
    // It can be used again.
    node.create("other", spec).await;
    node.eventually("the grants know that the VM is gone", async || {
        (*world.workload.released.lock().unwrap() == [vm]).then_some(())
    })
    .await;
    unreachable().clear();
    node.eventually("the grants know about the other one", async || {
        (*world.workload.released.lock().unwrap() == [vm, early]).then_some(())
    })
    .await;
}

#[tokio::test]
async fn a_disk_that_is_removed_from_a_running_vm_goes_when_it_can() {
    let world = World::new();
    let node = world.boot().await;
    node.add_volume("photos", 1).await;
    let spec = json!({ "disks": { "photos": { "source": { "volume": "photos" } } } });
    let vm = id(&node.create("web", spec.clone()).await);
    let without = json!({ "disks": { "photos": null } });
    node.patch(vm, without, WriteOptions::default())
        .await
        .unwrap();
    node.power(vm, PowerVerb::Restart).await;
    // The volume is free now.
    node.create("other", spec).await;
}

#[tokio::test]
async fn a_vm_is_stopped_with_the_time_that_it_was_promised() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node
        .create("web", json!({ "stop": { "gracefulTimeoutSeconds": 7 } }))
        .await);
    let stopped = node.power(vm, PowerVerb::Stop).await;
    assert_eq!(
        stopped.status.last_stop.unwrap().reason,
        StopReason::Requested
    );
    node.power(vm, PowerVerb::Stop).await;
    let requests = world.host.fake.requests();
    let graceful = requests.iter().find_map(|request| match request {
        HostRequest::Core(CoreRequest::Unit {
            verb: UnitVerb::Stop { graceful },
            ..
        }) => Some(graceful.0),
        _ => None,
    });
    assert_eq!(graceful, Some(7_000));
    let problem = {
        let permit = node.on("vm.reset", vm).await;
        let reset = node
            .vms
            .power(&permit, PowerVerb::Reset, PowerOptions::default());
        reset.await.unwrap_err()
    };
    assert_eq!(problem.code, ProblemCode::Conflict);
}

#[tokio::test]
async fn a_halted_vm_stays_down() {
    let world = World::new();
    let node = world.boot().await;
    let vm = node.create("web", json!({ "runStrategy": "halted" })).await;
    assert_eq!(vm.status.phase, VmPhase::Stopped);
    let permit = node.on("vm.start", id(&vm)).await;
    let start = node
        .vms
        .power(&permit, PowerVerb::Start, PowerOptions::default());
    assert_eq!(start.await.unwrap_err().code, ProblemCode::Conflict);
}

#[tokio::test]
async fn an_operation_locks_its_vm() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({ "runStrategy": "manual" })).await);
    world.host.cut(Some(common::Cut {
        calls_before: 0,
        works: false,
    }));
    let permit = node.on("vm.start", vm).await;
    let options = PowerOptions::default();
    let start = node
        .vms
        .power(&permit, PowerVerb::Start, options)
        .await
        .unwrap();
    let again = node
        .vms
        .power(&permit, PowerVerb::Start, options)
        .await
        .unwrap();
    assert_eq!(again.id, start.id, "the same thing is under way");
    let locked = node.vm(vm).await.status.lock.unwrap();
    assert_eq!(
        (locked.operation, locked.reason.as_str()),
        (start.id, "start")
    );
    let permit = node.on("vm.stop", vm).await;
    let stop = node.vms.power(&permit, PowerVerb::Stop, options).await;
    assert_eq!(stop.unwrap_err().code, ProblemCode::Locked);
    let permit = node.on("vm.unlock", vm).await;
    let unlock = node.vms.unlock(&permit).await;
    assert_eq!(
        unlock.unwrap_err().code,
        ProblemCode::Locked,
        "it still runs"
    );
    let all = node.vms.operations(&node.admin()).await.unwrap();
    let running = all
        .iter()
        .find(|operation| operation.id == start.id)
        .unwrap();
    assert_eq!(running.state, OpState::Running);
}

#[tokio::test]
async fn the_host_knows_how_long_it_may_wait_for_its_vms() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let told = || {
        let requests = world.host.fake.requests().into_iter();
        let limits = requests.filter_map(|request| match request {
            HostRequest::Core(CoreRequest::SetShutdownLimit { limit }) => Some(limit.0),
            _ => None,
        });
        limits.collect::<Vec<_>>()
    };
    world.host.looked().await;
    assert_eq!(told(), [600_000]);
    fleet.set_settings(NodeSettings {
        shutdown_timeout_seconds: Some(120),
        ..NodeSettings::default()
    });
    world.host.looked().await;
    assert_eq!(told(), [600_000, 120_000]);

    let is_limit = |request: &HostRequest| {
        matches!(
            request,
            HostRequest::Core(CoreRequest::SetShutdownLimit { .. })
        )
    };
    let busy = HostRefusal::new(RefusalKind::Busy, "not now");
    world.host.fake.refuse_next(is_limit, busy);
    fleet.set_settings(NodeSettings::default());
    for _ in 0..3 {
        world.host.looked().await;
    }
    // It writes down each time that it was asked.
    let refused = told();
    assert_eq!(refused, [600_000, 120_000, 600_000]);
    world.clock.pass(Millis(60_000));
    world.host.looked().await;
    assert_eq!(told()[3..], [600_000]);

    // This can be over sooner.
    let gone = HostRefusal::new(RefusalKind::Io, "roost-privd is not there");
    world.host.fake.refuse_next(is_limit, gone);
    fleet.set_settings(NodeSettings {
        shutdown_timeout_seconds: Some(120),
        ..NodeSettings::default()
    });
    world.host.looked().await;
    world.clock.pass(Millis(10_000));
    world.host.looked().await;
    assert_eq!(told()[4..], [120_000, 120_000]);
    drop(node);
}

#[tokio::test]
async fn memory_that_was_promised_twice_is_taken_from_vms_and_not_from_the_host() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let last = || {
        let requests = world.host.fake.requests().into_iter();
        let mut limits = requests.filter_map(|request| match request {
            HostRequest::Core(CoreRequest::SetMemoryLimit { limit }) => Some(limit),
            _ => None,
        });
        limits.next_back().unwrap()
    };
    let set = async |capacity: Value| {
        let settings = json!({ "capacity": capacity });
        fleet.set_settings(serde_json::from_value(settings).unwrap());
        world.host.looked().await;
    };
    let facts = async || {
        let advert = node.admission.advert().await.unwrap();
        advert.peek_unverified().unwrap().facts().unwrap()
    };
    world.host.looked().await;
    assert_eq!(last(), None);

    let shared = json!({ "memoryOvercommit": 1.5 });
    let once = facts().await.capacity.memory;
    set(shared.clone()).await;
    assert_eq!(last(), Some(once));
    let vmms = || {
        let requests = world.host.fake.requests().into_iter();
        let vmms = requests.filter_map(|request| match request {
            HostRequest::Core(CoreRequest::Apply { launch, .. }) => Some(launch.limits.memory_max),
            _ => None,
        });
        vmms.collect::<Vec<_>>()
    };
    let half = json!({ "memory": { "mib": once.0 / 2 } });
    let vms = [
        id(&node.create("first", half.clone()).await),
        id(&node.create("second", half).await),
    ];
    world.host.looked().await;
    // Both fit, so none of them loses anything, and a VMM takes some memory beside its guest's.
    assert_eq!(last(), Some(MiB(vmms().iter().map(|most| most.0).sum())));
    let more = json!({ "memory": { "mib": once.0 / 4 * 3 } });
    let more = node.patch(vms[1], more, WriteOptions::default()).await;
    more.unwrap();
    world.host.looked().await;
    assert_eq!(last(), Some(once));
    // Each of them can still run alone, however much the node keeps for itself.
    set(json!({ "memoryOvercommit": 1.5, "hostReserveMib": 1_u64 << 40 })).await;
    assert_eq!(last(), vmms().last().copied());

    // The setting stops no VM, so they can still want more than there is. That begins where the
    // memory begins that the node keeps for itself.
    let machine = facts().await.machine.unwrap().memory;
    let rest = json!({ "memory": { "mib": machine.0 - once.0 / 2 } });
    set(shared).await;
    let all = node.patch(vms[1], rest, WriteOptions::default()).await;
    all.unwrap();
    set(json!({})).await;
    assert_eq!(last(), Some(once));
    node.power(vms[0], PowerVerb::Stop).await;
    let permit = node.on("vm.delete", vms[0]).await;
    let deleted = node.vms.delete(&permit, DeleteOptions::default()).await;
    node.finished(&deleted.unwrap()).await;
    world.host.looked().await;
    assert_eq!(last(), None);
}

#[tokio::test]
async fn a_vm_that_was_stopped_by_force_is_stopped_and_not_failed() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({ "runStrategy": "manual" })).await);
    let phase = async || node.vm(vm).await.status.phase;
    let vmm = UnitKind::Vmm.name(world.host.fake.paths(), &vm);
    let fails = || (world.host.fake.executor().units()).set(&vmm, ActiveState::Failed);
    node.power(vm, PowerVerb::Start).await;
    fails();
    assert_eq!(phase().await, VmPhase::Failed);
    node.power(vm, PowerVerb::Start).await;
    node.power(vm, PowerVerb::Stop).await;
    // systemd remembers a unit that it had to kill.
    let units = world.host.fake.executor().units();
    units.start(&vmm).unwrap();
    fails();
    assert_eq!(phase().await, VmPhase::Stopped);
}

#[tokio::test]
async fn a_vm_that_somebody_stops_without_roost_says_so() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({ "runStrategy": "manual" })).await);
    let said = |vm: Vm| vm.status.last_stop.unwrap().detail;
    let asked = "the VM was asked to stop, and did";

    node.power(vm, PowerVerb::Start).await;
    // As `systemctl stop` does.
    let graceful = Millis(1_000);
    let verb = UnitVerb::Stop { graceful };
    let stop = CoreRequest::Unit { vm, verb };
    world.host.fake.call(stop.into()).await.unwrap();
    let outside = said(node.settled(vm, VmPhase::Stopped).await);
    let blamed = format!("{asked}; roostd did not ask for that, somebody else stopped its unit");
    assert_eq!(outside, blamed);

    node.power(vm, PowerVerb::Start).await;
    node.power(vm, PowerVerb::Restart).await;
    assert_eq!(said(node.vm(vm).await), asked);
    assert_eq!(said(node.power(vm, PowerVerb::Stop).await), asked);
}

#[tokio::test]
async fn nobody_else_is_blamed_when_a_guest_stops_just_as_one_operation_overtakes_another() {
    for (waits, forced) in [
        (PowerVerb::Stop, PowerVerb::Restart),
        (PowerVerb::Restart, PowerVerb::Stop),
    ] {
        let world = World::new();
        let node = world.boot().await;
        let (vm, _) = waiting(&world, &node, waits).await;
        let ends = async {
            // Long enough for the other one to ask it to give way, and less than it looks for that.
            tokio::time::sleep(Duration::from_millis(60)).await;
            world.host.deaf.store(false, Ordering::SeqCst);
            let graceful = Millis(1_000);
            let verb = UnitVerb::Stop { graceful };
            let stop = CoreRequest::Unit { vm, verb };
            world.host.fake.call(stop.into()).await.unwrap();
        };
        let (forced, ()) = tokio::join!(begin(&node, vm, forced, FORCED), ends);
        assert_eq!(node.finished(&forced).await.error, None);
        let stop = node.vm(vm).await.status.last_stop.unwrap();
        assert_eq!(stop.reason, StopReason::Requested);
        assert_eq!(stop.detail, "the VM was asked to stop, and did");
    }
}

/// As `roostd user down --stop-vms` does, and a host that goes down.
#[test]
fn nobody_is_blamed_for_a_stop_that_roostd_could_not_know_of() {
    let world = World::new();
    let stop = async |vm| {
        let graceful = Millis(1_000);
        let verb = UnitVerb::Stop { graceful };
        let stop = CoreRequest::Unit { vm, verb };
        world.host.fake.call(stop.into()).await.unwrap();
    };
    let said = async |node: &Node, vm| {
        let vm = node.settled(vm, VmPhase::Stopped).await;
        vm.status.last_stop.unwrap().detail
    };
    let asked = "the VM was asked to stop, and did";
    let vm = roostd(async {
        let node = world.boot().await;
        let spec = json!({ "runStrategy": "manual" });
        let vm = id(&node.create("web", spec).await);
        node.power(vm, PowerVerb::Start).await;
        node.deps.late.leave();
        stop(vm).await;
        assert_eq!(said(&node, vm).await, asked);
        vm
    });
    roostd(async {
        world.boot().await.power(vm, PowerVerb::Start).await;
    });
    roostd(stop(vm));
    roostd(async { assert_eq!(said(&world.boot().await, vm).await, asked) });
}

#[tokio::test]
async fn a_vm_keeps_its_port_if_its_last_network_is_slow_to_end() {
    let world = World::new();
    let node = world.boot().await;
    let forwards = json!({ "ssh": { "guestPort": 22 } });
    let spec = json!({ "runStrategy": "manual", "nics": { "lan": { "forwards": forwards } } });
    let vm = id(&node.create("web", spec).await);
    let started = node.power(vm, PowerVerb::Start).await;
    let port = started.status.forwards[0].host;
    node.power(vm, PowerVerb::Stop).await;

    let host = &world.host.fake;
    let net = UnitKind::Net.name(host.paths(), &vm);
    let units = host.executor().units();
    units.start(&net).unwrap();
    units.set(&net, ActiveState::Deactivating);
    let held = node.occupy(SocketAddr::V4(port)).await;
    let ends = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(held);
        units.set(&net, ActiveState::Inactive);
    };
    let (started, ()) = tokio::join!(node.power(vm, PowerVerb::Start), ends);
    assert_eq!(started.status.forwards[0].host, port);
}

#[tokio::test]
async fn a_start_leaves_a_vm_alone_that_another_one_started_meanwhile() {
    let starts = |request: &HostRequest| {
        let start = UnitVerb::Start;
        matches!(request, HostRequest::Core(CoreRequest::Unit { verb, .. }) if *verb == start)
    };
    for is_chosen in [false, true] {
        let world = World::new();
        let node = world.boot().await;
        let mut ssh = json!({ "guestPort": 22 });
        if is_chosen {
            let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            ssh["hostPort"] = json!(free.local_addr().unwrap().port());
        }
        let nics = json!({ "lan": { "forwards": { "ssh": ssh } } });
        let spec = json!({ "runStrategy": "manual", "nics": nics });
        let vm = id(&node.create("web", spec).await);
        node.power(vm, PowerVerb::Start).await;
        node.power(vm, PowerVerb::Stop).await;
        world.host.looked().await;

        let host = &world.host.fake;
        let net = UnitKind::Net.name(host.paths(), &vm);
        let units = host.executor().units();
        units.start(&net).unwrap();
        units.set(&net, ActiveState::Deactivating);
        let permit = node.on("vm.start", vm).await;
        let start = || (node.vms).power(&permit, PowerVerb::Start, PowerOptions::default());
        let other = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            // The second start is about to look at the network again.
            let look = world.host.hold_next(is_look);
            look.reached.notified().await;
            units.set(&net, ActiveState::Inactive);
            let runs = world.host.hold_next(starts);
            let first = start().await.unwrap();
            runs.reached.notified().await;
            units.start(&net).unwrap();
            let port = node.vm(vm).await.status.forwards[0].host;
            let passt = node.occupy(SocketAddr::V4(port)).await;
            look.open.notify_one();
            runs.open.notify_one();
            assert_eq!(node.finished(&first).await.error, None);
            (node.vm(vm).await.status, passt)
        };
        let (second, (before, _passt)) = tokio::join!(start(), other);
        assert_eq!(node.finished(&second.unwrap()).await.error, None);
        let after = node.vm(vm).await.status;
        assert_eq!(after.forwards, before.forwards);
        assert_eq!(after.incarnation, before.incarnation);
        assert_eq!(after.pending_restart, [""; 0]);
    }
}

#[tokio::test]
async fn nic_status_reports_the_card_that_the_running_vm_has() {
    let world = World::new();
    let node = world.boot().await;
    let before = "52:54:00:12:34:57";
    let after = "52:54:00:12:34:58";
    let card = |mac: &str| json!({ "nics": { "lan": { "mac": mac } } });
    for called in ["old", "new"] {
        let vm = id(&node.create(called, card(before)).await);
        let options = WriteOptions::default();
        node.patch(vm, card(after), options).await.unwrap();

        let look = world.host.hold_a_look().await;
        if called == "old" {
            // An earlier roostd did not record the last run separately.
            node.rewrite(vm, |row| row["ran"] = json!(null)).await;
        }
        assert_eq!(node.vm(vm).await.status.nics[0].mac.to_string(), before);
        // The host already knows the guest is down, while its record still says it runs.
        world.host.fake.exit(&vm, 0).unwrap();
        assert_eq!(node.vm(vm).await.status.nics[0].mac.to_string(), after);
        look.open.notify_one();
    }
}

#[tokio::test]
async fn a_vm_whose_network_died_says_so() {
    let world = World::new();
    let node = world.boot().await;
    let spec = json!({ "runStrategy": "manual", "nics": { "lan": {} } });
    let vm = id(&node.create("web", spec).await);
    let host = &world.host.fake;
    let net = UnitKind::Net.name(host.paths(), &vm);
    node.power(vm, PowerVerb::Start).await;
    let units = host.executor().units();
    units.start(&net).unwrap();
    assert_eq!(node.vm(vm).await.status.conditions, []);
    units.set(&net, ActiveState::Failed);
    let status = node.vm(vm).await.status;
    assert_eq!(status.phase, VmPhase::Running);
    let [condition] = &status.conditions[..] else {
        panic!("{:?}", status.conditions);
    };
    assert_eq!(
        (condition.kind.as_str(), condition.ok),
        ("networkReady", false)
    );
}

/// A VM whose guest does not react, and the operation that waits for it.
async fn waiting(world: &World, node: &Node, verb: PowerVerb) -> (VmId, Operation) {
    waiting_as(world, node, verb, json!({ "runStrategy": "manual" })).await
}

async fn waiting_as(world: &World, node: &Node, verb: PowerVerb, spec: Value) -> (VmId, Operation) {
    let vm = id(&node.create("web", spec).await);
    node.power(vm, PowerVerb::Start).await;
    (vm, wait_for_guest(world, node, vm, verb).await)
}

async fn wait_for_guest(world: &World, node: &Node, vm: VmId, verb: PowerVerb) -> Operation {
    world.host.deaf.store(true, Ordering::SeqCst);
    let begun = begin(node, vm, verb, PowerOptions::default()).await;
    let waits = async || {
        let steps = node.now(&begun).await.steps;
        steps
            .last()
            .is_some_and(|step| step.gives_up_at.is_some())
            .then_some(())
    };
    node.eventually("the guest was asked", waits).await;
    begun
}

async fn begin(node: &Node, vm: VmId, verb: PowerVerb, options: PowerOptions) -> Operation {
    let permit = node.on(verb.op(), vm).await;
    let begun = node.vms.power(&permit, verb, options).await;
    begun.unwrap()
}

const FORCED: PowerOptions = PowerOptions {
    force: true,
    graceful: None,
};

#[tokio::test]
async fn a_stop_joins_one_that_waits_and_may_shorten_it() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, stop) = waiting(&world, &node, PowerVerb::Stop).await;
    let gives_up_at = node.now(&stop).await.steps[0].gives_up_at;
    for graceful in [None, Some(Millis(3_600_000))] {
        let options = PowerOptions {
            graceful,
            force: false,
        };
        let again = begin(&node, vm, PowerVerb::Stop, options).await;
        assert_eq!(again.id, stop.id);
        assert_eq!(again.steps[0].gives_up_at, gives_up_at);
    }
    let permit = node.on("vm.start", vm).await;
    let start = (node.vms).power(&permit, PowerVerb::Start, PowerOptions::default());
    let refused = start.await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Locked);
    let how = format!("`roost op wait {}`", stop.id);
    assert!(refused.detail.contains("a stop of the VM"), "{refused}");
    assert!(refused.detail.contains(&how), "{refused}");

    let forced = begin(&node, vm, PowerVerb::Stop, FORCED).await;
    assert_eq!(forced.id, stop.id);
    assert_eq!(node.finished(&stop).await.error, None);
    let stopped = node.vm(vm).await.status;
    assert_eq!(stopped.phase, VmPhase::Stopped);
    assert_eq!(stopped.last_stop.unwrap().reason, StopReason::Forced);
}

#[tokio::test]
async fn the_usual_time_does_not_cut_off_a_guest_that_got_longer() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({ "runStrategy": "manual" })).await);
    node.power(vm, PowerVerb::Start).await;
    world.host.deaf.store(true, Ordering::SeqCst);
    let within = |seconds: u64| PowerOptions {
        graceful: Some(Millis(seconds * 1_000)),
        force: false,
    };
    let long = begin(&node, vm, PowerVerb::Stop, within(3_600)).await;
    let left = async || {
        let gives_up_at = node.now(&long).await.steps.last()?.gives_up_at?;
        Some(gives_up_at.saturating_sub(world.clock.now()).0 / 1_000)
    };
    node.eventually("the guest was asked", left).await;

    let again = begin(&node, vm, PowerVerb::Stop, PowerOptions::default()).await;
    assert_eq!(again.id, long.id);
    let restart = node.on("vm.restart", vm).await;
    let restart = (node.vms).power(&restart, PowerVerb::Restart, PowerOptions::default());
    assert_eq!(restart.await.unwrap_err().code, ProblemCode::Locked);
    let delete = node.on("vm.delete", vm).await;
    let delete = node.vms.delete(&delete, DeleteOptions::default());
    assert_eq!(delete.await.unwrap_err().code, ProblemCode::Locked);
    assert!(left().await.unwrap() > 3_000);

    let sooner = begin(&node, vm, PowerVerb::Stop, within(600)).await;
    assert_eq!(sooner.id, long.id);
    assert!(left().await.unwrap() <= 600);
}

#[tokio::test]
async fn whoever_does_not_wait_for_the_guest_overtakes() {
    for (waits, forced) in [
        (PowerVerb::Stop, PowerVerb::Restart),
        (PowerVerb::Restart, PowerVerb::Stop),
    ] {
        let world = World::new();
        let node = world.boot().await;
        let (vm, waiting) = waiting(&world, &node, waits).await;
        let forced = begin(&node, vm, forced, FORCED).await;
        assert_ne!(forced.id, waiting.id);
        let problem = node.finished(&waiting).await.error.unwrap();
        assert_eq!(problem.code, ProblemCode::Conflict);
        let took = format!("a {} took its place", forced.kind);
        assert!(problem.detail.contains(&took), "{problem}");
        assert_eq!(node.finished(&forced).await.error, None);
        let status = node.vm(vm).await.status;
        let runs = forced.kind == OpKind::Restart;
        let phase = if runs {
            VmPhase::Running
        } else {
            VmPhase::Stopped
        };
        assert_eq!(status.phase, phase);
        assert_eq!(status.desired_power == DesiredPower::Running, runs);
        assert_eq!(status.conditions, []);
    }
}

#[tokio::test]
async fn a_stop_that_gave_way_makes_no_restart_slower() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({ "runStrategy": "always" })).await);
    for _ in 0..3 {
        wait_for_guest(&world, &node, vm, PowerVerb::Stop).await;
        let restart = begin(&node, vm, PowerVerb::Restart, FORCED).await;
        assert_eq!(node.finished(&restart).await.error, None);
    }
    world.host.fake.exit(&vm, 1).unwrap();
    let restart_at = node.eventually("the node saw the end", async || {
        node.vm(vm).await.status.restart_at
    });
    let wait = restart_at.await.saturating_sub(world.clock.now());
    assert!(wait.0 <= 1_000, "{wait}");
}

#[tokio::test]
async fn a_deletion_that_does_not_wait_overtakes_everything() {
    for waits in [None, Some(PowerVerb::Stop), Some(PowerVerb::Restart)] {
        let world = World::new();
        let node = world.boot().await;
        let (vm, _) = match waits {
            Some(verb) => waiting(&world, &node, verb).await,
            None => {
                let vm = id(&node.create("web", json!({})).await);
                world.host.deaf.store(true, Ordering::SeqCst);
                let permit = node.on("vm.delete", vm).await;
                let patient = node.vms.delete(&permit, DeleteOptions::default());
                let patient = patient.await.unwrap();
                let waits = async || (!node.now(&patient).await.steps.is_empty()).then_some(());
                node.eventually("the guest was asked", waits).await;
                (vm, patient)
            }
        };
        let options = DeleteOptions {
            power_off: true,
            ..DeleteOptions::default()
        };
        let permit = node.on("vm.delete", vm).await;
        let deleted = node.vms.delete(&permit, options).await.unwrap();
        assert_eq!(node.finished(&deleted).await.error, None);
        assert_eq!(node.vms.list(&node.admin()).await.unwrap(), []);
    }
}

#[tokio::test]
async fn a_stop_goes_on_when_the_deletion_of_a_protected_vm_is_refused() {
    let world = World::new();
    let node = world.boot().await;
    let spec = json!({ "runStrategy": "manual", "protected": true });
    let (vm, stop) = waiting_as(&world, &node, PowerVerb::Stop, spec).await;
    let options = DeleteOptions {
        power_off: true,
        ..DeleteOptions::default()
    };
    let permit = node.on("vm.delete", vm).await;
    let refused = node.vms.delete(&permit, options).await.unwrap_err();
    assert!(refused.detail.contains("protected"), "{refused:?}");
    assert_eq!(node.now(&stop).await.state, OpState::Running);
}

#[tokio::test]
async fn a_stop_goes_on_when_a_restart_is_refused() {
    let world = World::new();
    let old = world.boot().await;
    let vm = id(&old.create("web", json!({ "runStrategy": "manual" })).await);
    old.power(vm, PowerVerb::Start).await;
    let another = |row: &mut Value| row["definition"]["abi"]["platformRev"] = json!(77);
    old.rewrite(vm, another).await;
    world.host.update();
    let node = world.boot().await;
    let stop = wait_for_guest(&world, &node, vm, PowerVerb::Stop).await;
    let permit = node.on("vm.restart", vm).await;
    let restart = node.vms.power(&permit, PowerVerb::Restart, FORCED).await;
    assert_eq!(restart.unwrap_err().code, ProblemCode::AbiChanged);
    assert_eq!(node.now(&stop).await.state, OpState::Running);
}

#[tokio::test]
async fn a_deletion_that_overtakes_takes_only_the_vm_that_its_caller_saw() {
    let labels: Labels = serde_json::from_value(json!({ "keep": "yes" })).unwrap();
    for changed in [false, true] {
        let world = World::new();
        let node = world.boot().await;
        let (vm, _) = waiting(&world, &node, PowerVerb::Stop).await;
        let options = DeleteOptions {
            power_off: true,
            write: WriteOptions {
                if_match: Some(node.vm(vm).await.metadata.resource_version),
                ..WriteOptions::default()
            },
            ..DeleteOptions::default()
        };
        let permit = node.on("vm.delete", vm).await;
        // One of them holds the look of the node, the other one the stop.
        let gates = [(); 2].map(|()| world.host.hold_next(is_look));
        for gate in &gates {
            gate.reached.notified().await;
        }
        let deletion = tokio::spawn({
            let vms = node.vms.clone();
            async move { vms.delete(&permit, options).await }
        });
        // Long enough for the deletion to look at the VM and to ask the stop to give way.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        if changed {
            let labels = PatchVm {
                switch_backend: None,
                labels: Some(labels.clone()),
                ..PatchVm::default()
            };
            let permit = node.on("vm.patch", vm).await;
            let patched = node.vms.patch(&permit, labels, WriteOptions::default());
            patched.await.unwrap();
        }
        for gate in &gates {
            gate.open.notify_one();
        }
        let deletion = deletion.await.unwrap();
        if changed {
            let refused = deletion.unwrap_err().code;
            assert_eq!(refused, ProblemCode::PreconditionFailed);
            assert_eq!(node.vm(vm).await.metadata.labels, labels);
        } else {
            let deletion = node.finished(&deletion.unwrap()).await;
            assert_eq!(deletion.error, None);
        }
    }
}

#[tokio::test]
async fn a_stop_says_until_when_it_waits() {
    let world = World::new();
    let node = world.boot().await;
    let spec = json!({ "stop": { "gracefulTimeoutSeconds": 30 } });
    let vm = id(&node.create("web", spec).await);
    let permit = node.on("vm.stop", vm).await;
    let stop = (node.vms).power(&permit, PowerVerb::Stop, PowerOptions::default());
    let stop = node.finished(&stop.await.unwrap()).await;
    let [step] = &stop.steps[..] else {
        panic!("{stop:?}");
    };
    let until = step.started_at.after(Millis(30_000));
    assert_eq!(step.gives_up_at, Some(until));
}

#[tokio::test]
async fn an_operation_says_which_steps_it_took() {
    let world = World::new();
    let node = world.boot().await;
    let created = node.begin(node.new_id(), create("web", json!({}))).await;
    let operation = node.finished(&created.operation).await;
    let steps: Vec<_> = operation
        .steps
        .iter()
        .map(|step| step.name.as_str())
        .collect();
    assert_eq!(steps, ["image", "volumes", "apply", "start", "bringup"]);
    assert!(
        operation
            .steps
            .iter()
            .all(|step| step.state == OpState::Succeeded)
    );
}

#[tokio::test]
async fn events_say_what_happened_since() {
    let world = World::new();
    let node = world.boot().await;
    let admin = node.admin();
    node.create("early", json!({})).await;
    let query = |since, project: Option<&str>| EventQuery {
        project: project.map(name),
        since,
    };
    let mut news = node.vms.events(&admin, query(None, None)).await.unwrap();
    let mut elsewhere = node
        .vms
        .events(&admin, query(Some(0), Some("lab")))
        .await
        .unwrap();
    let vm = node.create("web", json!({})).await;
    let first = news.recv().await.unwrap();
    assert_eq!(
        (first.action, &first.id),
        (EventAction::Created, &vm.metadata.id)
    );
    assert_eq!(first.name, Some(name("web")));

    node.delete(id(&vm)).await;
    let last = loop {
        let event = news.recv().await.unwrap();
        if event.action == EventAction::Deleted {
            break event;
        }
    };
    assert_eq!(last.id, vm.metadata.id);
    let mut all = node.vms.events(&admin, query(Some(0), None)).await.unwrap();
    for seq in 1..=last.seq {
        assert_eq!(all.recv().await.unwrap().seq, seq);
    }
    assert!(elsewhere.try_recv().is_err());
}

/// Whoever may read a VM gets both digests, and could try every short password against them.
#[tokio::test]
async fn no_digest_confirms_a_guess_of_the_user_data() {
    let world = World::new();
    let node = world.boot().await;
    let digests = async |vm: &Vm| {
        let vm = node.vm(id(vm)).await;
        let mut records = node.vms.records().await.unwrap().into_iter();
        let record = records.find_map(|record| {
            let record = record.peek_unverified().unwrap();
            (record.vm == id(&vm)).then_some(record)
        });
        let digest = vm.status.user_data_digest;
        (digest, record.unwrap().spec_hash, vm.spec)
    };
    let guess = "password: secret";
    let spec = json!({ "cloudInit": { "userData": guess } });
    let web = node.create("web", spec.clone()).await;
    let (first, recorded, stored) = digests(&web).await;
    assert_eq!(
        stored.cloud_init.as_ref().unwrap().user_data.as_deref(),
        Some(guess)
    );
    assert_ne!(first.unwrap(), Blake3::of(guess.as_bytes()));
    assert_ne!(recorded, spec_hash(&CompleteSpec::built_in(stored.clone())));

    // Somebody could also compare it with a VM of his own.
    let mine = digests(&node.create("mine", spec).await).await;
    assert_eq!(mine.2, stored);
    assert_ne!((mine.0, mine.1), (first, recorded));
    assert!(mine.0 != first && mine.1 != recorded);

    // They still tell that something changed, and what it is after that.
    let change = json!({ "cloudInit": { "userData": "password: other" } });
    let options = WriteOptions::default();
    node.patch(id(&web), change, options.clone()).await.unwrap();
    let (second, after, _) = digests(&web).await;
    assert!(second.is_some() && second != first && after != recorded);
    let back = json!({ "cloudInit": { "userData": guess } });
    node.patch(id(&web), back, options.clone()).await.unwrap();
    assert_eq!(digests(&web).await, (first, recorded, stored));
    let none = json!({ "cloudInit": { "userData": null } });
    node.patch(id(&web), none, options).await.unwrap();
    assert_eq!(digests(&web).await.0, None);
}

#[tokio::test]
async fn a_node_tells_others_which_vms_it_has() {
    let world = World::new();
    let node = world.boot().await;
    let vm = node.create("web", json!({})).await;
    let [record] = &node.vms.records().await.unwrap()[..] else {
        panic!("not one record");
    };
    let own_key = node.deps.node.signer.public();
    let verified = record.clone().verify(&own_key).unwrap().into_inner();
    assert_eq!((verified.vm, verified.node), (id(&vm), node.me()));
    let before = verified.spec_hash;
    let change = json!({ "ttlSeconds": 60 });
    node.patch(id(&vm), change, WriteOptions::default())
        .await
        .unwrap();
    let record = node.vms.records().await.unwrap().remove(0);
    assert_ne!(record.peek_unverified().unwrap().spec_hash, before);

    let roster = node.deps.late.fleet().unwrap().roster();
    let peer = Principal::Node { node: node.me() };
    let context = roster.auth(node.me(), node.deps.clock.now());
    let target = Target::node(node.me(), roster.facts());
    let permit = node.permit_for(&context, &peer, "noderpc.locate", &target, &[], None);
    for (vm, project, held) in [
        ("web", "default", 1),
        ("web", "lab", 0),
        (vm.metadata.id.as_str(), "lab", 1),
        ("other", "default", 0),
    ] {
        let request = LocateRequest {
            vm: vm.parse().unwrap(),
            project: name(project),
        };
        let reply = node.vms.held(&permit, request).await.unwrap();
        assert_eq!(reply.records.len(), held, "{vm} in {project}");
    }
}

#[tokio::test]
async fn a_permit_reaches_only_its_own_vm_and_operation() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", temporary()).await);
    let other = id(&node.create("other", temporary()).await);
    let read = node.on("vm.get", vm).await;
    let refused = node.vms.delete(&read, DeleteOptions::default()).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::Forbidden);

    let permit = by_itself(&node, vm).await;
    let operation = node
        .vms
        .delete(&permit, DeleteOptions::default())
        .await
        .unwrap();
    assert_eq!(operation.vm, Some(vm));
    node.finished(&operation).await;
    assert_eq!(node.vm(other).await.status.phase, VmPhase::Running);
}

#[tokio::test]
async fn a_guest_cannot_delete_a_vm_that_its_owner_has_just_kept() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", temporary()).await);
    let permit = by_itself(&node, vm).await;
    let kept = json!({ "onExpire": "stop", "ttlSeconds": null });
    node.patch(vm, kept, WriteOptions::default()).await.unwrap();
    let refused = node.vms.delete(&permit, DeleteOptions::default()).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::Conflict);
    assert_eq!(node.vm(vm).await.status.phase, VmPhase::Running);
}

#[tokio::test]
async fn a_vm_is_kept_although_its_guest_is_deleting_it() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", temporary()).await);
    let permit = by_itself(&node, vm).await;
    // The node looks at its VMs by itself too, so its own look is held first.
    let own = world.host.hold_a_look().await;
    let look = world.host.hold_next(common::is_look);
    let deletion = tokio::spawn({
        let vms = node.vms.clone();
        async move { vms.delete(&permit, DeleteOptions::default()).await }
    });
    look.reached.notified().await;
    let kept = json!({ "onExpire": "stop", "ttlSeconds": null });
    node.patch(vm, kept, WriteOptions::default()).await.unwrap();
    look.open.notify_one();
    own.open.notify_one();
    let refused = deletion.await.unwrap();
    assert_eq!(refused.unwrap_err().code, ProblemCode::Conflict);
    assert_eq!(node.vm(vm).await.status.phase, VmPhase::Running);
}

/// The guests can take the space that the store keeps back as soon as somebody uses it.
#[tokio::test]
async fn only_what_makes_room_is_written_on_a_full_disk() {
    let world = World::new();
    let node = world.boot().await;
    let web = id(&node.create("web", json!({ "protected": true })).await);
    let db = json!({ "protected": false, "disks": { "data": { "source": "blank", "size": 1 } } });
    let db = id(&node.create("db", db).await);
    let ends = json!({ "ttlSeconds": 3600, "onExpire": "stop" });
    let ends = id(&node.create("ends", ends).await);
    world.store.fill_disk().await.unwrap();

    let larger = json!({ "memory": { "mib": 512 } });
    let refused = node.patch(web, larger, WriteOptions::default()).await;
    assert!(refused.unwrap_err().detail.contains("disk is full"));
    node.power(web, PowerVerb::Stop).await;
    let permit = node.on("vm.start", web).await;
    let start = (node.vms).power(&permit, PowerVerb::Start, PowerOptions::default());
    assert!(start.await.unwrap_err().detail.contains("disk is full"));
    let unprotected = json!({ "protected": false });
    let options = WriteOptions::default();
    node.patch(web, unprotected, options).await.unwrap();
    node.delete(web).await;

    let permit = node.on("vm.delete", db).await;
    let options = DeleteOptions {
        keep_volumes: true,
        ..DeleteOptions::default()
    };
    let deleted = node.vms.delete(&permit, options).await.unwrap();
    assert_eq!(node.finished(&deleted).await.error, None);
    world.clock.pass(Millis(3_700_000));
    node.settled(ends, VmPhase::Stopped).await;
}

/// Of a VM that is deleted at its end.
fn temporary() -> Value {
    json!({ "onExpire": "delete", "ttlSeconds": 3600, "protected": false })
}

/// What a guest gets that asks for the deletion of its own VM.
async fn by_itself(node: &Node, vm: VmId) -> Permit {
    let target = node.vms.target(&VmRef::Id(vm), &name("default")).await;
    let target = target.unwrap();
    let guest = Principal::Workload(WorkloadId {
        vm,
        incarnation: target.incarnation.unwrap(),
        node: node.me(),
        project: node.project("default"),
        chain: target.chain.unwrap(),
    });
    let itself = Target::workload(vm, node.me(), target.incarnation, target.temporary);
    let roster = node.deps.late.fleet().unwrap().roster();
    let context = roster.auth(node.me(), node.deps.clock.now());
    node.permit_for(&context, &guest, "self.delete", &itself, &[], None)
}

#[tokio::test]
async fn disks_can_outlive_their_vm() {
    let world = World::new();
    let node = world.boot().await;
    let image = world.storage.add_image("debian", 3);
    let mut body = create(
        "web",
        json!({ "disks": {
            "root": { "source": { "image": "debian" }, "size": 5 },
            "data": { "source": "blank", "size": 1 },
        } }),
    );
    body["pins"] = json!({ "debian": image });
    let created = node.begin(node.new_id(), body).await;
    node.finished(&created.operation).await;
    let vm = id(&created.vm);
    let permit = node.on("vm.delete", vm).await;
    let options = DeleteOptions {
        keep_volumes: true,
        ..DeleteOptions::default()
    };
    let operation = node.vms.delete(&permit, options).await.unwrap();
    assert_eq!(node.finished(&operation).await.error, None);
    // Each volume is a file and a record. The firmware's variables went with the VM.
    assert_eq!(world.leftovers().len(), 4, "{:?}", world.leftovers());

    let old = json!({ "disks": { "old": { "source": { "volume": "web-root" } } } });
    let rescue = id(&node.create("rescue", old).await);
    let resources = format!("{:?}", launches(&world).pop().unwrap().resources);
    assert!(resources.contains(&image.to_string()), "{resources}");
    node.delete(rescue).await;
    assert_eq!(world.leftovers().len(), 4, "{:?}", world.leftovers());
}

/// The settings of a system may name its network card by the address, or by the place that it has.
#[tokio::test]
async fn a_system_finds_its_network_card_in_the_next_vm() {
    let world = World::new();
    let node = world.boot().await;
    let blank = json!({ "source": "blank", "size": 1 });
    // The card sits between the disks, because the second one came later.
    let vm = id(&node
        .create("web", json!({ "disks": { "root": blank } }))
        .await);
    let more = json!({ "disks": { "data": blank } });
    node.patch(vm, more, WriteOptions::default()).await.unwrap();
    node.power(vm, PowerVerb::Restart).await;
    let known = card(&world, vm);
    keep_disks(&node, vm).await;

    let volume = |name: &str| json!({ "source": { "volume": name } });
    let disks = json!({ "root": volume("web-root"), "data": volume("web-data") });
    // Nobody has to know what the card was called.
    let spec = json!({ "disks": disks, "nics": { "eth0": {} } });
    let next = node.create("next", spec).await;
    assert_eq!(card(&world, id(&next)), known);
    assert!(known.ends_with(&next.status.nics[0].mac.to_string()));

    // The volumes outlive this one too, and what it was given stays with them.
    node.delete(id(&next)).await;
    let nics = json!({ "lan": { "mac": CHOSEN } });
    let spec = json!({ "disks": { "root": volume("web-root") }, "nics": nics });
    let chosen = id(&node.create("chosen", spec).await);
    node.delete(chosen).await;
    let spec = json!({ "disks": { "root": volume("web-root") } });
    let last = id(&node.create("last", spec).await);
    assert!(card(&world, last).ends_with(CHOSEN));
    node.delete(last).await;

    // It learns nothing from a run without one, and finds it when there is one again.
    let spec = json!({ "disks": { "root": volume("web-root") }, "nics": {} });
    for called in ["alone", "joined"] {
        let vm = id(&node.create(called, spec.clone()).await);
        if called == "joined" {
            let change = json!({ "nics": { "lan": {} } });
            let options = WriteOptions::default();
            node.patch(vm, change, options).await.unwrap();
            node.power(vm, PowerVerb::Restart).await;
            assert!(card(&world, vm).ends_with(CHOSEN));
        }
        node.delete(vm).await;
    }
}

const CHOSEN: &str = "52:54:00:12:34:56";

/// Each of them is alone in its network, so both can have the address.
#[tokio::test]
async fn a_system_finds_its_network_card_also_if_its_former_vm_is_still_there() {
    let world = World::new();
    let node = world.boot().await;
    let blank = json!({ "source": "blank", "size": 1 });
    let from = |name: &str| json!({ "source": { "volume": name } });
    let mut known = Vec::new();
    for system in ["a", "b"] {
        node.add_volume(system, 1).await;
        let spec = json!({ "disks": { "root": from(system) } });
        let vm = id(&node.create(system, spec).await);
        known.push(card(&world, vm));
        // It goes on with another system.
        let other = json!({ "disks": { "root": null, "new": blank } });
        node.patch(vm, other, WriteOptions::default())
            .await
            .unwrap();
        node.power(vm, PowerVerb::Restart).await;
        assert_eq!(card(&world, vm), known[known.len() - 1]);
    }
    let vm = id(&node
        .create("next", json!({ "disks": { "root": from("a") } }))
        .await);
    assert_eq!(card(&world, vm), known[0]);

    // The VM finds the card of each system that it boots, there and back.
    for (disks, card_of) in [
        (json!({ "root": null, "other": from("b") }), 1),
        (json!({ "other": null, "third": from("a") }), 0),
        (
            json!({ "rescue": { "source": { "volume": "b" }, "bootOrder": 1 } }),
            1,
        ),
        (json!({ "rescue": null }), 0),
    ] {
        let change = json!({ "disks": disks });
        let options = WriteOptions::default();
        node.patch(vm, change, options).await.unwrap();
        // Until then the guest goes on with the one that it has.
        let shown = node.vm(vm).await.status.nics[0].mac.to_string();
        assert!(known[1 - card_of].ends_with(&shown), "{disks}");
        node.power(vm, PowerVerb::Restart).await;
        assert_eq!(card(&world, vm), known[card_of], "{disks}");
        let shown = node.vm(vm).await.status.nics[0].mac.to_string();
        assert!(known[card_of].ends_with(&shown), "{disks}");
    }
}

/// It would not find the card any more when it boots again.
#[tokio::test]
async fn a_vm_keeps_its_network_card_while_it_keeps_its_own_system() {
    let world = World::new();
    let node = world.boot().await;
    let blank = json!({ "source": "blank", "size": 1 });
    let vm = async |name| {
        let spec = json!({ "disks": { "root": blank } });
        id(&node.create(name, spec).await)
    };
    let (old, vm) = (vm("old").await, vm("web").await);
    let old_known = card(&world, old);
    keep_disks(&node, old).await;
    let known = card(&world, vm);
    let rescue = json!({ "source": { "volume": "old-root" }, "bootOrder": 1 });
    let rescue = json!({ "disks": { "rescue": rescue } });
    let options = WriteOptions::default();
    node.patch(vm, rescue, options).await.unwrap();
    node.power(vm, PowerVerb::Restart).await;
    assert_eq!(card(&world, vm), known);
    // And each system still knows its own.
    keep_disks(&node, vm).await;
    let next_card = async |name: &str, volume: &str| {
        let root = json!({ "source": { "volume": volume } });
        let spec = json!({ "disks": { "root": root } });
        let next = id(&node.create(name, spec).await);
        let known = card(&world, next);
        node.delete(next).await;
        known
    };
    assert_eq!(next_card("web-2", "web-root").await, known);
    assert_eq!(next_card("old-2", "old-root").await, old_known);

    // Unless cloud-init tells it about the card, or it knows none yet.
    node.add_volume("fresh", 1).await;
    for (called, volume, cloud_init) in [
        ("told", "old-root", json!({})),
        ("installed", "fresh", json!(null)),
    ] {
        let spec = json!({ "disks": { "root": blank }, "cloudInit": cloud_init });
        let vm = id(&node.create(called, spec).await);
        let other = json!({ "source": { "volume": volume }, "bootOrder": 1 });
        let change = json!({ "disks": { "other": other } });
        let options = WriteOptions::default();
        node.patch(vm, change, options).await.unwrap();
        node.power(vm, PowerVerb::Restart).await;
        let known = card(&world, vm);
        node.delete(vm).await;
        assert_eq!(next_card("next", volume).await, known, "{called}");
    }
}

#[tokio::test]
async fn only_the_vm_that_a_system_ran_in_gives_it_a_network_card() {
    let world = World::new();
    let node = world.boot().await;
    let blank = json!({ "source": "blank", "size": 1 });
    let vm = id(&node
        .create("web", json!({ "disks": { "root": blank } }))
        .await);
    let known = card(&world, vm);
    // The guest never sees this one.
    let change = json!({ "nics": { "lan": { "mac": CHOSEN } } });
    let options = WriteOptions::default();
    node.patch(vm, change, options).await.unwrap();
    keep_disks(&node, vm).await;

    let old = json!({ "source": { "volume": "web-root" } });
    let chosen = json!({ "lan": { "mac": CHOSEN } });
    // Somebody repairs it from another system.
    let disks = json!({ "root": blank, "old": old });
    let rescue = json!({ "disks": disks, "nics": chosen });
    // Nobody starts this one.
    let halted = json!({ "disks": { "root": old }, "nics": chosen, "runStrategy": "halted" });
    for (called, spec) in [("rescue", rescue), ("halted", halted)] {
        let vm = id(&node.create(called, spec).await);
        node.delete(vm).await;
    }
    // This one gets the system after its last start.
    let vm = id(&node.create("late", json!({ "nics": chosen })).await);
    node.power(vm, PowerVerb::Stop).await;
    let change = json!({ "disks": { "root": old } });
    let options = WriteOptions::default();
    node.patch(vm, change, options).await.unwrap();
    node.delete(vm).await;

    let next = node
        .create("next", json!({ "disks": { "root": old } }))
        .await;
    assert_eq!(card(&world, id(&next)), known);
}

/// Neither a volume beside the system nor two systems of others in a row take the card away.
#[tokio::test]
async fn a_vm_changes_its_network_card_only_with_its_system() {
    let world = World::new();
    let node = world.boot().await;
    let blank = json!({ "source": "blank", "size": 1 });
    let from = |name: &str| json!({ "source": { "volume": name } });
    for called in ["a", "b"] {
        let vm = node.create(called, json!({ "disks": { "root": blank } }));
        keep_disks(&node, id(&vm.await)).await;
    }
    let changes = async |vm, disks: Value| {
        let change = json!({ "disks": disks });
        let options = WriteOptions::default();
        node.patch(vm, change, options).await.unwrap();
        node.power(vm, PowerVerb::Restart).await;
        card(&world, vm)
    };

    // The machine tries the disks in the order in which they came, and not by their names.
    node.add_volume("os", 1).await;
    let spec = json!({ "disks": { "os": from("os") } });
    let vm = id(&node.create("named", spec).await);
    let known = card(&world, vm);
    assert_eq!(changes(vm, json!({ "data": from("a-root") })).await, known);
    node.delete(vm).await;

    let spec = json!({ "disks": { "root": blank } });
    let vm = id(&node.create("web", spec).await);
    let known = card(&world, vm);
    let rescue = |name: &str| json!({ "source": { "volume": name }, "bootOrder": 1 });
    for disks in [
        json!({ "first": rescue("a-root") }),
        json!({ "first": null, "second": rescue("b-root") }),
        json!({ "second": null }),
    ] {
        assert_eq!(changes(vm, disks.clone()).await, known, "{disks}");
    }
}

/// The system has seen another VM since.
#[tokio::test]
async fn a_former_vm_says_nothing_more_about_a_system() {
    let world = World::new();
    let node = world.boot().await;
    node.add_volume("system", 1).await;
    let disks = json!({ "root": { "source": { "volume": "system" } } });
    let spec = json!({ "disks": disks });
    let former = id(&node.create("former", spec.clone()).await);
    node.power(former, PowerVerb::Stop).await;
    let other = json!({ "disks": { "root": null, "new": { "source": "blank", "size": 1 } } });
    let patch = async |change| {
        let options = WriteOptions::default();
        node.patch(former, change, options).await.unwrap();
    };
    patch(other).await;
    let nics = json!({ "lan": { "mac": CHOSEN } });
    let chosen = json!({ "disks": disks, "nics": nics });
    node.delete(id(&node.create("chosen", chosen).await)).await;
    patch(json!({ "memory": { "mib": 256 } })).await;
    // Not even if it gets the system back, as long as it does not run it.
    patch(json!({ "disks": { "new": null, "system": disks["root"] } })).await;
    node.delete(former).await;
    let next = id(&node.create("next", spec).await);
    assert!(card(&world, next).ends_with(CHOSEN));
}

/// What was given to it for another system goes when that one does, although neither has started.
#[tokio::test]
async fn a_vm_that_gets_its_own_system_back_has_the_network_card_of_that() {
    let world = World::new();
    let node = world.boot().await;
    let blank = json!({ "source": "blank", "size": 1 });
    let from = |name: &str| json!({ "source": { "volume": name } });
    let spec = json!({ "disks": { "root": blank } });
    keep_disks(&node, id(&node.create("old", spec.clone()).await)).await;
    // As the disk that the guest still has, and as the volume that it is by now.
    for (called, is_off, back) in [("web", false, blank.clone()), ("db", true, from("db-root"))] {
        let vm = id(&node.create(called, spec.clone()).await);
        let known = card(&world, vm);
        if is_off {
            node.power(vm, PowerVerb::Stop).await;
        }
        for disks in [
            json!({ "root": null, "sys": from("old-root") }),
            json!({ "root": back, "sys": null }),
        ] {
            let change = json!({ "disks": disks });
            let options = WriteOptions::default();
            node.patch(vm, change, options).await.unwrap();
        }
        let shown = node.vm(vm).await.status.nics[0].mac.to_string();
        assert!(known.ends_with(&shown), "{called}");
        let verb = if is_off {
            PowerVerb::Start
        } else {
            PowerVerb::Restart
        };
        node.power(vm, verb).await;
        assert_eq!(card(&world, vm), known, "{called}");
    }
}

/// The next VM that boots from the volume has the network card that the system on it knows.
async fn next_card(world: &World, node: &Node, called: &str, volume: &str) -> String {
    let root = json!({ "source": { "volume": volume } });
    let next = json!({ "disks": { "root": root } });
    let next = id(&node.create(called, next).await);
    let card = card(world, next);
    node.delete(next).await;
    card
}

/// The cards belonged to the system that is gone, and the other one never heard of them.
#[tokio::test]
async fn a_vm_that_loses_its_own_system_has_the_network_card_of_the_one_that_stays() {
    let world = World::new();
    let node = world.boot().await;
    let blank = json!({ "source": "blank", "size": 1 });
    let old = id(&node
        .create("old", json!({ "disks": { "root": blank } }))
        .await);
    let known = card(&world, old);
    keep_disks(&node, old).await;
    for (called, nic) in [("web", json!({})), ("db", json!({ "mac": CHOSEN }))] {
        let spec = json!({ "disks": { "root": blank }, "nics": { "lan": nic } });
        let vm = id(&node.create(called, spec).await);
        let own = card(&world, vm);
        let rescue = json!({ "source": { "volume": "old-root" }, "bootOrder": 1 });
        for (disks, is_known) in [
            (json!({ "rescue": rescue }), false),
            (json!({ "root": null }), called == "web"),
        ] {
            let change = json!({ "disks": disks });
            let options = WriteOptions::default();
            node.patch(vm, change, options).await.unwrap();
            node.power(vm, PowerVerb::Restart).await;
            let expected = if is_known { &known } else { &own };
            assert_eq!(card(&world, vm), *expected, "{called}: {disks}");
        }
        node.delete(vm).await;
        assert_eq!(
            next_card(&world, &node, "next", "old-root").await,
            known,
            "{called}"
        );
    }
}

#[tokio::test]
async fn a_system_keeps_its_network_card_through_a_run_without_one() {
    let world = World::new();
    let node = world.boot().await;
    let blank = json!({ "source": "blank", "size": 1 });
    let vm = id(&node
        .create("web", json!({ "disks": { "root": blank } }))
        .await);
    let known = card(&world, vm);
    let restart_with = async |nic: Value| {
        let change = json!({ "nics": { "lan": nic } });
        let options = WriteOptions::default();
        node.patch(vm, change, options).await.unwrap();
        node.power(vm, PowerVerb::Restart).await;
    };
    restart_with(json!(null)).await;
    assert_eq!(node.vm(vm).await.status.nics, []);
    restart_with(json!({})).await;
    assert_eq!(card(&world, vm), known);
    restart_with(json!(null)).await;
    keep_disks(&node, vm).await;
    assert_eq!(next_card(&world, &node, "next", "web-root").await, known);
}

#[tokio::test]
async fn a_system_does_not_answer_for_the_network_card_of_another_one() {
    let world = World::new();
    let node = world.boot().await;
    let blank = json!({ "source": "blank", "size": 1 });
    let vm = id(&node
        .create("web", json!({ "disks": { "root": blank } }))
        .await);
    let known = card(&world, vm);
    node.add_volume("os", 1).await;
    let rescue = json!({ "source": { "volume": "os" }, "bootOrder": 1 });
    let change = json!({ "disks": { "rescue": rescue }, "nics": { "lan": { "mac": CHOSEN } } });
    let options = WriteOptions::default();
    node.patch(vm, change, options).await.unwrap();
    node.power(vm, PowerVerb::Restart).await;
    assert_ne!(card(&world, vm), known);
    keep_disks(&node, vm).await;
    assert_eq!(next_card(&world, &node, "next", "web-root").await, known);
}

#[tokio::test]
async fn a_system_keeps_the_network_card_of_a_run_that_an_earlier_roostd_did_not_note() {
    let world = World::new();
    let node = world.boot().await;
    let blank = json!({ "source": "blank", "size": 1 });
    let spec = json!({ "disks": { "root": blank } });
    let vm = id(&node.create("web", spec).await);
    let known = card(&world, vm);
    node.power(vm, PowerVerb::Stop).await;
    node.rewrite(vm, |row| row["ran"] = json!(null)).await;
    // The guest never sees this one.
    let change = json!({ "nics": { "lan": { "mac": CHOSEN } } });
    let options = WriteOptions::default();
    node.patch(vm, change, options).await.unwrap();
    keep_disks(&node, vm).await;
    let root = json!({ "source": { "volume": "web-root" } });
    let next = json!({ "disks": { "root": root } });
    let next = id(&node.create("next", next).await);
    assert_eq!(card(&world, next), known);
}

/// The host can start a VM while there is no roostd, and an earlier roostd noted less.
#[test]
fn a_system_finds_the_network_card_of_a_run_that_nobody_saw() {
    let world = World::new();
    let blank = json!({ "source": "blank", "size": 1 });
    let spec = json!({ "disks": { "root": blank } });
    let (running, down, noted_less, first_run) = roostd(async {
        let node = world.boot().await;
        let running = id(&node.create("web", spec.clone()).await);
        let known = card(&world, running);
        let down = id(&node.create("db", spec.clone()).await);
        node.power(down, PowerVerb::Stop).await;
        let before = record(&node, down).await;
        let first_run = before["lastRun"].clone();
        let change = json!({ "nics": { "lan": { "mac": CHOSEN } } });
        let options = WriteOptions::default();
        node.patch(down, change, options).await.unwrap();
        node.power(down, PowerVerb::Start).await;
        node.power(down, PowerVerb::Stop).await;
        let noted_less = id(&node.create("mail", spec.clone()).await);
        let of_mail = card(&world, noted_less);
        node.power(noted_less, PowerVerb::Stop).await;
        for vm in [running, noted_less] {
            node.rewrite(vm, |row| row["ran"] = json!(null)).await;
        }
        node.rewrite(down, move |row| {
            for field in ["lastRun", "lastStop", "ran"] {
                row[field] = before[field].clone();
            }
        })
        .await;
        ((running, known), down, (noted_less, of_mail), first_run)
    });

    roostd(async {
        let node = world.boot().await;
        node.eventually("the node has looked at both", async || {
            let seen = record(&node, down).await["lastRun"] != first_run;
            let ran = &record(&node, running.0).await["ran"];
            (seen && !ran.is_null()).then_some(())
        })
        .await;
        for (vm, name, expected) in [
            (running.0, "web", &*running.1),
            (down, "db", CHOSEN),
            (noted_less.0, "mail", &*noted_less.1),
        ] {
            keep_disks(&node, vm).await;
            let (next, volume) = (format!("{name}-2"), format!("{name}-root"));
            let next = next_card(&world, &node, &next, &volume).await;
            assert!(next.ends_with(expected), "{name}");
        }
    });
}

/// Its disk is a volume since, but no other VM had it.
#[tokio::test]
async fn a_vm_whose_deletion_failed_still_tells_which_network_card_it_has() {
    let world = World::new();
    let node = world.boot().await;
    let blank = json!({ "source": "blank", "size": 1 });
    let disks = json!({ "root": blank, "scratch": blank });
    let vm = id(&node.create("web", json!({ "disks": disks })).await);
    *world.storage.unkeepable.lock().unwrap() = Some(name("web-scratch"));
    let permit = node.on("vm.delete", vm).await;
    let options = DeleteOptions {
        keep_volumes: true,
        ..DeleteOptions::default()
    };
    let operation = node.vms.delete(&permit, options).await.unwrap();
    assert!(node.finished(&operation).await.error.is_some());

    let change = json!({ "nics": { "lan": { "mac": CHOSEN } } });
    let options = WriteOptions::default();
    node.patch(vm, change, options).await.unwrap();
    node.power(vm, PowerVerb::Restart).await;
    node.delete(vm).await;
    let root = json!({ "source": { "volume": "web-root" } });
    let next = json!({ "disks": { "root": root } });
    let next = id(&node.create("next", next).await);
    assert!(card(&world, next).ends_with(CHOSEN));
}

/// What the node wrote down about the VM.
async fn record(node: &Node, vm: VmId) -> Value {
    let (tell, row) = tokio::sync::oneshot::channel();
    node.rewrite(vm, |row| tell.send(row.clone()).unwrap())
        .await;
    row.await.unwrap()
}

async fn keep_disks(node: &Node, vm: VmId) {
    let permit = node.on("vm.delete", vm).await;
    let options = DeleteOptions {
        keep_volumes: true,
        ..DeleteOptions::default()
    };
    let operation = node.vms.delete(&permit, options).await.unwrap();
    assert_eq!(node.finished(&operation).await.error, None);
}

#[tokio::test]
async fn a_broken_disk_keeps_no_vm_from_the_other_pools() {
    let world = World::new();
    let node = world.boot().await;
    let broken = world.storage.add_pool("attic").await;
    world.storage.add_pool("shed").await;
    let volumes = world.host.paths().volumes(&broken);
    let place = volumes.parent().unwrap();
    std::fs::remove_dir_all(place).unwrap();
    // Every access fails, as it does with an I/O error.
    std::os::unix::fs::symlink(place, place).unwrap();

    let on = |pool: &str| {
        let disk = json!({ "source": "blank", "size": 1, "storage": pool });
        json!({ "disks": { "root": disk } })
    };
    node.create("web", on("shed")).await;
    let body = create("db", on("attic"));
    let refused = node.reserve(node.new_id(), &body).await.unwrap();
    let ReserveReply::Refuse(refusal) = refused else {
        panic!("{refused:?}");
    };
    let why = "the storage pool attic cannot be used now: ";
    assert!(refusal.reason.starts_with(why), "{refusal:?}");

    // Of a node that does not hear from its host, nobody may learn that it has no pools.
    for _ in 0..3 {
        let is_usage = |request: &HostRequest| {
            matches!(
                request,
                HostRequest::Storage(StorageRequest::Volume(VolumeOp::Usage { .. }))
            )
        };
        let lost = HostRefusal::new(RefusalKind::Io, "nobody answers");
        world.host.fake.refuse_next(is_usage, lost);
    }
    let unknown = node.admission.advert().await.unwrap_err();
    assert_eq!(unknown.detail, "nobody answers");
    let advert = node.admission.advert().await.unwrap();
    let facts = advert.peek_unverified().unwrap().facts().unwrap();
    let pools: Vec<_> = facts.storage.keys().map(|pool| pool.as_str()).collect();
    assert_eq!(pools, ["default", "shed"]);
}

/// Every volume with the VM that has it.
async fn volumes(world: &World, node: &Node) -> Vec<(String, Option<VmId>)> {
    let all = world.storage.volumes(&node.admin()).await.unwrap();
    let all = all.into_iter();
    all.map(|volume| (volume.metadata.name.to_string(), volume.status.attached_to))
        .collect()
}

#[tokio::test]
async fn a_disk_that_leaves_its_vm_becomes_a_volume() {
    let world = World::new();
    let node = world.boot().await;
    let spec = json!({ "disks": {
        "root": { "source": "blank", "size": 5 },
        "data": { "source": "blank", "size": 1 },
        "more": { "source": "blank", "size": 1 },
    } });
    let vm = id(&node.create("web", spec).await);
    let without = |disk: &str| json!({ "disks": { disk: null } });
    let trial = WriteOptions {
        dry_run: true,
        ..WriteOptions::default()
    };
    node.patch(vm, without("data"), trial).await.unwrap();
    assert_eq!(volumes(&world, &node).await, []);

    // The guest still writes to it.
    let options = WriteOptions::default;
    node.patch(vm, without("data"), options()).await.unwrap();
    let data = "web-data".to_owned();
    assert_eq!(volumes(&world, &node).await, [(data.clone(), Some(vm))]);
    node.power(vm, PowerVerb::Restart).await;
    assert_eq!(volumes(&world, &node).await, [(data.clone(), None)]);

    // The host is asked at once if the VM is down, and a change that it refuses takes nothing back.
    node.power(vm, PowerVerb::Stop).await;
    let refusal = HostRefusal::new(RefusalKind::Io, "the disk is full");
    let is_apply =
        |request: &HostRequest| matches!(request, HostRequest::Core(CoreRequest::Apply { .. }));
    world.host.fake.refuse_next(is_apply, refusal);
    let refused = node.patch(vm, without("more"), options()).await;
    assert_eq!(refused.unwrap_err().detail, "the disk is full");
    assert!(node.vm(vm).await.spec.disks.contains_key(&name("more")));
    let more = "web-more".to_owned();
    let expected = [(data.clone(), None), (more.clone(), Some(vm))];
    assert_eq!(volumes(&world, &node).await, expected);
    node.patch(vm, without("more"), options()).await.unwrap();
    let expected = [(data.clone(), None), (more, None)];
    assert_eq!(volumes(&world, &node).await, expected);

    node.delete(vm).await;
    let left = world.leftovers();
    assert_eq!(left.len(), 4, "two files and their records: {left:?}");
    let old = json!({ "disks": { "old": { "source": { "volume": data } } } });
    node.create("rescue", old).await;
}

/// Also if the VM has it back by then.
#[tokio::test]
async fn a_disk_that_became_a_volume_stays_when_its_vm_goes() {
    let world = World::new();
    let node = world.boot().await;
    let disks = json!({ "disks": {
        "data": { "source": "blank", "size": 1 },
        "root": { "source": "blank", "size": 5 },
    } });
    let without = json!({ "disks": { "data": null } });
    let options = WriteOptions::default;
    let free = |called: &str| (called.to_owned(), None);

    let vm = id(&node.create("web", disks.clone()).await);
    for change in [&without, &disks] {
        node.patch(vm, change.clone(), options()).await.unwrap();
    }
    let disks_now = node.vm(vm).await.status.disks;
    let stay = disks_now.iter().filter(|disk| disk.volume.is_some());
    assert!(stay.map(|disk| disk.name.as_str()).eq(["data"]));
    node.delete(vm).await;
    assert_eq!(volumes(&world, &node).await, [free("web-data")]);
    let left = world.leftovers();
    assert_eq!(left.len(), 2, "a file and its record: {left:?}");

    let vm = id(&node.create("db", disks).await);
    node.power(vm, PowerVerb::Stop).await;
    let refusal = HostRefusal::new(RefusalKind::Io, "the disk is full");
    let is_apply =
        |request: &HostRequest| matches!(request, HostRequest::Core(CoreRequest::Apply { .. }));
    world.host.fake.refuse_next(is_apply, refusal);
    node.patch(vm, without, options()).await.unwrap_err();
    assert!(node.vm(vm).await.spec.disks.contains_key(&name("data")));
    node.delete(vm).await;
    let expected = [free("web-data"), free("db-data")];
    assert_eq!(volumes(&world, &node).await, expected);
    let left = world.leftovers();
    assert_eq!(left.len(), 4, "two files and their records: {left:?}");
}

#[tokio::test]
async fn a_disk_that_comes_back_before_the_restart_is_the_one_from_before() {
    let world = World::new();
    let node = world.boot().await;
    let image = world.storage.add_image("debian", 3);
    let disks = json!({
        "data": { "source": "blank", "size": 2 },
        "root": { "source": { "image": "debian" }, "size": 5 },
    });
    let mut body = create("web", json!({ "disks": disks, "nics": { "lan": {} } }));
    body["pins"] = json!({ "debian": image });
    let created = node.begin(node.new_id(), body).await;
    node.finished(&created.operation).await;
    let vm = id(&created.vm);
    let resources = || format!("{:?}", launches(&world).pop().unwrap().resources);
    let hardware = || format!("{:?}", launches(&world).pop().unwrap().vmm);
    let (files, before) = (world.leftovers(), hardware());

    let options = WriteOptions::default;
    let without = json!({ "disks": { "data": null, "root": null }, "nics": { "lan": null } });
    node.patch(vm, without, options()).await.unwrap();
    let twice = json!({ "disks": {
        "data": disks["data"],
        "old": { "source": { "volume": "web-data" } },
    } });
    let refused = node.patch(vm, twice, options()).await.unwrap_err();
    assert!(refused.detail.contains("the same content"), "{refused:?}");
    let again = json!({ "disks": disks, "nics": { "lan": {} } });
    let back = node.patch(vm, again, options()).await;
    assert_eq!(back.unwrap().object.status.pending_restart, [""; 0]);
    node.power(vm, PowerVerb::Restart).await;
    assert!(resources().contains(&image.to_string()));
    assert_eq!(hardware(), before, "the guest finds them where they were");
    assert_eq!(world.leftovers(), files);
    let names = [("web-data", Some(vm)), ("web-root", Some(vm))];
    let names = names.map(|(name, vm)| (name.to_owned(), vm));
    assert_eq!(volumes(&world, &node).await, names);

    // It can have grown on the way, but nothing makes a disk smaller, so that is another one.
    let without = || json!({ "disks": { "data": null } });
    let data = |size: u64| json!({ "disks": { "data": { "source": "blank", "size": size } } });
    node.patch(vm, without(), options()).await.unwrap();
    node.patch(vm, data(3), options()).await.unwrap();
    assert_eq!(world.leftovers(), files);
    let volumes = world.storage.volumes(&node.admin()).await.unwrap();
    let sizes: Vec<_> = volumes.iter().map(|volume| volume.spec.size.0).collect();
    assert_eq!(sizes, [3, 5]);
    let data_file = volumes[0].status.id.to_string();
    let data_file = files.iter().filter(|path| path.contains(&data_file));
    let lengths = data_file.map(|path| std::fs::metadata(path).unwrap().len());
    assert_eq!(lengths.max(), Some(3 << 30));
    let root = json!({ "source": { "image": "debian" }, "size": 8 });
    for root in [Value::Null, root] {
        let change = json!({ "disks": { "root": root } });
        node.patch(vm, change, options()).await.unwrap();
    }
    let volumes = world.storage.volumes(&node.admin()).await.unwrap();
    assert_eq!(volumes[1].spec.size, GiB(8));
    node.patch(vm, without(), options()).await.unwrap();
    node.patch(vm, data(1), options()).await.unwrap();
    assert_eq!(world.leftovers().len(), files.len() + 2);
}

#[tokio::test]
async fn a_disk_that_comes_back_keeps_the_size_of_its_volume() {
    let world = World::new();
    let node = world.boot().await;
    let data = json!({ "source": "blank", "size": 2 });
    let spec = json!({ "disks": { "data": data }, "runStrategy": "manual" });
    let vm = id(&node.create("web", spec).await);
    node.power(vm, PowerVerb::Start).await;
    let without = json!({ "disks": { "data": null } });
    node.patch(vm, without, WriteOptions::default())
        .await
        .unwrap();

    let volumes = world.storage.volumes(&node.admin()).await.unwrap();
    let volume = volumes[0].status.id;
    let size = GiB(5);
    let growth = Growth {
        volume,
        size,
        is_on_image: false,
    };
    node.vms.grow_volume(growth, false).await.unwrap();
    let grow = VolumeOp::Grow { id: volume, size };
    world.host.call(grow.into()).await.unwrap();
    let storage = world.storage.clone();
    let write = world
        .store
        .write(move |tx| storage.has_grown(tx, volume, size));
    write.await.unwrap();

    let back = json!({ "disks": { "data": data } });
    let put = node.patch(vm, back, WriteOptions::default()).await.unwrap();
    assert_eq!(put.object.spec.disks[&name("data")].size, Some(size));
    assert_eq!(put.object.status.disks[0].volume, Some(volume));
    assert_eq!(put.object.status.disks[0].size, Some(size));
}

/// Its spec goes on saying how large the disk is.
#[tokio::test]
async fn a_volume_that_was_a_disk_grows_like_one() {
    let world = World::new();
    let node = world.boot().await;
    let digest = world.storage.add_image("debian", 3);
    let root = json!({ "source": { "image": format!("sha256:{digest}") }, "size": 5 });
    let spec = json!({ "disks": { "root": root }, "runStrategy": "manual" });
    let vm = id(&node.create("web", spec).await);
    node.power(vm, PowerVerb::Start).await;
    for root in [Value::Null, root] {
        let change = json!({ "disks": { "root": root } });
        let changed = node.patch(vm, change, WriteOptions::default());
        changed.await.unwrap();
    }
    let volumes = world.storage.volumes(&node.admin()).await.unwrap();
    let growth = Growth {
        volume: volumes[0].status.id,
        size: GiB(8),
        is_on_image: true,
    };
    node.vms.grow_volume(growth, false).await.unwrap();
    let grown = node.vm(vm).await;
    assert_eq!(grown.spec.disks[&name("root")].size, Some(GiB(8)));
    let (_, format) = &launched_disks(&world)[&DeviceSlot::disk(&name("root"))];
    assert!(matches!(format, VolumeFormat::Overlay { size, .. } if *size == GiB(8)));
    let volumes = world.storage.volumes(&node.admin()).await.unwrap();
    assert_eq!(volumes[0].spec.size, GiB(8));
}

#[tokio::test]
async fn a_deletion_that_cannot_keep_a_disk_leaves_the_vm_alone() {
    let world = World::new();
    let node = world.boot().await;
    let image = world.storage.add_image("debian", 3);
    let mut body = create(
        "web",
        json!({ "disks": {
            "data": { "source": "blank", "size": 1 },
            "root": { "source": { "image": "debian" }, "size": 5 },
        } }),
    );
    body["pins"] = json!({ "debian": image });
    let created = node.begin(node.new_id(), body).await;
    node.finished(&created.operation).await;
    let before = node.vm(id(&created.vm)).await;
    let vm = id(&before);

    *world.storage.unkeepable.lock().unwrap() = Some(name("web-root"));
    let permit = node.on("vm.delete", vm).await;
    let options = DeleteOptions {
        keep_volumes: true,
        ..DeleteOptions::default()
    };
    let operation = node.vms.delete(&permit, options).await.unwrap();
    let error = node.finished(&operation).await.error.unwrap();
    assert!(error.detail.contains("web-root"), "{error:?}");
    let after = node.vm(vm).await.status;
    assert_eq!(after.incarnation, before.status.incarnation);
    assert_eq!(after.desired_power, DesiredPower::Running);

    // The first disk is a volume now, and no longer the VM's to delete.
    node.delete(vm).await;
    let left = world.leftovers();
    assert_eq!(left.len(), 2, "a file and its record: {left:?}");
    let old = json!({ "disks": { "old": { "source": { "volume": "web-data" } } } });
    node.create("rescue", old).await;
}

#[tokio::test]
async fn starting_a_vm_that_runs_changes_nothing() {
    let world = World::new();
    let node = world.boot().await;
    let small = json!({ "memory": { "mib": 256 } });
    let vm = id(&node.create("web", small).await);
    let more = json!({ "memory": { "mib": 512 } });
    let before = node.patch(vm, more, WriteOptions::default()).await;
    let before = before.unwrap().object.status;
    assert_eq!(before.pending_restart, ["memory.mib"]);
    world.host.fake.refuse_next(
        |request| {
            let is_unit = |verb: &UnitVerb| matches!(verb, UnitVerb::ResetFailed | UnitVerb::Start);
            matches!(request, HostRequest::Core(CoreRequest::Unit { verb, .. }) if is_unit(verb))
        },
        HostRefusal::new(RefusalKind::Io, "systemd does not answer"),
    );
    let after = node.power(vm, PowerVerb::Start).await.status;
    assert_eq!(after.incarnation, before.incarnation);
    assert_eq!(after.pending_restart, before.pending_restart);
}

#[tokio::test]
async fn a_start_that_fails_gives_no_port_away() {
    let world = World::new();
    let node = world.boot().await;
    let fixed = {
        let anyone = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        anyone.local_addr().unwrap().port()
    };
    let spec = json!({
        "runStrategy": "manual",
        "nics": { "lan": { "forwards": {
            "any": { "guestPort": 22 },
            "fixed": { "guestPort": 80, "hostPort": fixed },
        } } },
    });
    let vm = node.create("web", spec).await;
    let before = vm.status.forwards.clone();
    let strangers = [
        node.occupy(before[0].host).await,
        node.occupy(before[1].host).await,
    ];
    let permit = node.on("vm.start", id(&vm)).await;
    let start = async || {
        let options = PowerOptions::default();
        node.vms.power(&permit, PowerVerb::Start, options).await
    };
    assert_eq!(start().await.unwrap_err().code, ProblemCode::Conflict);
    drop(strangers);

    for port in &before {
        assert!(!node.is_free(port.host.port()).await, "{port:?}");
    }
    // Another test may still hold one of them for a moment.
    let started = node
        .eventually("nobody holds the ports", async || match start().await {
            Err(problem) if problem.code == ProblemCode::Conflict => None,
            started => Some(started.unwrap()),
        })
        .await;
    assert_eq!(node.finished(&started).await.error, None);
    assert_eq!(node.vm(id(&vm)).await.status.forwards, before);
}

#[tokio::test]
async fn a_restart_does_not_undo_a_change_made_meanwhile() {
    let world = World::new();
    let node = world.boot().await;
    let small = json!({ "memory": { "mib": 256 } });
    let vm = id(&node.create("web", small).await);
    let permit = node.on("vm.restart", vm).await;
    // With the node's own look out of the way, the next one is that of the restart.
    let look = world.host.hold_a_look().await;
    let gate = world
        .host
        .hold_next(|request| matches!(request, HostRequest::Core(CoreRequest::UnitStates)));
    let options = PowerOptions::default();
    let restart = node.vms.power(&permit, PowerVerb::Restart, options);
    let change = async {
        gate.reached.notified().await;
        let more = json!({ "memory": { "mib": 512 } });
        node.patch(vm, more, WriteOptions::default()).await.unwrap();
        gate.open.notify_one();
    };
    let (restart, ()) = tokio::join!(restart, change);
    assert_eq!(node.finished(&restart.unwrap()).await.error, None);
    look.open.notify_one();
    let after = node.vm(vm).await;
    assert_eq!(after.spec.memory.mib, Some(MiB(512)));
    assert_eq!(after.status.pending_restart, Vec::<String>::new());
}

/// Whoever has just made a VM and wants to use it asks again until it is up.
#[tokio::test]
async fn a_stream_waits_for_an_operation_only_if_that_brings_the_vm_up() {
    let world = World::new();
    let node = world.boot().await;
    let refused = async |vm: VmId, request: StreamRequest| {
        let permit = node.on(request.op(), vm).await;
        node.vms.stream(&permit, request).await.err().unwrap()
    };
    let port = || StreamRequest::Connect { port: 22 };
    let holds_a_start = || {
        world.host.hold_next(|request| {
            let start = UnitVerb::Start;
            matches!(request, HostRequest::Core(CoreRequest::Unit { verb, .. }) if *verb == start)
        })
    };
    let vm = node.new_id();
    let gate = holds_a_start();
    let created = node.begin(vm, create("web", json!({}))).await;
    gate.reached.notified().await;
    let problem = refused(vm, port()).await;
    assert_eq!(problem.code, ProblemCode::Locked);
    assert!(problem.detail.contains("a create of the VM"), "{problem}");
    let console = StreamRequest::Console { replay_bytes: 0 };
    assert_eq!(refused(vm, console).await.code, ProblemCode::Conflict);
    gate.open.notify_one();
    assert_eq!(node.finished(&created.operation).await.error, None);

    node.power(vm, PowerVerb::Stop).await;
    assert_eq!(refused(vm, port()).await.code, ProblemCode::Conflict);
    let gate = holds_a_start();
    let start = begin(&node, vm, PowerVerb::Start, PowerOptions::default()).await;
    gate.reached.notified().await;
    let problem = refused(vm, port()).await;
    assert_eq!(problem.code, ProblemCode::Locked);
    assert!(problem.detail.contains("a start of the VM"), "{problem}");
    gate.open.notify_one();
    assert_eq!(node.finished(&start).await.error, None);
}

#[tokio::test]
async fn every_call_needs_the_permit_for_it() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    let read = node.on("vm.get", vm).await;
    let start = node.on("vm.start", vm).await;
    let vms = &node.vms;
    let write = WriteOptions::default;
    let mut refused = vec![
        ("get", vms.get(&start).await.err()),
        ("operation", vms.operation(&read).await.err()),
        ("unlock", vms.unlock(&read).await.err()),
        (
            "clone",
            vms.clone_vm(&read, node.a_clone("copy"), "1").await.err(),
        ),
        (
            "delete",
            vms.delete(&read, DeleteOptions::default()).await.err(),
        ),
    ];
    let put = PutVm {
        labels: Labels::default(),
        spec: VmSpec::default(),
    };
    refused.push(("put", vms.put(&read, put, write()).await.err()));
    let patch = PatchVm {
        switch_backend: None,
        labels: None,
        spec: None,
    };
    refused.push(("patch", vms.patch(&read, patch, write()).await.err()));
    for verb in [
        PowerVerb::Start,
        PowerVerb::Stop,
        PowerVerb::Restart,
        PowerVerb::Reset,
    ] {
        let power = vms.power(&read, verb, PowerOptions::default()).await;
        refused.push((verb.op(), power.err()));
    }
    for request in [
        StreamRequest::Console { replay_bytes: 0 },
        StreamRequest::Connect { port: 22 },
    ] {
        let op = request.op();
        refused.push((op, vms.stream(&read, request).await.err()));
    }
    refused.push(("log", vms.log(&read, false).await.err()));
    let locate = LocateRequest {
        vm: VmRef::Id(vm),
        project: name("default"),
    };
    refused.push(("held", vms.held(&read, locate).await.err()));
    for (call, problem) in refused {
        let code = problem.map(|problem| problem.code);
        assert_eq!(code, Some(ProblemCode::Forbidden), "{call}");
    }
}

#[tokio::test]
async fn a_vm_gets_another_name_and_stays_the_same_vm() {
    let world = World::new();
    let node = world.boot().await;
    let rename = async |vm: VmId, to: &str| {
        let permit = node.on("vm.rename", vm).await;
        node.vms.rename(&permit, name(to)).await
    };
    let named = async |called: &str| {
        let vm = VmRef::Name(name(called));
        let target = node.vms.target(&vm, &name("default")).await;
        target.map(|target| target.vm.unwrap())
    };
    let before = node.create("web", json!({ "cloudInit": {} })).await;
    let vm = id(&before);
    let renamed = rename(vm, "shop").await.unwrap();
    assert_eq!(renamed.metadata.name, name("shop"));
    assert_eq!(renamed.status.phase, VmPhase::Running);
    assert_eq!(renamed.status.incarnation, before.status.incarnation);
    assert_eq!(renamed.status.pending_restart, Vec::<String>::new());
    assert_eq!(renamed.spec, before.spec);
    assert_eq!(named("shop").await, Ok(vm));
    assert_eq!(named("web").await.unwrap_err().code, ProblemCode::NotFound);
    let records = node.vms.records().await.unwrap();
    let record = records[0].verify(records[0].claimed_key()).unwrap();
    assert_eq!((record.vm, &record.name), (vm, &name("shop")));
    assert_eq!(world.host.name_in_seed(vm), name("shop"));
    // Whoever got no answer asks again.
    let again = rename(vm, "shop").await.unwrap();
    assert_eq!(again.metadata, renamed.metadata);
    let restarted = node.power(vm, PowerVerb::Restart).await;
    assert_ne!(restarted.status.incarnation, before.status.incarnation);
    assert_eq!(
        node.create("web", json!({})).await.metadata.name,
        name("web")
    );

    let code = |result: Result<Vm, Problem>| result.unwrap_err().code;
    assert_eq!(code(rename(vm, "web").await), ProblemCode::AlreadyExists);
    let nix = WriteOptions {
        adopt: true,
        manager: Some(Manager::on(name("nix"), before.status.node.id)),
        ..WriteOptions::default()
    };
    (node.patch(vm, json!({ "ttlSeconds": 90 }), nix).await).unwrap();
    assert_eq!(code(rename(vm, "db").await), ProblemCode::ManagedByOther);
    assert_eq!(named("shop").await, Ok(vm));
}

#[tokio::test]
async fn a_new_name_that_the_host_did_not_get_reaches_the_guest_later() {
    let world = World::new();
    let node = world.boot().await;
    let spec = json!({ "cloudInit": {}, "runStrategy": "manual" });
    let vm = id(&node.create("web", spec).await);
    let rename = async |to: &str| {
        let permit = node.on("vm.rename", vm).await;
        node.vms.rename(&permit, name(to)).await
    };
    let is_seed = |request: &HostRequest| {
        let HostRequest::Storage(StorageRequest::Volume(op)) = request else {
            return false;
        };
        matches!(op, VolumeOp::WriteSeed { .. })
    };
    for (n, repeats) in [("one", true), ("two", false)] {
        let full = HostRefusal::new(RefusalKind::NoSpace, "the disk is full");
        world.host.fake.refuse_next(is_seed, full);
        let refused = rename(n).await.unwrap_err();
        assert_eq!(refused.detail, "the disk is full");
        assert!(refused.hint.unwrap().contains("has the new name"));
        let vm_now = node.vm(vm).await;
        assert_eq!(vm_now.metadata.name, name(n));
        assert_ne!(world.host.name_in_seed(vm), name(n));
        if repeats {
            rename(n).await.unwrap();
        } else {
            node.power(vm, PowerVerb::Start).await;
        }
        assert_eq!(world.host.name_in_seed(vm), name(n));
        let records = node.vms.records().await.unwrap();
        let record = records[0].verify(records[0].claimed_key()).unwrap();
        assert_eq!(record.name, name(n));
    }
}

#[tokio::test]
async fn a_new_name_waits_for_no_restart_and_leaves_an_operation_alone() {
    let world = World::new();
    let node = world.boot().await;
    let rename = async |vm: VmId, to: &str| {
        let permit = node.on("vm.rename", vm).await;
        node.vms.rename(&permit, name(to)).await
    };
    // This one has a host name of its own, so there is nothing to tell the guest.
    let spec = json!({ "cloudInit": { "hostname": "db.example.org" } });
    let vm = id(&node.create("db", spec).await);
    let asked = world.host.fake.requests().len();
    rename(vm, "store").await.unwrap();
    // Meanwhile a look at the VM can ask the host for something else.
    let tells = |request: &HostRequest| match request {
        HostRequest::Core(request) => matches!(request, CoreRequest::Apply { .. }),
        HostRequest::Storage(StorageRequest::Volume(op)) => {
            matches!(op, VolumeOp::WriteSeed { .. })
        }
        HostRequest::Storage(_) => false,
    };
    let requests = world.host.fake.requests().split_off(asked);
    assert!(!requests.iter().any(tells), "{requests:?}");

    let (vm, stop) = waiting(&world, &node, PowerVerb::Stop).await;
    let refused = rename(vm, "shop").await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Locked);
    assert_eq!(node.now(&stop).await.state, OpState::Running);
}

#[tokio::test]
async fn the_console_of_a_vm_that_is_down_can_be_read() {
    let world = World::new();
    let node = world.boot().await;
    let created = node.create("web", json!({})).await;
    let vm = id(&created);
    let log = async |previous| {
        let permit = node.on("vm.log", vm).await;
        node.vms.log(&permit, previous).await
    };
    let nothing = log(false).await.unwrap_err();
    assert_eq!(nothing.code, ProblemCode::Conflict);
    assert!(nothing.detail.contains("shown nothing"), "{nothing:?}");

    let runs = [1, 2].map(|n| Incarnation::new(UnixMillis(1), [n; 10]));
    let directory = world.host.paths().vm_private(&vm);
    std::fs::create_dir_all(&directory).unwrap();
    for (run, text) in runs.iter().zip([&b"\x1b[31mpanic\xff"[..], b"login: "]) {
        Ring::open(&directory, *run).unwrap().append(text).unwrap();
    }
    node.power(vm, PowerVerb::Stop).await;
    let wrote = |run: usize, text: &str| VmLog {
        incarnation: runs[run],
        text: text.to_owned(),
    };
    assert_eq!(log(false).await, Ok(wrote(1, "login: ")));
    assert_eq!(log(true).await, Ok(wrote(0, "\x1b[31mpanic\u{fffd}")));

    let permit = node.on("vm.console", vm).await;
    let request = StreamRequest::Console { replay_bytes: 0 };
    let refused = node.vms.stream(&permit, request).await.err().unwrap();
    assert_eq!(refused.code, ProblemCode::Conflict);
    assert!(refused.hint.unwrap().contains("roost vm log web"));
}

#[tokio::test]
async fn an_update_of_roost_reaches_a_vm_at_its_next_restart() {
    let world = World::new();
    let old = world.boot().await;
    let before = old.create("web", json!({})).await;
    let vm = id(&before);
    world.host.update();
    let node = world.boot().await;
    let started = node.power(vm, PowerVerb::Start).await;
    assert_eq!(started.status.incarnation, before.status.incarnation);
    let after = node.power(vm, PowerVerb::Restart).await;
    assert_eq!(after.status.phase, VmPhase::Running);
    assert_eq!(after.metadata.generation, before.metadata.generation);
    let launches = launches(&world);
    let [first, second] = &launches[..] else {
        panic!("{launches:?}");
    };
    assert_ne!(first.runtime, second.runtime);
    assert_eq!(first.vmm, second.vmm, "the guest sees the same hardware");
}

#[tokio::test]
async fn an_update_that_would_change_the_hardware_of_a_guest_is_refused() {
    let world = World::new();
    let old = world.boot().await;
    let before = old.create("web", json!({})).await;
    let vm = id(&before);
    let another = |row: &mut Value| row["definition"]["abi"]["platformRev"] = json!(77);
    old.rewrite(vm, another).await;
    world.host.update();
    let node = world.boot().await;
    let permit = node.on("vm.restart", vm).await;
    let restart = node
        .vms
        .power(&permit, PowerVerb::Restart, PowerOptions::default());
    assert_eq!(restart.await.unwrap_err().code, ProblemCode::AbiChanged);
    let memory = json!({ "memory": { "mib": 512 } });
    let change = node.patch(vm, memory, WriteOptions::default()).await;
    assert_eq!(change.unwrap_err().code, ProblemCode::AbiChanged);
    // The guest does not see this one, and the next stop can use it.
    let stop = json!({ "stop": { "gracefulTimeoutSeconds": 600 } });
    let change = node.patch(vm, stop, WriteOptions::default()).await;
    assert!(change.unwrap().changed);
    let after = node.vm(vm).await.status;
    assert_eq!(after.incarnation, before.status.incarnation);
}

/// The launch file of before still starts it, and roostd cannot.
#[tokio::test]
async fn a_new_stop_time_leaves_a_vm_that_only_its_host_can_start_to_that() {
    let world = World::new();
    world.host.has_autostart();
    let old = world.boot().await;
    let spec = json!({ "autostart": { "enabled": true } });
    let vm = id(&old.create("web", spec).await);
    let another = |row: &mut Value| row["definition"]["abi"]["platformRev"] = json!(77);
    old.rewrite(vm, another).await;
    world.host.update();
    let node = world.boot().await;
    for seconds in [600, 700] {
        let stop = json!({ "stop": { "gracefulTimeoutSeconds": seconds } });
        let changed = node.patch(vm, stop, WriteOptions::default()).await;
        assert!(changed.unwrap().changed);
        assert!(world.host.starts_with_host(vm));
    }
    // Whoever hears that a weight is set believes that the host has it.
    let weight = json!({ "cpu": { "weight": 200 } });
    let refused = node.patch(vm, weight, WriteOptions::default()).await;
    assert_eq!(refused.unwrap_err().fields[0].path, "cpu.weight");
    assert_eq!(launches(&world).len(), 1);
    node.power(vm, PowerVerb::Stop).await;
    let requests = world.host.fake.requests();
    let last = requests.iter().rev().find_map(|request| match request {
        HostRequest::Core(CoreRequest::Unit {
            verb: UnitVerb::Stop { graceful },
            ..
        }) => Some(*graceful),
        _ => None,
    });
    assert_eq!(last, Some(Millis(700_000)));
}

#[tokio::test]
async fn a_create_is_remembered_for_as_long_as_its_vm() {
    let world = World::new();
    let node = world.boot().await;
    let body = create("web", json!({}));
    let vm = node.new_id();
    let created = node.begin(vm, body.clone()).await;
    node.finished(&created.operation).await;
    let old = node.power(vm, PowerVerb::Restart).await;
    let all = async || node.vms.operations(&node.admin()).await.unwrap();
    let restart = all().await.into_iter().max_by_key(|operation| operation.id);
    node.repeat(restart.unwrap().id, 600, |_| {}).await;
    node.power(id(&old), PowerVerb::Restart).await;
    assert!(all().await.len() < 600, "finished ones are forgotten");

    let again = node.reserve(vm, &body).await.unwrap();
    assert!(matches!(again, ReserveReply::Existing(_)), "{again:?}");
    let again = node.admission.created(vm).await.unwrap();
    assert_eq!(again.operation.id, created.operation.id);
}

#[tokio::test]
async fn a_start_joins_one_that_began_while_it_looked_at_the_host() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({ "runStrategy": "manual" })).await);
    let permit = node.on("vm.start", vm).await;
    let start = || (node.vms).power(&permit, PowerVerb::Start, PowerOptions::default());
    let looks = world
        .host
        .hold_next(|request| matches!(request, HostRequest::Core(CoreRequest::Applied { .. })));
    let runs = world.host.hold_next(|request| {
        let start = UnitVerb::Start;
        matches!(request, HostRequest::Core(CoreRequest::Unit { verb, .. }) if *verb == start)
    });
    let other = async {
        looks.reached.notified().await;
        let first = start().await.unwrap();
        runs.reached.notified().await;
        looks.open.notify_one();
        first
    };
    let (second, first) = tokio::join!(start(), other);
    assert_eq!(second.unwrap().id, first.id);
    runs.open.notify_one();
    assert_eq!(node.finished(&first).await.error, None);
}
