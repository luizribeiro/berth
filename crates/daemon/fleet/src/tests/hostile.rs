//! A member of the fleet that has its own keys and no good intentions.

use berth_api::{
    AppendChange, AuditRecord, Method, Payload, Problem, ProblemCode, RosterHead, RosterPage,
    RosterSync, Verdict,
};
use berth_auth::{
    ChannelPrincipal, OwnerChain, Principal, RequestTarget, Signed, SignerId, Target, WorkloadId,
};
use berth_fleet_core::{
    CallerEvidence, HandOver, Origin, QuoteRequest, ReserveReply, ReserveRequest, RosterOp,
    VmRecord,
};
use berth_types::{Blake3, Bytes64, DeviceId, Epoch, Incarnation, Millis, VmId, VmRef};
use serde_json::Value;

use super::world::{DEVICE, World, as_node, key, name, vm, with_proof};

/// Which nodes play which part.
const HOME: usize = 0;
const VICTIM: usize = 1;
const HOSTILE: usize = 2;
/// Its key.
const ITS_KEY: u8 = HOSTILE as u8 + 1;

async fn world() -> World {
    World::fleet(&["berth-1", "berth-2", "berth-3"]).await
}

fn assert_refused<T>(result: Result<T, Problem>, status: u16) {
    match result {
        Ok(_) => panic!("the request was not refused"),
        Err(problem) => assert_eq!(problem.status, status, "{problem:?}"),
    }
}

/// Asks the victim as the hostile node, with a proof that the node signs itself.
async fn ask<R: Payload + serde::de::DeserializeOwned>(
    world: &World,
    path: &str,
    body: &impl serde::Serialize,
) -> Result<R, Problem> {
    let body = serde_json::to_vec(body).unwrap();
    let mut request = crate::peers::request(Method::Post, path, body.clone().into()).unwrap();
    let node = &world.nodes[HOSTILE];
    let target = RequestTarget::Node(world.nodes[VICTIM].id());
    world.sign(&node.signer(), &mut request, target, &body, None);
    world.send(as_node(node), VICTIM, request).await
}

fn reserve(vm: VmId, body: Vec<u8>, evidence: CallerEvidence) -> ReserveRequest {
    ReserveRequest {
        vm,
        create: Bytes64(body),
        evidence,
        manager: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn it_is_not_the_home() {
    let world = world().await;
    let hostile = &world.nodes[HOSTILE];
    let heads: Vec<_> = world
        .nodes
        .iter()
        .map(|node| node.roster().head())
        .collect();
    let roster = hostile.roster();
    let ops = [
        // To another pool.
        RosterOp::SetNode {
            node: hostile.id(),
            name: name("berth-3"),
            labels: Default::default(),
            pools: [name("trusted")].into(),
            explicit_only: false,
            managed_by: None,
        },
        RosterOp::TransferHome { node: hostile.id() },
        RosterOp::RemoveNode {
            node: world.nodes[VICTIM].id(),
        },
    ];
    for op in ops {
        let change = roster.next(op, hostile.deps.clock.now(), Origin::Authority);
        let signed = Signed::sign(&change, &key(ITS_KEY)).unwrap();
        for node in &world.nodes {
            let appended = AppendChange::Change(signed.clone());
            assert!(node.fleet.fleet.append(appended, None).await.is_err());
        }
        let sync = RosterSync {
            head: RosterHead {
                epoch: change.epoch,
                seq: change.seq,
                head: signed.digest(),
            },
            changes: vec![signed],
            tombstones: Vec::new(),
        };
        let page: RosterPage = ask(&world, "/v1/node/roster", &sync).await.unwrap();
        assert_eq!(page.head, heads[VICTIM].2);
    }
    let same: Vec<_> = world
        .nodes
        .iter()
        .map(|node| node.roster().head())
        .collect();
    assert_eq!(same, heads);
}

#[tokio::test(flavor = "multi_thread")]
async fn it_speaks_only_for_its_own_users_and_guests() {
    let world = world().await;
    let (hostile, victim) = (&world.nodes[HOSTILE], &world.nodes[VICTIM]);
    let guest = |on: usize| {
        let (vm, node) = (
            VmId::new(berth_types::UnixMillis(9), [9; 10]),
            world.nodes[on].id(),
        );
        let root = victim.creator("alice");
        ChannelPrincipal::Workload(WorkloadId {
            vm,
            node,
            incarnation: Incarnation::new(berth_types::UnixMillis(9), [1; 10]),
            project: victim.project("default"),
            chain: OwnerChain::new(root, vm, node),
        })
    };
    let ask = async |on_behalf: ChannelPrincipal| {
        let path = "/v1/vms/web/stop";
        let mut request = crate::peers::request(Method::Post, path, Default::default()).unwrap();
        let target = RequestTarget::Node(victim.id());
        world.sign(
            &hostile.signer(),
            &mut request,
            target,
            b"",
            Some(on_behalf),
        );
        let seen: Result<Value, _> = world.send(as_node(hostile), VICTIM, request).await;
        seen
    };
    assert_refused(ask(guest(VICTIM)).await, 401);
    let seen = ask(guest(HOSTILE)).await.unwrap();
    assert!(seen["principal"]["workload"].is_object(), "{seen}");

    // It cannot say on which node a user is, so this is root of the hostile node itself.
    let root = ChannelPrincipal::LocalAdmin {
        uid: 0,
        manifest: None,
    };
    let seen = ask(root).await.unwrap();
    let who: Principal = serde_json::from_value(seen["principal"].clone()).unwrap();
    assert_eq!(who, hostile.root());
    let target = Target::new_vm(name("default"), victim.id());
    assert_refused(victim.permit("vm.create", &who, &target), 403);

    // Nobody mapped this uid to alice.
    let alice = ChannelPrincipal::LocalUser {
        uid: 1000,
        user: name("alice"),
    };
    assert_refused(ask(alice).await, 401);
}

#[tokio::test(flavor = "multi_thread")]
async fn it_cannot_use_a_proof_for_anything_else() {
    let world = world().await;
    let (home, hostile, victim) = (
        &world.nodes[HOME],
        &world.nodes[HOSTILE],
        &world.nodes[VICTIM],
    );
    let get = |target: RequestTarget| {
        let mut request =
            crate::peers::request(Method::Get, "/v1/vms/web", Default::default()).unwrap();
        world.sign(&world.laptop(HOME), &mut request, target, b"", None)
    };
    let send = async |method: Method, path: &str, proof| {
        let request = with_proof(method, path, Vec::new(), &proof);
        let done: Result<Value, _> = world.send(as_node(hostile), VICTIM, request).await;
        done
    };
    // The caller asked the hostile node, which makes something else of it on a third one.
    let to_it = || get(RequestTarget::Node(hostile.id()));
    assert_refused(send(Method::Get, "/v1/vms/web", to_it()).await, 401);
    assert_refused(send(Method::Delete, "/v1/vms/web", to_it()).await, 401);
    let to_victim = || get(RequestTarget::Node(victim.id()));
    assert_refused(send(Method::Delete, "/v1/vms/web", to_victim()).await, 401);
    assert_refused(send(Method::Get, "/v1/vms/db", to_victim()).await, 401);

    // The caller asked the home node to collect answers.
    let of_home = get(RequestTarget::Fanout { via: home.id() });
    assert_refused(send(Method::Get, "/v1/vms/web", of_home.clone()).await, 401);
    let by_home = with_proof(Method::Get, "/v1/vms/web", Vec::new(), &of_home);
    let answer: Value = world.send(as_node(home), VICTIM, by_home).await.unwrap();
    assert_eq!(answer["localOnly"], true);
}

/// The node that took the request has found nothing wrong with it, so it is of a later version.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_a_node_does_not_know_is_something_that_it_cannot_do() {
    let world = world().await;
    let nodes: Vec<_> = world.nodes.iter().map(|node| node.id()).collect();
    let mut create = vm("web", 1024);
    create.spec.cpu.vcpus = Some(0);
    let (body, evidence) = world.evidence(HOSTILE, &create, nodes, None);
    let asked = reserve(create.id.unwrap(), body, evidence);
    let asked = ask::<ReserveReply>(&world, "/v1/node/reserve", &asked).await;
    let refused = asked.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Unsupported);
    assert_eq!(refused.fields[0].path, "spec.cpu.vcpus");

    let mut newer = serde_json::to_value(vm("web", 1024)).unwrap();
    newer["spec"]["cpu"]["cores"] = 2.into();
    let refused = crate::answers::parse_create(newer.to_string().as_bytes()).unwrap_err();
    assert_eq!(refused.code, ProblemCode::Unsupported);
    assert!(refused.detail.contains("cores"), "{refused:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn it_cannot_create_vms_with_the_requests_of_others() {
    let world = world().await;
    let (hostile, victim) = (&world.nodes[HOSTILE], &world.nodes[VICTIM]);
    let nodes: Vec<_> = world.nodes.iter().map(|node| node.id()).collect();
    let create = vm("web", 1024);
    let id = create.id.unwrap();

    // The caller chose the home node as the coordinator.
    let (body, evidence) = world.evidence(HOME, &create, nodes.clone(), None);
    let quote = QuoteRequest {
        vm: id,
        create: Blake3::of(&body),
        evidence: evidence.clone(),
    };
    let quoted: Result<berth_fleet_core::QuoteReply, _> =
        ask(&world, "/v1/node/quote", &quote).await;
    assert_refused(quoted, 401);
    let asked = reserve(id, body.clone(), evidence);
    let asked = ask::<ReserveReply>(&world, "/v1/node/reserve", &asked).await;
    assert_refused(asked, 401);

    // The caller chose the hostile node, but not this node.
    let (body, evidence) = world.evidence(HOSTILE, &create, vec![hostile.id()], None);
    let asked = reserve(id, body.clone(), evidence);
    let asked = ask::<ReserveReply>(&world, "/v1/node/reserve", &asked).await;
    assert_refused(asked, 401);

    // It is the coordinator, and changes what was asked for.
    let (body, evidence) = world.evidence(HOSTILE, &create, nodes.clone(), None);
    let mut larger = create.clone();
    larger.spec.memory.mib = Some(berth_types::MiB(4096));
    let larger = serde_json::to_vec(&larger).unwrap();
    let asked = reserve(id, larger, evidence.clone());
    assert_refused(
        ask::<ReserveReply>(&world, "/v1/node/reserve", &asked).await,
        401,
    );
    let managed = ReserveRequest {
        manager: Some(name("nix").into()),
        ..reserve(id, body.clone(), evidence.clone())
    };
    assert_refused(
        ask::<ReserveReply>(&world, "/v1/node/reserve", &managed).await,
        401,
    );
    assert!(victim.fake.state().held.is_empty());

    // What the caller did ask for is good for one VM.
    let good = reserve(id, body.clone(), evidence.clone());
    let reserved = ask::<ReserveReply>(&world, "/v1/node/reserve", &good).await;
    assert!(matches!(reserved, Ok(ReserveReply::Reserved(_))));
    let another = VmId::new(berth_types::UnixMillis(3), [3; 10]);
    let second = reserve(another, body, evidence);
    assert_refused(
        ask::<ReserveReply>(&world, "/v1/node/reserve", &second).await,
        401,
    );
    let state = victim.fake.state();
    assert_eq!(state.held.len(), 1);

    // Whoever reads the log finds each attempt and the node that made it.
    let forged = |record: &&AuditRecord| {
        let it = Principal::Node { node: hostile.id() };
        matches!(record.verdict, Verdict::Unauthenticated { .. }) && record.principal == Some(it)
    };
    let ops: Vec<_> = (state.audit.iter().filter(forged))
        .map(|record| record.op.as_str())
        .collect();
    let (quote, reserve) = ("noderpc.quote", "noderpc.reserve");
    assert_eq!(ops, [quote, reserve, reserve, reserve, reserve, reserve]);
}

#[tokio::test(flavor = "multi_thread")]
async fn it_cannot_create_vms_in_its_own_name_elsewhere() {
    let world = world().await;
    let (hostile, victim) = (&world.nodes[HOSTILE], &world.nodes[VICTIM]);
    let create = vm("web", 1024);
    let body = serde_json::to_vec(&create).unwrap();
    let mut request = crate::peers::request(Method::Post, "/v1/vms", body.clone().into()).unwrap();
    let target = RequestTarget::Place {
        via: hostile.id(),
        nodes: vec![victim.id()],
    };
    let root = ChannelPrincipal::LocalAdmin {
        uid: 0,
        manifest: None,
    };
    let proof = world.sign(&hostile.signer(), &mut request, target, &body, Some(root));
    let evidence = CallerEvidence {
        proof,
        headers: vec![("content-type".into(), "application/json".into())],
        lease: None,
    };
    let asked = reserve(create.id.unwrap(), body, evidence);
    let reply = ask::<ReserveReply>(&world, "/v1/node/reserve", &asked).await;
    assert!(matches!(reply, Ok(ReserveReply::Refuse(_))), "{reply:?}");
    let state = victim.fake.state();
    assert!(state.held.is_empty());
    assert!(matches!(state.audit[0].verdict, Verdict::Deny { .. }));
    assert_eq!(state.audit[0].principal, Some(hostile.root()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proof_is_not_good_again_after_a_restart() {
    let mut world = world().await;
    let nodes: Vec<_> = world.nodes.iter().map(|node| node.id()).collect();
    let create = vm("web", 1024);
    let (body, evidence) = world.evidence(HOSTILE, &create, nodes, None);
    let good = reserve(create.id.unwrap(), body, evidence);
    let reserved = ask::<ReserveReply>(&world, "/v1/node/reserve", &good).await;
    assert!(matches!(reserved, Ok(ReserveReply::Reserved(_))));
    world.restart(VICTIM).await.unwrap();
    assert!(world.nodes[VICTIM].fake.state().held.is_empty());
    let again = ask::<ReserveReply>(&world, "/v1/node/reserve", &good).await;
    assert_refused(again, 401);
}

#[tokio::test(flavor = "multi_thread")]
async fn it_cannot_take_the_vm_of_another_node() {
    let world = world().await;
    let create = vm("web", 1024);
    let id = create.id.unwrap();
    let guest = (world.nodes[VICTIM].fake).run(&create, &World::alice());
    let home = &world.nodes[HOME].fleet.fleet;
    let project = name("default");

    // A record that names the victim counts only with the victim's signature.
    let mut record = guest.signed.peek_unverified().unwrap();
    record.name = name("other");
    let forged = Signed::sign(&record, &key(ITS_KEY)).unwrap();
    let hostile = &world.nodes[HOSTILE];
    hostile.fake.state().forged = vec![forged];
    let found = home.locate(&VmRef::Id(id), &project).await.unwrap();
    let found = found.peek_unverified().unwrap();
    assert_eq!(
        (found.node, found.name),
        (world.nodes[VICTIM].id(), name("web"))
    );
    let other = home.locate(&VmRef::Name(name("other")), &project).await;
    assert_eq!(other.unwrap_err().code, ProblemCode::NotFound);

    // It can say that it has the VM, which stops everybody from guessing which of the two is real.
    let mut own = hostile.fake.record(&guest.create, id, &guest.by);
    let claim = |own: &VmRecord| {
        hostile.fake.state().forged = vec![Signed::sign(own, &key(ITS_KEY)).unwrap()];
    };
    for epoch in [1, 9] {
        own.epoch = Epoch(epoch);
        claim(&own);
        let twice = home.locate(&VmRef::Id(id), &project).await.unwrap_err();
        assert_eq!(twice.code, ProblemCode::ClaimedTwice);
    }

    // Unless the victim gave it the VM. Then an old record of the victim takes nothing back.
    let victim = &world.nodes[VICTIM];
    let given = HandOver {
        fleet: own.fleet,
        vm: id,
        from: victim.id(),
        to: hostile.id(),
        epoch: own.epoch,
        content: Blake3::of(b"definition and disks"),
        at: own.at,
    };
    own.hand_overs = vec![Signed::sign(&given, &*victim.deps.node.signer).unwrap()];
    claim(&own);
    let former = &victim.fleet.fleet;
    for asked in [home, former] {
        let found = asked.locate(&VmRef::Id(id), &project).await.unwrap();
        assert_eq!(found.peek_unverified().unwrap().node, hostile.id());
    }
    let (by_id, alice) = (VmRef::Id(id), World::alice());
    let checked = former.check_alone(&by_id, &project, &alice).await;
    let refused = checked.unwrap_err();
    assert_eq!(refused.code, ProblemCode::ClaimedTwice);
    assert!(refused.detail.contains("gave the VM"), "{refused:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn it_gets_no_vm_that_is_meant_for_others() {
    let world = world().await;
    let mut create = vm("web", 1024);
    create.spec.placement.require.not_on = [name("berth-3")].into();
    let hostile = &world.nodes[HOSTILE];
    hostile.fake.run(&create, &World::alice());
    let refused = world.create(HOME, &create).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::AlreadyExists);
    assert!(refused.detail.contains("berth-3"), "{refused:?}");
    let refused = world.plan(HOME, &create).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::AlreadyExists);
}

#[tokio::test(flavor = "multi_thread")]
async fn it_learns_nothing_of_a_vm_for_a_caller_who_may_not_see_it() {
    let world = world().await;
    let (hostile, victim) = (&world.nodes[HOSTILE], &world.nodes[VICTIM]);
    let guest = victim.fake.run(&vm("web", 1024), &World::alice());
    let id = guest.create.id.unwrap();
    // Root of the hostile node wants a VM, and gives it the id of one that is there.
    let mut own = vm("web", 2048);
    own.id = Some(id);
    let body = serde_json::to_vec(&own).unwrap();
    let mut request = crate::peers::request(Method::Post, "/v1/vms", body.clone().into()).unwrap();
    let target = RequestTarget::Place {
        via: hostile.id(),
        nodes: vec![victim.id()],
    };
    let root = ChannelPrincipal::LocalAdmin {
        uid: 0,
        manifest: None,
    };
    let proof = world.sign(&hostile.signer(), &mut request, target, &body, Some(root));
    let evidence = CallerEvidence {
        proof,
        headers: vec![("content-type".into(), "application/json".into())],
        lease: None,
    };
    let asked = reserve(id, body, evidence);
    let told = ask::<Value>(&world, "/v1/node/created", &asked).await;
    assert_refused(told, 403);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_device_creates_nothing_elsewhere() {
    let world = world().await;
    let nodes: Vec<_> = world.nodes.iter().map(|node| node.id()).collect();
    let create = vm("web", 1024);
    let (body, evidence) = world.evidence(HOSTILE, &create, nodes, None);
    let laptop = SignerId::Device(DeviceId::from_digest(
        &berth_auth::Signer::public(&key(DEVICE)).digest(),
    ));
    let tombstone = berth_fleet_core::Tombstone {
        fleet: world.nodes[HOME].roster().fleet_id(),
        what: berth_fleet_core::Removed::Key(laptop),
        at: world.nodes[HOME].deps.clock.now().after(Millis(1)),
    };
    let tombstone = Signed::sign(&tombstone, &key(super::world::AUTHORITY)).unwrap();
    // The hostile node keeps this for itself, which does not help it.
    (world.nodes[VICTIM].fleet.fleet)
        .append(AppendChange::Tombstone(tombstone), None)
        .await
        .unwrap();
    let asked = reserve(create.id.unwrap(), body, evidence);
    let asked = ask::<ReserveReply>(&world, "/v1/node/reserve", &asked).await;
    assert_refused(asked, 401);
}
