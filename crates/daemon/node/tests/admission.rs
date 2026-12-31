//! Who gets a VM, and with which identity.
#![allow(clippy::unwrap_used)]

mod common;

use std::{
    future::ready,
    sync::{atomic::Ordering, mpsc},
};

use roost_api::{AskProject, CloneVm, CreateVm, PatchVm, Problem, ProblemCode, ProjectStep, Vm};
use roost_auth::{
    Ceilings, ChannelPrincipal, Creator, GrantResolved, GrantSpec, Lease, OwnerChain, Policy,
    PolicyKind, PolicyObject, PolicySpec, Principal, Privilege, ProjectSpec, Signed, SoftwareKey,
    Target, WorkloadId,
};
use roost_fleet_core::{
    CommitReply, OutcomeReply, RESERVATION_TTL, Refusal, RefusalClass, Reservation, ReserveReply,
    ReserveRequest, RosterOp,
};
use roost_privd_proto::{
    CoreRequest, HostRefusal, HostRequest, RefusalKind, StorageRequest, UnitVerb, VolumeOp,
};
use roost_service::{
    Ask, DeleteOptions, FleetService, Needs, PowerVerb, WriteOptions,
    projects::{CLOSED_FOR, ProjectsAfterJoin, check_project, close_project, project_named},
    testing::TestFleet,
};
use roost_spec::{CompleteSpec, VmPhase};
use roost_store::Tx;
use roost_types::{
    Bytes64, GiB, Incarnation, Labels, LeaseId, MiB, Millis, Name, NodeId, ObjectId, SettingOrigin,
    UniqueName, UnixMillis, VmId, VmRef,
};
use serde_json::json;

use common::{Node, World, create, id, name};

/// The requests that change volumes, without their ids.
fn volume_ops(world: &World) -> Vec<&'static str> {
    let requests = world.host.fake.requests();
    let ops = requests.iter().filter_map(|request| match request {
        HostRequest::Storage(StorageRequest::Volume(op)) => Some(op.clone()),
        _ => None,
    });
    ops.filter_map(|op| match op {
        VolumeOp::CreateOverlay { .. } => Some("overlay"),
        VolumeOp::Materialize { .. } => Some("materialize"),
        VolumeOp::CreateBlank { vm: Some(_), .. } => Some("blank"),
        VolumeOp::CreateNvram { .. } => Some("nvram"),
        VolumeOp::CreateVzNvram { .. } => Some("vz-nvram"),
        VolumeOp::WriteSeed { .. } => Some("seed"),
        VolumeOp::Copy { .. } => Some("copy"),
        VolumeOp::Attach { .. } => Some("attach"),
        VolumeOp::Detach { .. } => Some("detach"),
        VolumeOp::Remove { .. } => Some("remove"),
        _ => None,
    })
    .collect()
}

#[tokio::test]
async fn the_directory_does_not_keep_services_alive_after_shutdown() {
    let world = World::new();
    let node = world.boot().await;
    let directory = node.deps.late.clone();
    let backups = std::sync::Arc::downgrade(&directory.backups().unwrap());
    drop(node);
    assert!(backups.upgrade().is_none());
    let error = directory.backups().err().unwrap();
    assert_eq!(error.status, 503);
    assert_eq!(error.detail, "roostd is shutting down");
}

#[tokio::test]
#[cfg(target_os = "linux")]
async fn a_materialized_image_is_only_needed_when_its_disk_is_created() {
    let world = World::arm64();
    world.host.lack([roost_caps::Cap::DiskOverlay]);
    let node = world.boot().await;
    let digest = world.storage.add_raw_image("arm");
    let image = format!("sha256:{digest}");
    let spec = json!({
        "runStrategy": "manual",
        "nics": {},
        "agent": {"install":"off"},
        "disks": {"root":{"source":{"image":image}}},
    });
    let vm = id(&node.create("raw", spec).await);
    assert_eq!(volume_ops(&world), ["nvram", "materialize"]);
    let disk = &node.definition(vm).await["disks"]["root"];
    assert_eq!(disk["size"], 1);
    assert!(disk["base"].is_null());
    assert_eq!(disk["made"], "forTheVm");
    let volume = node.volumes(vm).await[&name("root")];
    let changed = world.storage.add_raw_image("different");
    let patch = json!({"disks":{"root":{"source":{"image":format!("sha256:{changed}")}}}});
    let problem = node
        .patch(vm, patch, WriteOptions::default())
        .await
        .unwrap_err();
    assert!(
        problem
            .fields
            .iter()
            .any(|field| field.path == "disks.root.source")
    );
    world.storage.forget_images();
    node.power(vm, PowerVerb::Start).await;
    node.power(vm, PowerVerb::Stop).await;
    assert_eq!(node.volumes(vm).await[&name("root")], volume);
    assert_eq!(volume_ops(&world), ["nvram", "materialize"]);
}

#[tokio::test]
#[cfg(target_os = "linux")]
async fn an_image_boots_once_on_a_host_without_overlays_or_shutdown_events() {
    use roost_caps::Cap;
    let world = World::arm64();
    world
        .host
        .lack([Cap::DiskOverlay, Cap::ReachLan, Cap::GuestShutdownEvent]);
    let node = world.boot().await;
    let digest = world.storage.add_raw_image("arm");
    let mut spec = json!({
        "disks": {"root":{"source":{"image":format!("sha256:{digest}")}, "size":10}},
        "cloudInit": {"user":"me", "sshAuthorizedKeys":["ssh-ed25519 AAAA me"]}
    });
    let web = node.create("web", spec.clone()).await;
    assert_eq!(web.status.phase, VmPhase::Running);
    assert_eq!(web.spec.run_strategy, Some(roost_spec::RunStrategy::Manual));
    assert!(web.spec.nics.as_ref().unwrap().is_empty());
    let vm = id(&web);
    let first = node.definition(vm).await;
    assert!(first["disks"]["root"]["base"].is_null());
    assert_eq!(first["disks"]["root"]["size"], 10);
    assert_eq!(volume_ops(&world), ["nvram", "materialize", "seed"]);
    node.power(vm, PowerVerb::Stop).await;
    spec["runStrategy"] = json!("manual");
    let manual = node.create("manual", spec).await;
    assert_eq!(manual.status.phase, VmPhase::Stopped);
    world.storage.forget_images();
    node.patch(
        vm,
        json!({"nics":null, "runStrategy":null}),
        WriteOptions::default(),
    )
    .await
    .unwrap();
    let reset = node.vm(vm).await;
    assert_eq!(
        reset.spec.run_strategy,
        Some(roost_spec::RunStrategy::Manual)
    );
    assert!(reset.spec.nics.unwrap().is_empty());
    node.patch(vm, json!({"memory":{"mib": 768}}), WriteOptions::default())
        .await
        .unwrap();
    node.power(vm, PowerVerb::Start).await;
    let after = node.definition(vm).await;
    assert_eq!(after["disks"], first["disks"]);
    assert_eq!(node.vm(vm).await.status.phase, VmPhase::Running);
}

#[tokio::test]
async fn a_vm_gets_its_images_volumes_and_seed_before_it_starts() {
    let world = World::new();
    let node = world.boot().await;
    let digest = world.storage.add_image("debian", 3);
    node.add_volume("photos", 1).await;
    let body = json!({
        "name": "web",
        "pins": { "debian": digest },
        "spec": {
            "memory": { "mib": 256 },
            "disks": {
                "root": { "source": { "image": "debian" } },
                "scratch": { "source": "blank", "size": 2 },
                "photos": { "source": { "volume": "photos" } },
            },
            "cloudInit": { "sshAuthorizedKeys": ["ssh-ed25519 AAAA me"] },
            "nics": { "lan": { "forwards": { "ssh": { "guestPort": 22 } } } },
        },
    });
    let created = node.begin(node.new_id(), body).await;
    assert_eq!(node.finished(&created.operation).await.error, None);
    let vm = node.vm(id(&created.vm)).await;
    assert_eq!(vm.status.phase, VmPhase::Running);
    assert!(vm.status.abi.is_some());
    assert!(vm.status.forwards[0].host.ip().is_loopback());
    assert_eq!(
        volume_ops(&world),
        ["nvram", "attach", "overlay", "blank", "seed"]
    );
    let requests = world.host.fake.requests();
    let size = requests.iter().find_map(|request| match request {
        HostRequest::Storage(StorageRequest::Volume(VolumeOp::CreateOverlay { size, .. })) => {
            Some(*size)
        }
        _ => None,
    });
    assert_eq!(size, Some(GiB(3)), "the disk is as large as its image");
}

#[tokio::test]
async fn an_image_that_does_not_fit_fails_the_create_and_leaves_nothing() {
    let world = World::new();
    let node = world.boot().await;
    let digest = world.storage.add_image("debian", 3);
    let unknown = "0".repeat(64);
    for (image, digest, size, reason) in [
        ("debian", digest.to_string(), 1, "needs 3 GiB"),
        ("other", unknown, 9, "nobody has other"),
    ] {
        let body = json!({
            "name": "web",
            "pins": { image: digest },
            "spec": { "disks": { "root": { "source": { "image": image }, "size": size } } },
        });
        let vm = node.new_id();
        let created = node.begin(vm, body.clone()).await;
        let error = node.finished(&created.operation).await.error.unwrap();
        let text = serde_json::to_string(&error).unwrap();
        assert!(text.contains(reason), "{text}");
        assert_eq!(world.leftovers(), Vec::<String>::new());
        let again = node.reserve(vm, &body).await.unwrap();
        assert!(matches!(again, ReserveReply::Conflict), "{again:?}");
    }
}

#[tokio::test]
async fn an_id_is_new_or_belongs_to_the_same_request() {
    let world = World::new();
    let node = world.boot().await;
    let body = create("web", json!({}));
    let ten_minutes = 10 * 60 * 1_000;
    let now = world.clock.as_ref();
    let now = roost_service::Clock::now(now).0;
    for wrong in [now - ten_minutes - 5_000, now + ten_minutes + 5_000] {
        let vm = VmId::new(UnixMillis(wrong), rand::random());
        let reply = node.reserve(vm, &body).await.unwrap();
        let ReserveReply::Refuse(refusal) = reply else {
            panic!("{reply:?}");
        };
        assert_eq!(refusal.class, RefusalClass::Invalid);
        assert_eq!(refusal.field.as_deref(), Some("id"));
    }

    let vm = node.new_id();
    let created = node.begin(vm, body.clone()).await;
    node.finished(&created.operation).await;
    let again = node.reserve(vm, &body).await.unwrap();
    assert!(matches!(again, ReserveReply::Existing(_)), "{again:?}");
    let other_body = create("web", json!({ "cpu": { "vcpus": 1 } }));
    let conflicts = [
        node.reserve_as(1, vm, &body).await,
        node.reserve(vm, &other_body).await,
        // The name is taken as well.
        node.reserve(node.new_id(), &body).await,
    ];
    for reply in conflicts {
        assert!(matches!(reply, Ok(ReserveReply::Conflict)), "{reply:?}");
    }

    let permit = node.on("vm.delete", vm).await;
    let deleted = node.vms.delete(&permit, DeleteOptions::default()).await;
    node.finished(&deleted.unwrap()).await;
    let reply = node.reserve(vm, &body).await.unwrap();
    assert!(matches!(reply, ReserveReply::Conflict), "{reply:?}");
    let outcome = node.admission.outcome(vm).await.unwrap();
    assert!(matches!(outcome, OutcomeReply::Released), "{outcome:?}");
}

#[tokio::test]
async fn a_reservation_holds_a_name_and_capacity_until_it_lapses() {
    let world = World::new();
    let node = world.boot().await;
    let vm = node.new_id();
    let body = create("web", json!({}));
    let ReserveReply::Reserved(reservation) = node.reserve(vm, &body).await.unwrap() else {
        panic!("not reserved");
    };
    let rival = node.reserve(node.new_id(), &body).await.unwrap();
    assert!(matches!(rival, ReserveReply::Conflict), "{rival:?}");

    world.clock.pass(Millis(16_000));
    let reply = node.admission.commit(reservation).await.unwrap();
    assert!(matches!(reply, CommitReply::Expired), "{reply:?}");
    let rival = node.reserve(node.new_id(), &body).await.unwrap();
    assert!(matches!(rival, ReserveReply::Reserved(_)), "{rival:?}");
}

#[tokio::test]
async fn nobody_gets_what_the_host_does_not_have() {
    let world = World::new();
    let node = world.boot().await;
    let advert = node.admission.advert().await.unwrap();
    let facts = advert.peek_unverified().unwrap().facts().unwrap();
    let default = &facts.storage[&Name::default_storage()];
    assert_eq!(facts.free.disk, default.free);
    assert_eq!(default.free, common::POOL_SIZE);
    let most = facts.capacity.memory.0;
    let half = json!({ "memory": { "mib": most / 2 + 1 } });
    node.create("first", half.clone()).await;
    let reply = node.reserve(node.new_id(), &create("second", half)).await;
    let ReserveReply::Refuse(refusal) = reply.unwrap() else {
        panic!("overcommitted");
    };
    assert_eq!(refusal.class, RefusalClass::Capacity);

    let disk =
        json!({ "disks": { "data": { "source": "blank", "size": common::POOL_SIZE.0 + 1 } } });
    let reply = node.reserve(node.new_id(), &create("third", disk)).await;
    let ReserveReply::Refuse(refusal) = reply.unwrap() else {
        panic!("overcommitted");
    };
    assert_eq!(refusal.class, RefusalClass::Capacity);
}

#[tokio::test]
async fn cpus_are_given_out_as_often_as_the_node_says() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let facts = async || {
        let advert = node.admission.advert().await.unwrap();
        advert.peek_unverified().unwrap().facts().unwrap()
    };
    let times = |times: f64| {
        let settings = json!({ "capacity": { "cpuOvercommit": times } });
        fleet.set_settings(serde_json::from_value(settings).unwrap());
    };
    let all = |vcpus: u16| json!({ "cpu": { "vcpus": vcpus } });
    let refusal = async |vcpus| {
        let body = create("another", all(vcpus));
        match node.reserve(node.new_id(), &body).await.unwrap() {
            ReserveReply::Refuse(refusal) => Some((refusal.class, refusal.reason)),
            _ => None,
        }
    };

    let has = facts().await;
    let threads = has.machine.unwrap().cpu_threads;
    assert_eq!(has.capacity.vcpus, 4 * u32::from(threads));
    let first = id(&node.create("first", all(threads)).await);
    node.settled(first, VmPhase::Running).await;
    let second = id(&node.create("second", all(threads)).await);
    node.settled(second, VmPhase::Running).await;
    // The CPUs that a VM shares are still all different ones for the VM itself.
    let alone = all(threads + 1);
    let alone = node.reserve(node.new_id(), &create("wide", alone)).await;
    assert!(
        matches!(&alone, Ok(ReserveReply::Refuse(refusal)) if refusal.class == RefusalClass::Unsupported),
        "{alone:?}"
    );

    // Nobody waits for the node to look at its settings.
    times(1.5);
    let half = threads / 2;
    assert_eq!(facts().await.capacity.vcpus, u32::from(threads + half));
    let (class, reason) = refusal(1).await.unwrap();
    assert_eq!(class, RefusalClass::Capacity);
    assert_eq!(reason, "not enough vCPUs: 1 wanted, 0 free");
    // What is there stays, and may stop and start.
    for vm in [first, second] {
        assert_eq!(node.vm(vm).await.status.phase, VmPhase::Running);
    }
    node.power(first, PowerVerb::Stop).await;
    node.power(first, PowerVerb::Start).await;
    node.settled(first, VmPhase::Running).await;

    times(2.5);
    assert_eq!(refusal(half + 1).await.unwrap().0, RefusalClass::Capacity);
    assert_eq!(refusal(half).await, None);
}

#[tokio::test]
async fn memory_is_given_out_twice_only_if_the_node_says_so() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let facts = async || {
        let advert = node.admission.advert().await.unwrap();
        advert.peek_unverified().unwrap().facts().unwrap()
    };
    let set = |capacity: serde_json::Value| {
        let settings = json!({ "capacity": capacity });
        fleet.set_settings(serde_json::from_value(settings).unwrap());
    };
    let memory = |mib: u64| json!({ "memory": { "mib": mib } });
    let refusal = async |mib| {
        let body = create("another", memory(mib));
        match node.reserve(node.new_id(), &body).await.unwrap() {
            ReserveReply::Refuse(refusal) => Some(refusal),
            _ => None,
        }
    };

    let once = facts().await.capacity.memory.0;
    let first = id(&node.create("first", memory(once)).await);
    assert_eq!(refusal(128).await.unwrap().class, RefusalClass::Capacity);

    let limit = |request: &HostRequest| {
        matches!(
            request,
            HostRequest::Core(CoreRequest::SetMemoryLimit { limit: Some(_) })
        )
    };
    let gate = world.host.hold_next(limit);
    world.host.fake.refuse_next(
        limit,
        roost_privd_proto::HostRefusal::new(
            roost_privd_proto::RefusalKind::Unsupported,
            "user services",
        ),
    );
    set(json!({ "memoryOvercommit": 2 }));
    gate.reached.notified().await;
    assert_eq!(facts().await.capacity.memory.0, once);
    assert_eq!(refusal(128).await.unwrap().class, RefusalClass::Capacity);
    gate.open.notify_one();
    world.host.looked().await;
    assert_eq!(facts().await.capacity.memory.0, once);
    assert_eq!(refusal(128).await.unwrap().class, RefusalClass::Capacity);
    world.clock.pass(Millis(60_000));
    world.host.looked().await;
    let has = facts().await;
    assert_eq!((has.capacity.memory.0, has.free.memory.0), (2 * once, once));
    // One VM could use as much as it has only if the node had it.
    assert_eq!(has.offers[0].limits.max_memory.0, once);
    let too_much = refusal(once + 1).await.unwrap();
    assert_eq!(too_much.class, RefusalClass::Unsupported);
    let why = format!("memory.mib: this node has {once} MiB for VMs, and one VM gets no more");
    assert_eq!(too_much.reason, why);
    let second = id(&node.create("second", memory(once)).await);
    let grown = json!({ "memory": { "mib": once + 1 } });
    let refused = node.patch(second, grown, WriteOptions::default()).await;
    assert_eq!(refused.unwrap_err().fields[0].path, "memory.mib");

    set(json!({ "hostReserveMib": facts().await.machine.unwrap().memory.0 - 512 }));
    assert_eq!(facts().await.capacity.memory.0, 512);
    // What is there stays, and may stop and start.
    for vm in [first, second] {
        assert_eq!(node.vm(vm).await.status.phase, VmPhase::Running);
    }
    node.power(first, PowerVerb::Stop).await;
    node.power(first, PowerVerb::Start).await;
    node.settled(first, VmPhase::Running).await;
}

fn forward(host_port: Option<u16>) -> serde_json::Value {
    let forward = json!({ "guestPort": 22, "hostPort": host_port });
    json!({ "nics": { "lan": { "forwards": { "ssh": forward } } } })
}

fn port(vm: &Vm) -> u16 {
    vm.status.forwards[0].host.port()
}

#[tokio::test]
async fn a_port_that_needs_privileges_is_refused_before_anything_runs() {
    let setting = "net/ipv4/ip_unprivileged_port_start";
    let first = std::fs::read_to_string(format!("/proc/sys/{setting}")).unwrap();
    let first: u16 = first.trim().parse().unwrap();
    if first < 2 {
        return;
    }
    let world = World::new();
    let node = world.boot().await;
    let body = create("web", forward(Some(first - 1)));
    let refused = node.reserve(node.new_id(), &body).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Unprocessable);
    assert_eq!(refused.fields[0].path, "nics.lan.forwards.ssh.hostPort");
    let named = setting.split_once('/').unwrap().1.replace('/', ".");
    assert!(refused.detail.contains(&named), "{refused}");
}

#[tokio::test]
async fn a_port_of_another_program_is_never_given_out() {
    let world = World::new();
    let node = world.boot().await;
    let first = node.create("first", forward(None)).await;
    let permit = node.on("vm.delete", id(&first)).await;
    let deleted = node.vms.delete(&permit, DeleteOptions::default()).await;
    node.finished(&deleted.unwrap()).await;

    let stranger = node.occupy(first.status.forwards[0].host).await;
    let second = node.create("second", forward(None)).await;
    assert_ne!(port(&second), port(&first));
    let fixed = create("third", forward(Some(port(&first))));
    let refused = node.reserve(node.new_id(), &fixed).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Conflict);
    drop(stranger);
    let fixed = node.create("third", forward(Some(port(&first)))).await;
    assert_eq!(port(&fixed), port(&first));
    let requests = world.host.fake.requests();
    let applies = requests
        .iter()
        .filter(|request| matches!(request, HostRequest::Core(CoreRequest::Apply { .. })));
    assert_eq!(applies.count(), 3);
}

#[tokio::test]
async fn a_port_comes_from_the_range_of_its_node_and_stays() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let old = node.create("old", forward(None)).await;
    let first = port(&old);
    assert!((30_000..=32_767).contains(&first));
    let range = json!({ "forwardPorts": { "first": 41_000, "last": 41_001 } });
    fleet.set_settings(serde_json::from_value(range).unwrap());
    let new = node.create("new", forward(None)).await;
    assert!((41_000..=41_001).contains(&port(&new)));

    let second = json!({ "nics": { "lan": { "forwards": { "web": { "guestPort": 80 } } } } });
    let changed = node.patch(id(&old), second, WriteOptions::default()).await;
    let forwards = changed.unwrap().object.status.forwards;
    let ports: Vec<_> = forwards.iter().map(|forward| forward.host.port()).collect();
    assert_eq!(ports.len(), 2);
    assert!(ports.contains(&first), "{ports:?}");
    assert!(ports.iter().any(|port| (41_000..=41_001).contains(port)));
    let Ok(ReserveReply::Refuse(refusal)) = node
        .reserve(node.new_id(), &create("third", forward(None)))
        .await
    else {
        panic!("a port that nobody has was given out");
    };
    let why = "no host port from 41000 to 41001 is free";
    assert_eq!(
        (refusal.class, &*refusal.reason),
        (RefusalClass::Capacity, why)
    );
}

#[tokio::test]
async fn a_port_that_somebody_took_is_replaced_by_one_from_the_range_of_today() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let vm = node.create("web", forward(None)).await;
    node.power(id(&vm), PowerVerb::Stop).await;
    let _stranger = node.occupy(vm.status.forwards[0].host).await;
    let range = json!({ "forwardPorts": { "first": 42_000, "last": 42_099 } });
    fleet.set_settings(serde_json::from_value(range).unwrap());
    let vm = node.power(id(&vm), PowerVerb::Start).await;
    assert!((42_000..=42_099).contains(&port(&vm)), "{}", port(&vm));
}

/// What a short-lived VM of a guest needs.
fn needs(node: &Node, memory: u32) -> Needs {
    let create = job(None, memory).to_string();
    let mut create: CreateVm = serde_json::from_str(&create).unwrap();
    create.project = name("lab");
    let nodes = node.deps.late.fleet().unwrap().node_facts();
    let spec = CompleteSpec::built_in(create.spec.clone());
    Needs::of(&Ask {
        create: &create,
        spec: &spec,
        me: node.me(),
        nodes: &nodes,
        candidates: &[node.me()],
        image_sizes: &[].into(),
        volumes: &[].into(),
    })
    .unwrap()
}

fn job(id: Option<VmId>, memory: u32) -> serde_json::Value {
    json!({
        "id": id,
        "name": "child",
        "project": "whatever-the-guest-says",
        "spec": {
            "onExpire": "delete",
            "ttlSeconds": 60,
            "cpu": { "vcpus": 1 },
            "memory": { "mib": memory },
        },
    })
}

/// What the home node promised to the guest `who`, for the VM `child`.
fn lease(node: &Node, who: &WorkloadId, child: VmId, memory: u32) -> Signed<Lease> {
    let lease = Lease {
        fleet: node.deps.late.fleet().unwrap().roster().fleet_id(),
        id: LeaseId::new(node.deps.clock.now(), rand::random()),
        grant: node.unique(PolicyKind::Grant, "agents"),
        child,
        chain: who.chain.clone(),
        project: node.project("lab"),
        privileges: [Privilege::VmRead].into_iter().collect(),
        demand: needs(node, memory).demand,
        nodes: vec![node.me()],
        not_after: node.deps.clock.now().after(Millis(60_000)),
    };
    Signed::sign(&lease, &*node.deps.node.signer).unwrap()
}

#[tokio::test]
async fn a_guest_gets_what_was_set_aside_for_it_and_no_more() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    fleet.put("lab", &PolicySpec::Project(ProjectSpec::default()));
    let parent = node.new_id();
    let creator = node.admin().creator(&Policy::default()).unwrap();
    let who = WorkloadId {
        vm: parent,
        incarnation: Incarnation::new(node.deps.clock.now(), [1; 10]),
        node: node.me(),
        project: node.project("default"),
        chain: OwnerChain::new(creator, parent, node.me()),
    };
    fleet.put("agents", &agents(parent, node.me()));
    let roster = node.deps.late.fleet().unwrap().roster();
    let context = roster.auth(node.me(), node.deps.clock.now());
    let small = needs(&node, 256);
    let uses: Vec<_> = (small.uses.iter())
        .map(|(used, target)| (used.privilege(), target.clone()))
        .collect();
    let permit = node.permit_for(
        &context,
        &Principal::Workload(who.clone()),
        "vm.create",
        &Target::new_vm(name("lab"), node.me()),
        &uses,
        Some(&small.demand),
    );

    let ask = async |vm, body: serde_json::Value, lease| {
        let body = body.to_string().into_bytes();
        let speaker = ChannelPrincipal::Workload(who.clone());
        let mut evidence = node.evidence(speaker, &body, "/v1/vms");
        evidence.lease = lease;
        let request = ReserveRequest {
            manager: None,
            vm,
            create: Bytes64(body),
            evidence,
        };
        node.admission.reserve(&permit, request).await
    };

    let (child, other) = (node.new_id(), node.new_id());
    let mut near = job(Some(child), 256);
    near["spec"]["nics"] = json!({ "lan": { "reach": "lan" } });
    let refusals = [
        ask(child, near, Some(lease(&node, &who, child, 256))).await,
        ask(child, job(Some(child), 256), None).await,
        ask(
            child,
            job(Some(other), 256),
            Some(lease(&node, &who, child, 256)),
        )
        .await,
        ask(
            child,
            job(Some(child), 256),
            Some(lease(&node, &who, other, 256)),
        )
        .await,
        ask(
            child,
            job(Some(child), 256),
            Some(lease(&node, &who, child, 128)),
        )
        .await,
    ];
    for refusal in refusals {
        let code = refusal.unwrap_err().code;
        assert!(
            matches!(code, ProblemCode::Forbidden | ProblemCode::Unauthenticated),
            "{code:?}"
        );
    }
    let mut forged = lease(&node, &who, child, 256).peek_unverified().unwrap();
    forged.demand.memory = MiB(4096);
    let forged = Signed::sign(&forged, &SoftwareKey::generate(&mut rand::rng())).unwrap();
    ask(child, job(Some(child), 256), Some(forged))
        .await
        .unwrap_err();
    let earlier = lease(&node, &who, child, 256);
    fleet.apply(RosterOp::DeletePolicy {
        kind: PolicyKind::Grant,
        name: name("agents"),
    });
    fleet.put("agents", &agents(parent, node.me()));
    let refused = ask(child, job(Some(child), 256), Some(earlier)).await;
    let refused = refused.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Forbidden);
    assert!(refused.detail.contains("was deleted"), "{refused:?}");

    // The home node has filled in when it ends, and set capacity aside until then.
    let mut silent = job(Some(child), 256);
    let spec = silent["spec"].as_object_mut().unwrap();
    spec.retain(|word, _| !["onExpire", "ttlSeconds"].contains(&word.as_str()));
    let reply = ask(child, silent, Some(lease(&node, &who, child, 256))).await;
    let ReserveReply::Reserved(reservation) = reply.unwrap() else {
        panic!("not reserved");
    };
    node.admission.commit(reservation).await.unwrap();
    let vm = node.settled(child, VmPhase::Running).await;
    assert_eq!(vm.metadata.project, Some(name("lab")));
    assert_eq!(vm.metadata.owner.unwrap().chain, [parent]);
    assert_eq!(
        vm.status.expires_at,
        Some(vm.metadata.created_at.after(Millis(60_000)))
    );

    // Its home node gives what was set aside to others when the lease says so.
    for longer in [
        json!({ "deleteAfterSeconds": 61 }),
        json!({ "onExpire": "delete", "ttlSeconds": null }),
        json!({ "persistent": true }),
        json!({ "onExpire": "stop" }),
        json!({ "ttlSeconds": 59 }),
    ] {
        let refused = node.patch(child, longer.clone(), WriteOptions::default());
        let code = refused.await.map(drop).unwrap_err().code;
        assert_eq!(code, ProblemCode::Forbidden, "{longer}");
    }
    let same = json!({ "stop": { "gracefulTimeoutSeconds": 5 } });
    for change in [same, json!({ "deleteAfterSeconds": 59 })] {
        let changed = node.patch(child, change, WriteOptions::default());
        changed.await.unwrap();
    }
}

/// When the `lab` was made that the node knows.
fn lab_since(fleet: &TestFleet) -> UnixMillis {
    fleet.roster().policy().projects[&name("lab")].created_at
}

/// What the home node says about the `lab` that was made at `created_at`.
async fn home_says(node: &Node, step: ProjectStep, created_at: UnixMillis) {
    let now = node.deps.clock.now();
    home_says_at(node, step, created_at, now).await;
}

/// The same, while the clock of the node says `heard_at`.
async fn home_says_at(
    node: &Node,
    step: ProjectStep,
    created_at: UnixMillis,
    heard_at: UnixMillis,
) {
    let now = node.deps.clock.now();
    let ask = AskProject {
        // Which one it is only matters to what is in it.
        project: UniqueName {
            name: name("lab"),
            id: ObjectId::DRAFT,
        },
        created_at,
        asked_at: now,
        step,
    };
    let write = move |tx: &mut Tx<'_>| close_project(tx, &ask, heard_at);
    node.deps.store.write(write).await.unwrap();
}

/// Reserves a new VM in `lab`. Whoever is refused goes on to the next node.
async fn reserve_in_lab(
    node: &Node,
    called: &str,
) -> Result<Signed<Reservation>, (RefusalClass, String)> {
    let body = json!({ "name": called, "project": "lab", "spec": {} });
    match node.reserve(node.new_id(), &body).await.unwrap() {
        ReserveReply::Refuse(refusal) => Err((refusal.class, refusal.reason)),
        ReserveReply::Reserved(reservation) => Ok(reservation),
        reply => panic!("{reply:?}"),
    }
}

fn lab_is_gone() -> RosterOp {
    RosterOp::DeletePolicy {
        kind: PolicyKind::Project,
        name: name("lab"),
    }
}

#[tokio::test]
async fn a_vm_needs_a_project_that_stays() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let in_lab = |called| json!({ "name": called, "project": "lab", "spec": {} });
    // Another node may know better, so the next one is asked.
    let refused = |refusal: Refusal| {
        assert_eq!(
            (refusal.class, refusal.field.as_deref()),
            (RefusalClass::Policy, Some("project"))
        );
    };
    match node.reserve(node.new_id(), &in_lab("web")).await.unwrap() {
        ReserveReply::Refuse(refusal) => refused(refusal),
        reply => panic!("{reply:?}"),
    }
    fleet.put("lab", &PolicySpec::Project(ProjectSpec::default()));
    let web = node.begin(node.new_id(), in_lab("web")).await;
    assert_eq!(node.finished(&web.operation).await.error, None);

    // The project closes after the node promised to take the VM.
    let late = node.new_id();
    let reservation = match node.reserve(late, &in_lab("late")).await.unwrap() {
        ReserveReply::Reserved(reservation) => reservation,
        reply => panic!("{reply:?}"),
    };
    home_says(&node, ProjectStep::Close, lab_since(&fleet)).await;
    match node.admission.commit(reservation).await.unwrap() {
        CommitReply::Refuse(refusal) => refused(refusal),
        reply => panic!("{reply:?}"),
    }
    match node.reserve(node.new_id(), &in_lab("new")).await.unwrap() {
        ReserveReply::Refuse(refusal) => refused(refusal),
        reply => panic!("{reply:?}"),
    }
    let outcome = node.admission.outcome(late).await.unwrap();
    assert!(matches!(outcome, OutcomeReply::Unknown), "{outcome:?}");

    // A copy is a new VM as well, and it is stored in a way of its own.
    let web = id(&web.vm);
    node.power(web, PowerVerb::Stop).await;
    let copy = async |called| {
        let permit = node.on_credentials("vm.clone", web).await;
        node.copy(&permit, web, node.a_clone(called)).await
    };
    assert_eq!(copy("copy").await.unwrap_err().code, ProblemCode::Conflict);
    // What is in the project already goes on.
    node.power(web, PowerVerb::Start).await;
    node.power(web, PowerVerb::Stop).await;
    fleet.apply(lab_is_gone());
    assert_eq!(copy("copy").await.unwrap_err().code, ProblemCode::NotFound);
    fleet.put("lab", &PolicySpec::Project(ProjectSpec::default()));
    copy("copy").await.unwrap();
}

/// A VM that comes in after the project is gone would belong to the next project of that name.
#[tokio::test]
async fn a_vm_does_not_outlive_its_project() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let project = PolicySpec::Project(ProjectSpec::default());
    fleet.put("lab", &project);
    let source = node.create("source", json!({})).await;
    node.power(id(&source), PowerVerb::Stop).await;
    let home = fleet.add_node("home", 2);
    fleet.move_home(home);

    let close = async || {
        home_says(&node, ProjectStep::Close, lab_since(&fleet)).await;
        world.clock.pass(CLOSED_FOR);
    };
    let brings = |news| *fleet.news.lock().unwrap() = news;
    let reserve = async |called: &str| reserve_in_lab(&node, called).await;
    let copy = async |called: &str| {
        let clone = CloneVm {
            project: Some(name("lab")),
            ..node.a_clone(called)
        };
        let permit = node.on_credentials("vm.clone", id(&source)).await;
        node.copy(&permit, id(&source), clone).await
    };
    close().await;
    brings(None);
    let (class, reason) = reserve("web").await.unwrap_err();
    assert_eq!(class, RefusalClass::Policy);
    assert!(reason.contains("home node"), "{reason}");
    let code = copy("copy").await.unwrap_err().code;
    assert_eq!(code, ProblemCode::Unavailable);

    // The deletion came to nothing, so everything goes on.
    brings(Some(Vec::new()));
    let web = reserve("web").await.unwrap();
    let reply = node.admission.commit(web).await.unwrap();
    assert!(matches!(reply, CommitReply::Committed(_)), "{reply:?}");
    let copied = copy("copy").await.unwrap();
    node.finished(&copied.operation).await;

    // The project is gone, and the node hears of it because of the next VM.
    let gone = || Some(vec![lab_is_gone()]);
    close().await;
    brings(gone());
    let (class, reason) = reserve("late").await.unwrap_err();
    assert_eq!(class, RefusalClass::Policy);
    assert!(reason.contains("no project"), "{reason}");
    fleet.put("lab", &project);
    close().await;
    brings(gone());
    let code = copy("late").await.unwrap_err().code;
    assert_eq!(code, ProblemCode::NotFound);
    fleet.put("lab", &project);
    // The next project is open, and nobody has to say so.
    let asked = || fleet.asked_for_news.load(Ordering::SeqCst);
    let before = asked();
    reserve("next").await.unwrap();
    assert_eq!(asked(), before);
}

/// A node that was removed from the fleet is not asked before a project goes, and it may come back
/// with what it has.
#[tokio::test]
async fn what_a_project_left_behind_is_not_in_the_next_one() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let project = PolicySpec::Project(ProjectSpec::default());
    fleet.put("lab", &project);
    let earlier = node.project("lab");
    let new_web = async || {
        let body = json!({ "name": "web", "project": "lab", "spec": {} });
        let created = node.begin(node.new_id(), body).await;
        assert_eq!(node.finished(&created.operation).await.error, None);
        id(&created.vm)
    };
    let left = new_web().await;
    let target = async |vm| node.vms.target(&vm, &name("lab")).await;
    let by_name = async || target(VmRef::Name(name("web"))).await;
    fleet.apply(lab_is_gone());
    let only = by_name().await.unwrap();
    assert_eq!(only.vm, Some(left), "the name can mean nothing else");

    fleet.put("lab", &project);
    assert_eq!(by_name().await.unwrap_err().code, ProblemCode::NotFound);
    let by_id = target(VmRef::Id(left)).await.unwrap();
    assert_eq!(by_id.its_project(), Some(earlier.clone()));
    let conditions = node.vm(left).await.status.conditions;
    let project = conditions.iter().find(|one| one.kind == "project");
    assert!(project.unwrap().message.contains("lab was deleted"));
    let next = new_web().await;
    assert_eq!(by_name().await.unwrap().vm, Some(next));

    // The caller needs a right on the volume of that name in the later project, and has none here.
    node.add_volume_in(earlier, "photos", 1).await;
    let photos = json!({ "disks": { "photos": { "source": { "volume": "photos" } } } });
    let attached = node.patch(left, photos, WriteOptions::default()).await;
    assert_eq!(attached.unwrap_err().code, ProblemCode::NotFound);

    // A copy is the way into the later project.
    node.power(left, PowerVerb::Stop).await;
    let permit = node.on_credentials("vm.clone", left).await;
    let copied = node.copy(&permit, left, node.a_clone("copy")).await;
    let its_project = copied.unwrap().vm.metadata.project_id;
    assert_eq!(its_project, Some(node.project("lab").id));

    fleet.apply(lab_is_gone());
    let both = by_name().await.unwrap_err();
    assert_eq!(both.code, ProblemCode::Conflict, "{both:?}");
}

/// What the VMs hear when their node joins the fleet that has the policy `after`.
async fn join(node: &Node, before: &Policy, after: &Policy) -> Result<(), Problem> {
    let (vms, before, after) = (node.vms.clone(), before.clone(), after.clone());
    let joined = node.deps.store.write(move |tx| {
        let mut projects = ProjectsAfterJoin::new(&before, &after);
        vms.join_fleet(tx, &mut projects)?;
        Ok(projects.check()?)
    });
    joined.await.map_err(Problem::from)
}

#[tokio::test]
async fn a_vm_finds_its_project_again_in_another_fleet() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let project = PolicySpec::Project(ProjectSpec::default());
    fleet.put("lab", &project);
    let body = json!({ "name": "web", "project": "lab", "spec": {} });
    let created = node.begin(node.new_id(), body).await;
    node.finished(&created.operation).await;
    let web = VmRef::Id(id(&created.vm));
    let is_in = async |lab: UniqueName| {
        let target = node.vms.target(&web, &lab.name).await.unwrap();
        assert_eq!(target.its_project(), Some(lab.clone()));
        let operation = node.vms.operation_target(created.operation.id).await;
        assert_eq!(operation.unwrap().its_project(), Some(lab.clone()));
        // Other nodes judge by the signed record.
        let records = node.vms.records().await.unwrap();
        assert_eq!(records[0].peek_unverified().unwrap().project, lab);
    };
    let first = fleet.roster();
    let refused = join(&node, first.policy(), &Policy::default()).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::Conflict);
    is_in(node.project("lab")).await;

    let (mut other, id) = (Policy::default(), ObjectId::new([9; 16]));
    let object = PolicyObject::new(name("lab"), Labels::default(), None, &project).unwrap();
    other.put(&object, project.clone(), id, UnixMillis(1));
    join(&node, first.policy(), &other).await.unwrap();
    is_in(UniqueName {
        name: name("lab"),
        id,
    })
    .await;

    // Back in the first fleet, which has made the project again.
    fleet.apply(lab_is_gone());
    fleet.put("lab", &project);
    join(&node, &other, fleet.roster().policy()).await.unwrap();
    is_in(node.project("lab")).await;
}

/// The first project of the name is gone and a second one was made, but this node has not heard of
/// that. What the home node says about the second one means nothing for the first.
#[tokio::test]
async fn a_node_that_is_behind_takes_nothing_for_the_project_before() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let project = PolicySpec::Project(ProjectSpec::default());
    fleet.put("lab", &project);
    let home = fleet.add_node("home", 2);
    fleet.move_home(home);
    home_says(&node, ProjectStep::Close, lab_since(&fleet)).await;
    world.clock.pass(Millis(1_000));
    let second = node.deps.clock.now();
    home_says(&node, ProjectStep::Close, second).await;
    home_says(&node, ProjectStep::Open, second).await;
    *fleet.news.lock().unwrap() = None;
    let (class, reason) = reserve_in_lab(&node, "web").await.unwrap_err();
    assert_eq!(class, RefusalClass::Policy);
    assert!(reason.contains("home node"), "{reason}");
    fleet.apply(lab_is_gone());
    fleet.put("lab", &project);
    reserve_in_lab(&node, "web").await.unwrap();
}

/// The home node begins to delete the project again while this node waits for its news.
#[tokio::test]
async fn news_that_are_late_open_no_project() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    fleet.put("lab", &PolicySpec::Project(ProjectSpec::default()));
    let home = fleet.add_node("home", 2);
    fleet.move_home(home);
    home_says(&node, ProjectStep::Close, lab_since(&fleet)).await;
    world.clock.pass(CLOSED_FOR);
    fleet.silent.send_replace(true);
    let closes_again = async {
        while fleet.asked_for_news.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        home_says(&node, ProjectStep::Close, lab_since(&fleet)).await;
        fleet.silent.send_replace(false);
    };
    let (reserved, ()) = tokio::join!(reserve_in_lab(&node, "web"), closes_again);
    let (_, reason) = reserved.unwrap_err();
    assert!(reason.contains("being deleted"), "{reason}");
}

/// The home node may still be deleting it, so that it has the project does not count yet.
#[tokio::test]
async fn a_clock_that_is_set_back_opens_no_project() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    fleet.put("lab", &PolicySpec::Project(ProjectSpec::default()));
    let home = fleet.add_node("home", 2);
    fleet.move_home(home);
    let ahead = node.deps.clock.now().after(Millis(24 * 60 * 60 * 1_000));
    home_says_at(&node, ProjectStep::Close, lab_since(&fleet), ahead).await;
    for _ in 0..2 {
        let (_, reason) = reserve_in_lab(&node, "web").await.unwrap_err();
        assert!(reason.contains("being deleted"), "{reason}");
    }
    world.clock.pass(CLOSED_FOR);
    reserve_in_lab(&node, "web").await.unwrap();
}

/// Whoever began earlier still goes by the roster of that time.
#[tokio::test]
async fn an_old_roster_opens_no_project_that_is_gone() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    fleet.put("lab", &PolicySpec::Project(ProjectSpec::default()));
    let before = fleet.roster();
    let home = fleet.add_node("home", 2);
    fleet.move_home(home);
    home_says(&node, ProjectStep::Close, lab_since(&fleet)).await;
    world.clock.pass(CLOSED_FOR);
    *fleet.news.lock().unwrap() = Some(vec![lab_is_gone()]);
    reserve_in_lab(&node, "web").await.unwrap_err();
    let now = node.deps.clock.now();
    let check = move |tx: &Tx<'_>| {
        let lab = project_named(before.policy(), &name("lab"))?;
        check_project(tx, before.policy(), &lab, now)
    };
    let refused = node.deps.store.read(check).await.unwrap_err();
    assert_eq!(Problem::from(refused).code, ProblemCode::Unavailable);
}

#[tokio::test]
async fn the_home_node_opens_a_project_by_itself() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    fleet.put("lab", &PolicySpec::Project(ProjectSpec::default()));
    home_says(&node, ProjectStep::Close, lab_since(&fleet)).await;
    world.clock.pass(CLOSED_FOR);
    *fleet.news.lock().unwrap() = None;
    reserve_in_lab(&node, "web").await.unwrap();
}

#[tokio::test]
async fn a_project_says_what_its_new_vms_get() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let stops_after = |seconds: u32| {
        let mut project = ProjectSpec::default();
        project.defaults.stop.graceful_timeout_seconds = Some(seconds);
        fleet.put("lab", &PolicySpec::Project(project));
    };
    let create = |called, spec| json!({ "name": called, "project": "lab", "spec": spec });
    let made = async |called, spec| {
        let made = node.begin(node.new_id(), create(called, spec)).await;
        assert_eq!(node.finished(&made.operation).await.error, None);
        id(&made.vm)
    };
    let stop = async |vm| {
        let vm = node.vm(vm).await;
        let origin = vm.status.origins.get("stop.gracefulTimeoutSeconds");
        let seconds = vm.spec.stop.graceful_timeout_seconds;
        (seconds.unwrap(), origin.map(|origin| origin.from))
    };
    let from_project = |seconds| (seconds, Some(SettingOrigin::Project));

    stops_after(600);
    let vm = made("web", json!({})).await;
    assert_eq!(stop(vm).await, from_project(600));
    let own = json!({ "stop": { "gracefulTimeoutSeconds": 5 } });
    assert_eq!(stop(made("db", own).await).await, (5, None));

    // The VMs that are there keep what they have, until somebody asks for the default.
    stops_after(300);
    let patch = async |spec| {
        let permit = node.on("vm.patch", vm).await;
        let patch = PatchVm {
            switch_backend: None,
            labels: None,
            spec: Some(spec),
        };
        let changed = node.vms.patch(&permit, patch, WriteOptions::default());
        changed.await.unwrap();
    };
    patch(json!({ "memory": { "mib": 512 } })).await;
    assert_eq!(stop(vm).await, from_project(600));
    patch(json!({ "stop": { "gracefulTimeoutSeconds": null } })).await;
    assert_eq!(stop(vm).await, from_project(300));
}

/// Lets the VM make others in `lab`.
fn agents(holder: VmId, node: NodeId) -> PolicySpec {
    let spec = GrantSpec {
        project: name("lab"),
        bind: [VmRef::Id(holder)].into(),
        privileges: [Privilege::VmCreate, Privilege::VmRead]
            .into_iter()
            .collect(),
        ceilings: Ceilings {
            max_vms: 4,
            total_vcpus: 4,
            total_memory: MiB(4096),
            vm_vcpus: 2,
            vm_memory: MiB(1024),
            max_ttl_seconds: 3600,
            networks: ["user".parse().unwrap()].into(),
            storage: [name("default")].into(),
            max_depth: 1,
            ..Ceilings::default()
        },
        expires_at: None,
    };
    let resolved = GrantResolved {
        creator: Creator::LocalAdmin { node, uid: 0 },
        bound: [(holder, node)].into(),
        images: [].into(),
    };
    PolicySpec::Grant {
        spec: Box::new(spec),
        resolved,
    }
}

#[tokio::test]
async fn a_commit_that_is_being_stored_is_waited_for() {
    let world = World::new();
    let node = world.boot().await;
    let is_committed = |reply: &_| matches!(reply, Ok(CommitReply::Committed(_)));
    // Which one is the first is up to the store, so one round shows little.
    for round in 0..10 {
        let vm = node.new_id();
        let body = create(&format!("web{round}"), json!({ "memory": { "mib": 128 } }));
        let ReserveReply::Reserved(reservation) = node.reserve(vm, &body).await.unwrap() else {
            panic!("not reserved");
        };
        let commit = || node.admission.commit(reservation.clone());
        let (first, second, again) = tokio::join!(commit(), commit(), node.reserve(vm, &body));
        assert!(is_committed(&first) || is_committed(&second));
        for reply in [first, second] {
            assert!(
                is_committed(&reply) || matches!(reply, Ok(CommitReply::Pending)),
                "{reply:?}"
            );
        }
        match again.unwrap() {
            ReserveReply::Reserved(again) => {
                let again = node.admission.commit(again).await;
                assert!(is_committed(&again), "{again:?}");
            }
            // The commit was stored before the question came.
            ReserveReply::Existing(_) => {}
            reply => panic!("{reply:?}"),
        }
        let created = node.admission.created(vm).await.unwrap();
        assert_eq!(node.finished(&created.operation).await.error, None);
        assert_eq!(node.vms.list(&node.admin()).await.unwrap().len(), round + 1);
    }
}

async fn reserved(node: &Node, vm: VmId, called: &str) -> Signed<Reservation> {
    let body = create(called, json!({}));
    match node.reserve(vm, &body).await.unwrap() {
        ReserveReply::Reserved(reservation) => reservation,
        reply => panic!("{reply:?}"),
    }
}

#[tokio::test]
async fn a_reservation_that_lapsed_gives_its_name_back() {
    let world = World::new();
    let node = world.boot().await;
    // Between two looks of the node, so that only the requests can notice the time.
    let _look = world.host.hold_a_look().await;
    let (lapsed, kept) = (node.new_id(), node.new_id());
    reserved(&node, lapsed, "web").await;
    world.clock.pass(Millis(RESERVATION_TTL.0 * 2 / 3));
    let kept = reserved(&node, kept, "other").await;
    world.clock.pass(Millis(RESERVATION_TTL.0 * 2 / 3));
    let reply = node.admission.commit(kept).await.unwrap();
    assert!(matches!(reply, CommitReply::Committed(_)), "{reply:?}");
    reserved(&node, node.new_id(), "web").await;
}

#[tokio::test]
async fn a_repeated_commit_does_not_bring_a_deleted_vm_back() {
    let world = World::new();
    let node = world.boot().await;
    let vm = node.new_id();
    let reservation = reserved(&node, vm, "web").await;
    for _ in 0..2 {
        let reply = node.admission.commit(reservation.clone()).await.unwrap();
        assert!(matches!(reply, CommitReply::Committed(_)), "{reply:?}");
    }
    let created = node.admission.created(vm).await.unwrap();
    node.finished(&created.operation).await;
    let permit = node.on("vm.delete", vm).await;
    let deleted = node.vms.delete(&permit, DeleteOptions::default()).await;
    node.finished(&deleted.unwrap()).await;

    let gone = node.admission.commit(reservation).await.unwrap_err();
    assert_eq!(gone.code, ProblemCode::AlreadyExists);
}

#[tokio::test]
async fn a_create_that_failed_is_told_apart_from_one_that_nobody_knows() {
    let world = World::new();
    let node = world.boot().await;
    let digest = world.storage.add_image("debian", 3).to_string();
    let body = json!({
        "name": "web",
        "pins": { "debian": digest },
        "spec": { "disks": { "root": { "source": { "image": "debian" }, "size": 1 } } },
    });
    let vm = node.new_id();
    let ReserveReply::Reserved(reservation) = node.reserve(vm, &body).await.unwrap() else {
        panic!("no room");
    };
    node.admission.commit(reservation).await.unwrap();
    node.eventually("the create has failed", async || {
        let why = node.admission.created(vm).await.err()?;
        why.detail.contains("needs 3 GiB").then_some(())
    })
    .await;

    let unknown = node.admission.created(node.new_id()).await.unwrap_err();
    assert_eq!(unknown.code, ProblemCode::NotFound);

    // One that fails late leaves a VM, and is not why that is gone when somebody deletes it.
    world.host.fake.refuse_next(
        |request| {
            matches!(request, HostRequest::Core(CoreRequest::Unit { verb, .. }) if *verb == UnitVerb::Start)
        },
        HostRefusal::new(RefusalKind::Io, "systemd does not answer"),
    );
    let vm = node.new_id();
    let reservation = reserved(&node, vm, "db").await;
    node.admission.commit(reservation).await.unwrap();
    let created = node.admission.created(vm).await.unwrap();
    assert!(node.finished(&created.operation).await.error.is_some());
    assert!(node.admission.created(vm).await.is_ok());
    let permit = node.on("vm.delete", vm).await;
    let deleted = node.vms.delete(&permit, DeleteOptions::default()).await;
    node.finished(&deleted.unwrap()).await;
    let gone = node.admission.created(vm).await.unwrap_err();
    assert_eq!(gone.code, ProblemCode::AlreadyExists, "{gone:?}");
}

#[tokio::test]
async fn a_commit_that_another_one_overtakes_hears_of_its_vm() {
    let world = World::new();
    let node = world.boot().await;
    for is_deleted in [false, true] {
        let vm = node.new_id();
        let reservation = reserved(&node, vm, "web").await;
        // All reads use one worker. Keep it busy until the first commit has queued its
        // lookup, or the whole commit can finish on its first poll.
        let (release, wait) = mpsc::channel();
        let held = world.store.read(move |_| {
            let _ = wait.recv();
            Ok(())
        });
        tokio::pin!(held);
        let mut slow = node.admission.commit(reservation.clone());
        tokio::select! {
            biased;
            result = &mut held => panic!("{result:?}"),
            reply = &mut slow => panic!("{reply:?}"),
            () = ready(()) => {}
        }
        release.send(()).unwrap();
        held.await.unwrap();
        let reply = node.admission.commit(reservation).await;
        assert!(matches!(reply, Ok(CommitReply::Committed(_))), "{reply:?}");
        let created = node.admission.created(vm).await.unwrap();
        assert_eq!(node.finished(&created.operation).await.error, None);
        let delete = async || {
            let permit = node.on("vm.delete", vm).await;
            let deleted = node.vms.delete(&permit, DeleteOptions::default()).await;
            node.finished(&deleted.unwrap()).await;
        };
        if is_deleted {
            delete().await;
            assert_eq!(slow.await.unwrap_err().code, ProblemCode::AlreadyExists);
        } else {
            let reply = slow.await;
            assert!(matches!(reply, Ok(CommitReply::Committed(_))), "{reply:?}");
            delete().await;
        }
    }
}

#[tokio::test]
async fn a_late_commit_does_not_spoil_a_newer_reservation() {
    let world = World::new();
    let node = world.boot().await;
    let vm = node.new_id();
    let first = reserved(&node, vm, "web").await;
    world.clock.pass(Millis(RESERVATION_TTL.0 + 1));
    let second = reserved(&node, vm, "web").await;
    let reply = node.admission.commit(first).await.unwrap();
    assert!(matches!(reply, CommitReply::Expired), "{reply:?}");
    let reply = node.admission.commit(second).await.unwrap();
    assert!(matches!(reply, CommitReply::Committed(_)), "{reply:?}");
}
