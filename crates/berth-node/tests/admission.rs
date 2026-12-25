//! Who gets a VM, and with which identity.
#![allow(clippy::unwrap_used)]

mod common;

use berth_api::{AskProject, CreateVm, ProblemCode, ProjectStep, Vm};
use berth_auth::{
    Ceilings, ChannelPrincipal, Creator, GrantResolved, GrantSpec, Lease, Nodes, OwnerChain,
    Policy, PolicyKind, PolicyObject, PolicySpec, Principal, Privilege, ProjectSpec, Signed,
    SoftwareKey, Target, WorkloadId,
};
use berth_fleet_core::{
    CommitReply, OutcomeReply, RESERVATION_TTL, Refusal, RefusalClass, Reservation, ReserveReply,
    ReserveRequest, RosterOp,
};
use berth_privd_proto::{CoreRequest, HostRequest, StorageRequest, VolumeOp};
use berth_service::{Ask, DeleteOptions, FleetService, Needs, PowerVerb, projects::close_project};
use berth_spec::VmPhase;
use berth_store::Tx;
use berth_types::{
    Bytes64, GiB, Incarnation, Labels, LeaseId, MiB, Millis, UnixMillis, VmId, VmRef,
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
        VolumeOp::CreateBlank { vm: Some(_), .. } => Some("blank"),
        VolumeOp::CreateNvram { .. } => Some("nvram"),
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
async fn a_vm_gets_its_images_volumes_and_seed_before_it_starts() {
    let world = World::new();
    let node = world.boot().await;
    let digest = world.storage.add_image("debian", 3);
    world.storage.add_volume("photos", 1).await;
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
    let now = berth_service::Clock::now(now).0;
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
    assert!(matches!(outcome, OutcomeReply::Unknown), "{outcome:?}");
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
    let advert = advert.peek_unverified().unwrap();
    let most = advert.capacity.memory.0;
    let half = json!({ "memory": { "mib": most / 2 + 1 } });
    node.create("first", half.clone()).await;
    let reply = node.reserve(node.new_id(), &create("second", half)).await;
    let ReserveReply::Refuse(refusal) = reply.unwrap() else {
        panic!("overcommitted");
    };
    assert_eq!(refusal.class, RefusalClass::Capacity);

    let disk = json!({ "disks": { "data": { "source": "blank", "size": 65_536 } } });
    let reply = node.reserve(node.new_id(), &create("third", disk)).await;
    let ReserveReply::Refuse(refusal) = reply.unwrap() else {
        panic!("overcommitted");
    };
    assert_eq!(refusal.class, RefusalClass::Capacity);
}

fn forward(host_port: Option<u16>) -> serde_json::Value {
    let forward = json!({ "guestPort": 22, "hostPort": host_port });
    json!({ "nics": { "lan": { "forwards": { "ssh": forward } } } })
}

fn port(vm: &Vm) -> u16 {
    vm.status.forwards[0].host.port()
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

/// What a sandbox of a guest needs.
fn needs(node: &Node, memory: u32) -> Needs {
    let create = sandbox(None, memory).to_string();
    let mut create: CreateVm = serde_json::from_str(&create).unwrap();
    create.project = name("lab");
    let nodes = node.deps.late.fleet().unwrap().node_facts();
    Needs::of(&Ask {
        create: &create,
        me: node.me(),
        nodes: &nodes,
        candidates: &[node.me()],
        image_sizes: &[].into(),
        volumes: &[].into(),
    })
    .unwrap()
}

fn sandbox(id: Option<VmId>, memory: u32) -> serde_json::Value {
    json!({
        "id": id,
        "name": "child",
        "project": "whatever-the-guest-says",
        "spec": {
            "class": "sandbox",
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
        grant: name("agents"),
        child,
        chain: who.chain.clone(),
        project: name("lab"),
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
    let creator = node.admin().creator(&Nodes::new()).unwrap();
    let who = WorkloadId {
        vm: parent,
        incarnation: Incarnation::new(node.deps.clock.now(), [1; 10]),
        node: node.me(),
        project: name("default"),
        chain: OwnerChain::new(creator, parent, node.me()),
    };
    let roster = node.deps.late.fleet().unwrap().roster();
    let mut context = roster.auth(node.me(), node.deps.clock.now());
    let policy = with_grant(context.policy, parent, node.me());
    context.policy = &policy;
    let small = needs(&node, 256);
    let permit = node.permit_for(
        &context,
        &Principal::Workload(who.clone()),
        "vm.create",
        &Target::new_vm(name("lab"), node.me()),
        &small.uses,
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
    let refusals = [
        ask(child, sandbox(None, 256), None).await,
        ask(
            child,
            sandbox(Some(child), 256),
            Some(lease(&node, &who, child, 256)),
        )
        .await,
        ask(
            child,
            sandbox(None, 256),
            Some(lease(&node, &who, other, 256)),
        )
        .await,
        ask(
            child,
            sandbox(None, 256),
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
    ask(child, sandbox(None, 256), Some(forged))
        .await
        .unwrap_err();

    let reply = ask(
        child,
        sandbox(None, 256),
        Some(lease(&node, &who, child, 256)),
    )
    .await;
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
}

#[tokio::test]
async fn a_vm_needs_a_project_that_stays() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let in_lab = |called| json!({ "name": called, "project": "lab", "spec": {} });
    let refused = |refusal: Refusal, class| {
        assert_eq!(
            (refusal.class, refusal.field.as_deref()),
            (class, Some("project"))
        );
    };
    // Another node may have heard of the project already, so the next one is asked.
    match node.reserve(node.new_id(), &in_lab("web")).await.unwrap() {
        ReserveReply::Refuse(refusal) => refused(refusal, RefusalClass::Policy),
        reply => panic!("{reply:?}"),
    }
    fleet.put("lab", &PolicySpec::Project(ProjectSpec::default()));
    let web = node.begin(node.new_id(), in_lab("web")).await;
    assert_eq!(node.finished(&web.operation).await.error, None);

    let close = async || {
        let created_at = fleet.roster().policy().projects[&name("lab")].created_at;
        let now = node.deps.clock.now();
        let ask = AskProject {
            project: name("lab"),
            created_at,
            asked_at: now,
            step: ProjectStep::Close,
        };
        let write = move |tx: &mut Tx<'_>| close_project(tx, &ask, now);
        node.deps.store.write(write).await.unwrap();
    };
    // The project closes after the node promised to take the VM.
    let late = node.new_id();
    let reservation = match node.reserve(late, &in_lab("late")).await.unwrap() {
        ReserveReply::Reserved(reservation) => reservation,
        reply => panic!("{reply:?}"),
    };
    close().await;
    match node.admission.commit(reservation).await.unwrap() {
        CommitReply::Refuse(refusal) => refused(refusal, RefusalClass::Invalid),
        reply => panic!("{reply:?}"),
    }
    match node.reserve(node.new_id(), &in_lab("new")).await.unwrap() {
        ReserveReply::Refuse(refusal) => refused(refusal, RefusalClass::Invalid),
        reply => panic!("{reply:?}"),
    }
    let outcome = node.admission.outcome(late).await.unwrap();
    assert!(matches!(outcome, OutcomeReply::Unknown), "{outcome:?}");

    // A copy is a new VM as well, and it is stored in a way of its own.
    let web = id(&web.vm);
    node.power(web, PowerVerb::Stop).await;
    let copy = async |called| {
        let permit = node.on_credentials("vm.clone", web).await;
        node.vms.clone_vm(&permit, node.a_clone(called)).await
    };
    assert_eq!(copy("copy").await.unwrap_err().code, ProblemCode::Conflict);
    // What is in the project already goes on.
    node.power(web, PowerVerb::Start).await;
    node.power(web, PowerVerb::Stop).await;
    fleet.apply(RosterOp::DeletePolicy {
        kind: PolicyKind::Project,
        name: name("lab"),
    });
    assert_eq!(copy("copy").await.unwrap_err().code, ProblemCode::NotFound);
    fleet.put("lab", &PolicySpec::Project(ProjectSpec::default()));
    copy("copy").await.unwrap();
}

fn with_grant(policy: &Policy, holder: VmId, node: berth_types::NodeId) -> Policy {
    let mut policy = policy.clone();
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
    let grant = PolicySpec::Grant {
        spec: Box::new(spec),
        resolved,
    };
    let object = PolicyObject::new(name("agents"), Labels::default(), None, &grant).unwrap();
    policy.put(&object, grant, UnixMillis(1));
    policy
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
