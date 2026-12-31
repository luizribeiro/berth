//! One create gives one VM, whichever node is asked and whichever node dies.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{Duration, Instant},
};

use http::HeaderValue;
use roost_api::{
    CreateVm, MANAGER_HEADER, Method, NodeSpec, PlanRequest, Problem, ProblemCode, PutRequest,
    Verdict, VmCreated,
};
use roost_auth::{
    AccessRequest, AclSpec, CONVERGER, Ceilings, ChannelPrincipal, DelegateSpec, Denied, DenyCode,
    GrantResolved, GrantSpec, GuestExposure, Lease, NodeCeiling, NodeRef, OwnerChain, Permit,
    PolicyKind, PolicyObject, PolicySpec, Principal, Privilege, RequestTarget, RoleSpec, ScopePath,
    Signed, Subject, Target, Use, UserSpec, UserVia, WorkloadId, authorize,
};
use roost_fleet_core::{
    CallerEvidence, ImageFacts, QUOTE_DEADLINE, REPLY_DEADLINE, RESERVATION_TTL, RefusalClass,
    RejectedNode, ReserveReply, ReserveRequest, RosterOp,
};
use roost_service::{Ask, Clock as _, Needs, SystemClock, WriteOptions, settings};
use roost_spec::PlacementTarget;
use roost_types::{
    Bytes64, GiB, ImageFormat, Incarnation, Labels, LeaseId, Manager, MiB, Millis, Name, NodeId,
    ReservationId, Sha256, UnixMillis, VmId, VmRef,
};
use serde_json::json;
use tokio::time::sleep;

use super::{
    rosters::submit,
    world::{Dies, TestNode, World, eventually, name, vm},
};
use crate::{
    peers::request,
    records::{AbortRecord, CommitRecord, CommitState},
};

/// A debug build takes so long for a signature that a node looks far away, so the numbers in these
/// tests are far apart.
fn with_memory(world: &World, memory: &[u64]) {
    for (node, memory) in world.nodes.iter().zip(memory) {
        node.fake.state().capacity.memory = MiB(*memory);
    }
}

async fn make_project(world: &World, called: &str) {
    let project = PolicySpec::Project(Default::default());
    let project = PolicyObject::new(name(called), Labels::default(), None, &project).unwrap();
    let made = submit(&world.nodes[0], RosterOp::PutPolicy(Box::new(project)));
    made.await.unwrap();
    world.agree().await;
}

pub fn place_of(created: &VmCreated) -> NodeId {
    created.vm.status.node.id
}

fn holders(world: &World, vm: VmId) -> Vec<NodeId> {
    let holds = |node: &&Arc<TestNode>| node.fake.state().vms.contains_key(&vm);
    world
        .nodes
        .iter()
        .filter(holds)
        .map(|node| node.id())
        .collect()
}

async fn shape(world: &World, at: usize, role: &str, pool: Option<&str>, explicit_only: bool) {
    let home = &world.nodes[0];
    let node = NodeRef::Id(world.nodes[at].id());
    let target = home.fleet.fleet.node_target(&node).await.unwrap();
    let permit = home.permit("node.put", &World::alice(), &target).unwrap();
    let put = PutRequest {
        labels: serde_json::from_value(serde_json::json!({ "role": role })).unwrap(),
        spec: NodeSpec {
            pools: pool.map(name).into_iter().collect(),
            explicit_only,
        },
    };
    let done = home
        .fleet
        .fleet
        .put_node(&permit, put, WriteOptions::default());
    done.await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_goes_where_the_most_is_free() {
    let world = World::fleet(&["roost-1", "roost-2", "roost-3"]).await;
    with_memory(&world, &[1100, 1100, 65536]);
    let created = world.create(0, &vm("web", 1024)).await.unwrap();
    assert_eq!(place_of(&created), world.nodes[2].id());
    let guest = world.nodes[2].fake.state().vms.values().next().cloned();
    assert_eq!(guest.unwrap().by, World::alice());
    let audit = world.nodes[2].fake.state().audit.clone();
    assert_eq!((audit.len(), audit[0].op.as_str()), (1, "vm.create"));
}

#[tokio::test(flavor = "multi_thread")]
async fn constraints_come_before_free_memory() {
    let world = World::fleet(&["roost-1", "roost-2", "roost-3"]).await;
    with_memory(&world, &[1100, 32768, 65536]);
    shape(&world, 1, "build", Some("lab"), false).await;
    shape(&world, 2, "build", None, true).await;
    world.agree().await;
    let [small, middle, large] = [0, 1, 2].map(|at| world.nodes[at].id());

    let mut create = vm("anywhere", 1024);
    let created = world.create(0, &create).await.unwrap();
    assert_eq!(place_of(&created), middle, "nobody asked for the largest");

    create = vm("build", 1024);
    let labels = serde_json::json!({ "role": "build" });
    create.spec.placement.require.node_labels = serde_json::from_value(labels).unwrap();
    assert_eq!(place_of(&world.create(0, &create).await.unwrap()), middle);

    create = vm("lab", 1024);
    create.spec.placement.target = PlacementTarget::Pool(name("lab"));
    assert_eq!(place_of(&world.create(2, &create).await.unwrap()), middle);

    create = vm("not-there", 1024);
    create.spec.placement.require.not_on = [name("roost-2")].into();
    assert_eq!(place_of(&world.create(0, &create).await.unwrap()), small);

    create = vm("named", 1024);
    create.spec.placement.target = PlacementTarget::Node(name("roost-3"));
    assert_eq!(place_of(&world.create(0, &create).await.unwrap()), large);

    create = vm("nowhere", 1024);
    create.spec.placement.target = PlacementTarget::Pool(name("other"));
    let refused = world.create(0, &create).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::NoCapacity);
    assert!(refused.detail.contains("roost-2"), "{refused:?}");
}

fn has_image(node: &TestNode, called: &str, content: &[u8]) -> Sha256 {
    let digest = Sha256::of(content);
    let facts = ImageFacts {
        digest,
        format: ImageFormat::Raw,
        arch: None,
        size: 7,
        virtual_size: 1 << 30,
    };
    node.fake.state().images.push((name(called), facts));
    digest
}

fn from_image(image: &str) -> CreateVm {
    let mut create = vm("web", 1024);
    let root = json!({ "source": { "image": image }, "size": 4 });
    let root = serde_json::from_value(root).unwrap();
    create.spec.disks.insert(Name::root_disk(), root);
    create
}

/// Whoever is asked, an image is where it was pulled to.
#[tokio::test(flavor = "multi_thread")]
async fn a_vm_goes_to_a_node_that_knows_the_name_of_its_image() {
    let world = World::fleet(&["roost-1", "roost-2", "roost-3"]).await;
    with_memory(&world, &[65536, 4096, 65536]);
    let [first, second, third] = [0, 1, 2].map(|at| &world.nodes[at]);
    let debian = has_image(second, "debian", b"trixie");
    let mut create = from_image("debian");
    let plan = world.explain(0, &create).await.unwrap();
    let chosen: Vec<_> = plan.decision.chosen.iter().map(|node| node.node).collect();
    assert_eq!(chosen, [second.id()]);
    assert_eq!(plan.pins, [(name("debian"), debian)].into());
    let why: Vec<_> = (plan.decision.rejected.iter())
        .flat_map(|node| node.reasons.clone())
        .collect();
    assert_eq!(why, ["does not have the image debian"; 2]);
    create.pins = plan.pins;
    let created = world.create_on(0, &create, &[1]).await.unwrap();
    assert_eq!(place_of(&created), second.id());
    // The content of a digest is the same everywhere, and still only one node has it.
    let by_digest = from_image(&format!("sha256:{debian}"));
    assert_eq!(world.plan(0, &by_digest).await.unwrap(), [1]);
    // This node can give it to the others.
    assert_eq!(world.plan(1, &from_image("debian")).await.unwrap().len(), 3);

    let mut elsewhere = from_image("debian");
    elsewhere.spec.placement.target = PlacementTarget::Node(name("roost-3"));
    let refused = world.plan(0, &elsewhere).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::NotFound);
    let hint = refused.hint.unwrap();
    assert!(hint.contains("--via roost-2"), "{hint}");
    // Nobody trusts that node with what runs on others.
    shape(&world, 1, "lab", None, true).await;
    world.agree().await;
    let refused = world.plan(0, &elsewhere).await.unwrap_err();
    let hint = refused.hint.unwrap();
    assert!(!hint.contains("roost-2"), "{hint}");
    shape(&world, 1, "lab", None, false).await;
    world.agree().await;

    has_image(third, "debian", b"trixie");
    let either = world.plan(0, &from_image("debian")).await.unwrap();
    assert_eq!(either.len(), 2, "{either:?}");
    has_image(first, "debian", b"bookworm");
    let own = world.explain(0, &from_image("debian")).await.unwrap();
    assert_eq!(own.pins[&name("debian")], Sha256::of(b"bookworm"));
}

/// Otherwise one node of the fleet could choose what runs on all others.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_node_calls_an_image_counts_on_that_node_alone() {
    let world = World::fleet(&["roost-1", "roost-2", "roost-3"]).await;
    let [_, good, hostile] = [0, 1, 2].map(|at| &world.nodes[at]);
    has_image(hostile, "debian", b"evil");
    assert_eq!(world.plan(0, &from_image("debian")).await.unwrap(), [2]);
    has_image(good, "debian", b"trixie");
    let refused = world.plan(0, &from_image("debian")).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Conflict);
    for node in ["roost-2", "roost-3"] {
        assert!(refused.detail.contains(node), "{refused:?}");
    }

    shape(&world, 2, "lab", None, true).await;
    world.agree().await;
    let plan = world.explain(0, &from_image("debian")).await.unwrap();
    assert_eq!(plan.pins[&name("debian")], Sha256::of(b"trixie"));
    good.fake.state().images.clear();
    let refused = world.plan(0, &from_image("debian")).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::NotFound, "{refused:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_with_a_later_roost_still_takes_what_others_understand() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    with_memory(&world, &[256, 65536]);
    world.nodes[1].fake.state().speaks = Some(|facts| {
        facts["version"] = json!("9.0.0");
        facts["agents"] = json!({ "isolation": "stronger" });
        facts["storage"]["default"]["encrypted"] = json!(true);
        facts["cpu"] = json!({ "name": "One", "commonTypes": ["x86-64-v2", "x86-64-v5"] });
        let offers = facts["offers"].as_array_mut().unwrap();
        offers[0]["caps"]
            .as_array_mut()
            .unwrap()
            .push(json!("gpu.share"));
        offers[0]["queues"] = json!(8);
        offers.insert(
            0,
            json!({ "backend": "later", "arch": ["any"], "caps": "all" }),
        );
    });
    let created = world.create(0, &vm("web", 1024)).await.unwrap();
    assert_eq!(place_of(&created), world.nodes[1].id());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_nobody_understands_gets_no_vm_and_stays_in_the_fleet() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    with_memory(&world, &[256, 65536]);
    let far = &world.nodes[1];
    let fleet = &world.nodes[0].fleet.fleet;
    let heard = async || {
        let nodes = fleet.nodes(&World::alice(), false).await.unwrap();
        let far = nodes.into_iter().find(|node| node.status.id == far.id());
        far.unwrap().status
    };
    assert_eq!(
        world
            .create(0, &vm("one", 1024))
            .await
            .map(|vm| place_of(&vm))
            .unwrap(),
        far.id()
    );
    assert_eq!(heard().await.version, "test");
    far.fake.state().speaks = Some(|facts| {
        *facts = json!({ "version": "9.0.0", "free": "plenty" });
    });
    let refused = world.create(0, &vm("two", 1024)).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::NoCapacity);
    let why = "roost-2: runs roost 9.0.0, and this release of roost cannot read";
    assert!(refused.detail.contains(why), "{refused:?}");
    let heard = heard().await;
    assert!(heard.online, "{heard:?}");
    assert_eq!((heard.version.as_str(), heard.free.vcpus), ("9.0.0", 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_create_finds_the_vm_of_the_first() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    with_memory(&world, &[1024, 8192]);
    let create = vm("web", 1024);
    let first = world.create(0, &create).await.unwrap();
    let again = world.create(0, &create).await.unwrap();
    assert_eq!(first.vm.metadata.id, again.vm.metadata.id);
    // Another node has no record of the first request and finds the VM by asking.
    with_memory(&world, &[65536, 8192]);
    let elsewhere = world.create(1, &create).await.unwrap();
    assert_eq!(place_of(&elsewhere), place_of(&first));
    assert_eq!(holders(&world, create.id.unwrap()).len(), 1);

    let twice = vm("twice", 1024);
    let both = tokio::join!(world.create(0, &twice), world.create(0, &twice));
    assert_eq!(place_of(&both.0.unwrap()), place_of(&both.1.unwrap()));
    assert_eq!(holders(&world, twice.id.unwrap()).len(), 1);

    let mut other = vm("web", 1024);
    other.id = create.id;
    other.spec.cpu.vcpus = Some(4);
    let refused = world.create(1, &other).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::AlreadyExists, "{refused:?}");
}

/// The answer may have been lost, and then only the same request can say what became of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_create_finds_its_vm_also_if_a_limit_came_since() {
    let world = World::fleet(&["roost-1", "roost-2", "roost-3"]).await;
    with_memory(&world, &[256, 8192, 256]);
    let mut create = vm("web", 1024);
    let first = world.create(0, &create).await.unwrap();
    let limits = json!({ "limits": { "vm": { "memoryMib": 512 } } });
    let limits = PolicySpec::Settings(serde_json::from_value(limits).unwrap());
    let limits = PolicyObject::new(name("fleet"), Labels::default(), None, &limits).unwrap();
    let set = submit(&world.nodes[0], RosterOp::PutPolicy(Box::new(limits)));
    set.await.unwrap();
    world.agree().await;
    // The second node has the VM and did not get the first request, and the third one has neither.
    for at in 0..3 {
        assert_eq!(world.plan(at, &create).await.unwrap(), [1]);
        let again = world.create(at, &create).await.unwrap();
        assert_eq!(again.vm.metadata.id, first.vm.metadata.id);
    }

    create.id = vm("other", 1024).id;
    create.name = name("other");
    for refused in [
        world.plan(0, &create).await.map(drop),
        world.create(0, &create).await.map(drop),
    ] {
        let refused = refused.unwrap_err();
        assert_eq!(refused.code, ProblemCode::Unprocessable, "{refused:?}");
        assert_eq!(refused.fields[0].path, "memory.mib");
        assert_eq!(refused.hint, None);
    }

    let mut gone = vm("web", 1024);
    gone.id = Some(first.vm.metadata.id.parse().unwrap());
    world.nodes[1].fake.state().vms.clear();
    world.plan(0, &gone).await.unwrap();
    let refused = world.create(0, &gone).await.unwrap_err();
    assert!(refused.detail.contains("gone since"), "{refused:?}");

    world.nodes[1].power_off();
    let refused = world.create(0, &create).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Unprocessable, "{refused:?}");
    assert!(refused.hint.unwrap().contains("roost-2"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_create_goes_only_where_the_vm_is() {
    let world = World::fleet(&["roost-1", "roost-2", "roost-3"]).await;
    with_memory(&world, &[256, 2048, 256]);
    let create = vm("web", 1500);
    assert_eq!(world.plan(0, &create).await.unwrap(), [1]);
    let first = world.create_on(0, &create, &[1]).await.unwrap();
    assert_eq!(place_of(&first), world.nodes[1].id());

    // The node with the VM has no room for another one, and others have.
    with_memory(&world, &[65536, 1600, 65536]);
    assert_eq!(world.plan(2, &create).await.unwrap(), [1]);
    for at in 0..2 {
        assert_eq!(world.plan(at, &create).await.unwrap(), [1]);
        let again = world.create_on(at, &create, &[1]).await.unwrap();
        assert_eq!(place_of(&again), place_of(&first));
    }
    // The answer to an old plan, or a caller that made none.
    let elsewhere = world.create_on(2, &create, &[0, 2]).await.unwrap_err();
    assert_eq!(elsewhere.code, ProblemCode::AlreadyExists);
    let mut other = create.clone();
    other.spec.placement.require.not_on = [name("roost-2")].into();
    let refused = world.plan(0, &other).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::AlreadyExists);
    assert!(refused.detail.contains("roost-2"), "{refused:?}");
    assert_eq!(holders(&world, create.id.unwrap()), [place_of(&first)]);

    // Nobody can say whether the VM is there, also if this node has not reached that one for long:
    // the caller may have.
    world.nodes[1].power_off();
    for id in [
        create.id.unwrap(),
        VmId::new(world.clock.now().after(Millis(60_000)), [8; 10]),
    ] {
        let mut create = create.clone();
        create.id = Some(id);
        let unknown = world.plan(2, &create).await.unwrap_err();
        assert_eq!(unknown.code, ProblemCode::OutcomeUnknown);
        assert!(unknown.detail.contains("roost-2"), "{unknown:?}");
    }
    let mut new = vm("db", 1500);
    let id = new.id.take();
    let chosen = world.plan(2, &new).await.unwrap();
    assert!(!chosen.is_empty() && !chosen.contains(&1), "{chosen:?}");
    new.id = id;
    let created = world.create_on(2, &new, &chosen).await.unwrap();
    assert_ne!(place_of(&created), world.nodes[1].id());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_vm_does_not_come_back_with_a_repeated_create() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    with_memory(&world, &[256, 8192]);
    let create = vm("web", 1024);
    world.create(0, &create).await.unwrap();
    world.nodes[1].fake.state().vms.clear();
    let gone = world.create(0, &create).await.unwrap_err();
    assert_eq!(gone.code, ProblemCode::AlreadyExists);
    assert_eq!(holders(&world, create.id.unwrap()), []);

    // Whoever asked for it never heard that it was there.
    let create = vm("db", 1024);
    let node = &world.nodes[1];
    node.die_at("/v1/node/commit", Dies::After);
    let unknown = world.create(0, &create).await.unwrap_err();
    assert_eq!(unknown.code, ProblemCode::OutcomeUnknown);
    {
        let mut state = node.fake.state();
        let (vm, _) = state.vms.pop_first().unwrap();
        state.deleted.insert(vm);
    }
    node.power_on();
    let still_gone = async || {
        let gone = world.create(0, &create).await.unwrap_err();
        assert_eq!(gone.code, ProblemCode::AlreadyExists, "{gone:?}");
    };
    still_gone().await;
    world.clock.skip(Millis(5 * RESERVATION_TTL.0));
    still_gone().await;
    eventually("the sweep looks at the commit", async || {
        let store = &world.nodes[0].deps.store;
        let commits = store.read(|tx| tx.list::<CommitRecord>()).await.unwrap();
        (commits.iter()).all(|row| row.record.state == CommitState::Placed)
    })
    .await;
    still_gone().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_is_taken_on_all_nodes() {
    let world = World::fleet(&["roost-1", "roost-2", "roost-3"]).await;
    with_memory(&world, &[8192, 8192, 8192]);
    world.create_on(0, &vm("web", 1024), &[1]).await.unwrap();
    for (at, on) in [(0, 0), (1, 2), (2, 2)] {
        let second = world.create_on(at, &vm("web", 1024), &[on]).await;
        let second = second.unwrap_err();
        assert_eq!(second.code, ProblemCode::AlreadyExists);
        assert!(second.detail.contains("roost-2"), "{second:?}");
    }
    make_project(&world, "other").await;
    let mut elsewhere = vm("web", 1024);
    elsewhere.project = name("other");
    world.create_on(0, &elsewhere, &[2]).await.unwrap();

    // Otherwise one node that is away would stop everybody.
    world.nodes[1].power_off();
    world.create_on(0, &vm("web", 1024), &[2]).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_dies_after_it_reserved_is_replaced() {
    let world = World::fleet(&["roost-1", "roost-2", "roost-3"]).await;
    with_memory(&world, &[256, 1100, 65536]);
    world.nodes[2].die_at("/v1/node/reserve", Dies::After);
    let create = vm("web", 1024);
    let created = world.create(0, &create).await.unwrap();
    assert_eq!(place_of(&created), world.nodes[1].id());
    assert_eq!(world.nodes[2].fake.state().held.len(), 1);
    assert_eq!(holders(&world, create.id.unwrap()).len(), 1);
}

/// Whoever was killed says goodbye to nobody, so its old connections look alive.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_comes_back_is_asked_again_what_it_did_not_hear() {
    let world = World::fleet(&["roost-1", "roost-2", "roost-3"]).await;
    with_memory(&world, &[256, 1100, 65536]);
    let killed = &world.nodes[2];
    let comes_back = async || {
        sleep(Duration::from_millis(200)).await;
        killed.comes_back();
    };
    let create = vm("web", 1024);
    *killed.silent_at.lock().unwrap() = Some("/v1/node/locate");
    let (chosen, ()) = tokio::join!(world.plan(0, &create), comes_back());
    assert_eq!(chosen.unwrap(), [2, 1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_whose_clock_is_ahead_is_waited_for_after_its_start() {
    let mut world = World::fleet(&["roost-1", "roost-2"]).await;
    with_memory(&world, &[256, 65536]);
    let ahead = SystemClock::default().now().after(Millis(1_000));
    *world.nodes[1].started.lock().unwrap() = ahead;
    let created = world.create(0, &vm("web", 1024)).await.unwrap();
    assert_eq!(place_of(&created), world.nodes[1].id());

    // Nobody but the caller could sign this again.
    let create = vm("db", 1024);
    let nodes = vec![world.nodes[1].id()];
    let (body, evidence) = world.evidence(0, &create, nodes, None);
    sleep(Duration::from_millis(5)).await;
    world.restart(1).await.unwrap();
    with_memory(&world, &[256, 65536]);
    let refused = world.place(0, &create, body, evidence, None).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::NoCapacity);
    let quotes = world.nodes[1]
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|proof| {
            let proof = proof.peek_unverified().unwrap();
            proof.path_and_query == "/v1/node/quote"
        })
        .count();
    assert_eq!(quotes, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_commit_never_makes_two_vms() {
    let world = World::fleet(&["roost-1", "roost-2", "roost-3"]).await;
    with_memory(&world, &[256, 1100, 65536]);
    for (called, dies) in [("before", Dies::Before), ("after", Dies::After)] {
        world.nodes[2].die_at("/v1/node/commit", dies);
        let create = vm(called, 1024);
        let id = create.id.unwrap();
        let unknown = world.create(0, &create).await.unwrap_err();
        assert_eq!(unknown.code, ProblemCode::OutcomeUnknown);
        assert!(unknown.hint.unwrap().ends_with("the same node, roost-1"));
        // The node is still away, and nobody else may be asked instead.
        let unknown = world.create(0, &create).await.unwrap_err();
        assert_eq!(unknown.code, ProblemCode::OutcomeUnknown);
        world.nodes[2].power_on();
        if dies == Dies::Before {
            let unknown = world.create(0, &create).await.unwrap_err();
            assert_eq!(unknown.code, ProblemCode::OutcomeUnknown);
            // The commit may still be on its way, whatever the node says.
            let held = std::mem::take(&mut world.nodes[2].fake.state().held);
            let unknown = world.create(0, &create).await.unwrap_err();
            assert_eq!(unknown.code, ProblemCode::OutcomeUnknown);
            world.nodes[2].fake.state().held = held;
            // As long as the node holds the capacity, it may still be busy with the commit.
            world.clock.skip(Millis(5 * RESERVATION_TTL.0));
            let unknown = world.create(0, &create).await.unwrap_err();
            assert_eq!(unknown.code, ProblemCode::OutcomeUnknown);
            world.nodes[2].fake.state().held.clear();
        }
        let created = world.create(0, &create).await.unwrap();
        assert_eq!(created.vm.metadata.id, id.to_string());
        assert_eq!(holders(&world, id), [place_of(&created)]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_dies_of_a_commit_and_comes_back_leaves_no_riddle() {
    let world = World::fleet(&["roost-1", "roost-2", "roost-3"]).await;
    with_memory(&world, &[256, 1100, 65536]);
    let dying = &world.nodes[2];
    for (called, dies, on) in [("before", Dies::Before, 1), ("after", Dies::After, 2)] {
        dying.die_at("/v1/node/commit", dies);
        let comes_back = async {
            eventually("the node dies", async || dying.is_off()).await;
            // It was only in memory.
            dying.fake.state().held.clear();
            sleep(Duration::from_millis(500)).await;
            dying.power_on();
        };
        let create = vm(called, 1024);
        let (created, ()) = tokio::join!(world.create(0, &create), comes_back);
        let on = world.nodes[on].id();
        assert_eq!(place_of(&created.unwrap()), on);
        assert_eq!(holders(&world, create.id.unwrap()), [on]);
    }

    dying.die_at("/v1/node/commit", Dies::After);
    let create = vm("gone", 1024);
    let id = create.id.unwrap();
    let comes_back = async {
        eventually("the node dies", async || dying.is_off()).await;
        {
            let mut state = dying.fake.state();
            state.vms.remove(&id).unwrap();
            state.deleted.insert(id);
        }
        dying.power_on();
    };
    let (gone, ()) = tokio::join!(world.create(0, &create), comes_back);
    assert_eq!(gone.unwrap_err().code, ProblemCode::AlreadyExists);
    let gone = world.create(0, &create).await.unwrap_err();
    assert_eq!(gone.code, ProblemCode::AlreadyExists);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_create_that_failed_says_why_although_its_vm_is_gone() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    with_memory(&world, &[256, 8192]);
    let node = &world.nodes[1];
    // With the last two, a node also refuses to talk of a VM at all.
    for (called, code) in [
        ("web", ProblemCode::Conflict),
        ("ftp", ProblemCode::NotFound),
        ("irc", ProblemCode::Forbidden),
    ] {
        node.die_at("/v1/node/commit", Dies::After);
        let mut create = vm(called, 1024);
        let comes_back = async {
            eventually("the node dies", async || node.is_off()).await;
            let why = Problem::new(code, "the image does not fit").with_hint("take a small one");
            node.fake.fail_create(create.id.unwrap(), why);
            node.power_on();
        };
        let (told, ()) = tokio::join!(world.create(0, &create), comes_back);
        let again = world.create(0, &create).await;
        for told in [told, again] {
            let told = told.unwrap_err();
            assert_eq!(
                (told.code, told.detail.as_str()),
                (code, "the image does not fit")
            );
            let hint = told.hint.unwrap();
            assert!(hint.starts_with("take a small one; "), "{hint}");
            assert!(hint.contains("used up"), "{hint}");
        }

        // Another request with the same id has not failed, and learns nothing of that.
        create.name = "db".parse().unwrap();
        let gone = world.create(0, &create).await.unwrap_err();
        assert_eq!(gone.code, ProblemCode::AlreadyExists, "{gone:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_is_not_told_why_a_create_failed_hears_how_to_find_out() {
    let mut world = World::fleet(&["roost-1", "roost-2"]).await;
    with_memory(&world, &[256, 8192]);
    let create = vm("web", 1024);
    world.create(0, &create).await.unwrap();
    let nodes = world.nodes.iter().map(|node| node.id()).collect();
    let (body, evidence) = world.evidence(0, &create, nodes, None);
    let why = Problem::new(ProblemCode::Conflict, "the image does not fit");
    (world.nodes[1].fake).fail_create(create.id.unwrap(), why);
    // From then on the node takes no signature that is older, and they have the time in milliseconds.
    sleep(Duration::from_millis(10)).await;
    world.restart(1).await.unwrap();
    sleep(Duration::from_millis(10)).await;

    let gone = world.place(0, &create, body, evidence, None).await;
    let gone = gone.unwrap_err();
    assert_eq!(gone.code, ProblemCode::AlreadyExists, "{gone:?}");
    let hint = gone.hint.unwrap();
    assert!(hint.contains("sent again says why"), "{hint}");
    let told = world.create(0, &create).await.unwrap_err();
    assert_eq!(told.detail, "the image does not fit");
}

/// The node that gets the VM sees what the caller signed and not the permit, so nobody after this one
/// would notice.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_permit_to_create_a_vm_places_one() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    let (home, other) = (&world.nodes[0], &world.nodes[1]);
    let create = vm("web", 1024);
    let (body, evidence) = world.evidence(0, &create, vec![other.id()], None);
    let target = Target::new_vm(create.project.clone(), home.id());
    let permit = home.permit("placement.plan", &World::alice(), &target);
    let placed = (home.fleet.placement)
        .create(&permit.unwrap(), create, body, evidence, None)
        .await;
    let refused = placed.unwrap_err();
    let why = "the permit is for placement.plan and not for vm.create";
    assert_eq!(refused.detail, why);
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_may_only_create_hears_why_that_failed() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    let bob = maker(&world).await;
    let (home, other) = (&world.nodes[0], &world.nodes[1]);
    let why = || Problem::new(ProblemCode::Conflict, "the image does not fit");

    with_memory(&world, &[8192, 256]);
    let create = vm("web", 1024);
    let by_bob = async |create: &CreateVm| {
        let nodes = vec![home.id()];
        let (body, evidence) = world.evidence(0, create, nodes, None);
        let target = Target::new_vm(create.project.clone(), home.id());
        let permit = home.permit("vm.create", &bob, &target).unwrap();
        let create = create.clone();
        (home.fleet.placement)
            .create(&permit, create, body, evidence, None)
            .await
    };
    by_bob(&create).await.unwrap();
    home.fake.fail_create(create.id.unwrap(), why());
    let told = by_bob(&create).await.unwrap_err();
    assert_eq!(told.detail, "the image does not fit");

    // Nor does anybody else hear more than that the id was used.
    let create = vm("ftp", 1024);
    world.create(1, &create).await.unwrap();
    home.fake.fail_create(create.id.unwrap(), why());
    let gone = by_bob(&create).await.unwrap_err();
    assert_eq!(gone.code, ProblemCode::AlreadyExists, "{gone:?}");
    let told = world.create(1, &create).await.unwrap_err();
    assert_eq!(told.detail, "the image does not fit");

    // A guest chose neither the id nor the node, so there is nothing for it to do about them.
    with_memory(&world, &[256, 65536]);
    let guest = parent(&world).await;
    let create = vm("child", 1024);
    create_by(&world, &guest, &create).await.unwrap();
    other.fake.fail_create(create.id.unwrap(), why());
    let told = create_by(&world, &guest, &create).await.unwrap_err();
    assert_eq!(
        (told.detail.as_str(), told.hint),
        ("the image does not fit", None)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_look_at_an_old_commit_does_not_undo_a_new_one() {
    let world = World::fleet(&["roost-1", "roost-2", "roost-3"]).await;
    with_memory(&world, &[256, 1100, 65536]);
    world.nodes[2].die_at("/v1/node/commit", Dies::Before);
    let create = vm("web", 1024);
    let unknown = world.create(0, &create).await.unwrap_err();
    assert_eq!(unknown.code, ProblemCode::OutcomeUnknown);
    let slow = &world.nodes[2];
    slow.power_on();
    slow.fake.state().held.clear();
    with_memory(&world, &[256, 65536, 1100]);
    (slow.fake.state().slow).insert("outcome", Duration::from_secs(4));
    world.clock.skip(Millis(5 * RESERVATION_TTL.0));
    eventually("somebody asks what became of the commit", async || {
        slow.fake.state().slow.is_empty()
    })
    .await;

    world.nodes[1].die_at("/v1/node/commit", Dies::After);
    for _ in 0..2 {
        let unknown = world.create(0, &create).await.unwrap_err();
        assert_eq!(unknown.code, ProblemCode::OutcomeUnknown);
        sleep(Duration::from_secs(2)).await;
    }
    assert_eq!(holders(&world, create.id.unwrap()), [world.nodes[1].id()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_silent_node_holds_up_a_create_only_until_the_deadline() {
    let mut world = World::fleet(&["roost-1", "roost-2"]).await;
    world.quote_deadline = QUOTE_DEADLINE;
    world.restart(0).await.unwrap();
    with_memory(&world, &[1100, 65536]);
    *world.nodes[1].silent_at.lock().unwrap() = Some("/v1/node/quote");
    let begin = Instant::now();
    let created = world.create(0, &vm("web", 1024)).await.unwrap();
    assert_eq!(place_of(&created), world.nodes[0].id());
    let took = begin.elapsed();
    assert!(took >= Duration::from_millis(QUOTE_DEADLINE.0), "{took:?}");
    assert!(
        took < Duration::from_millis(8 * QUOTE_DEADLINE.0),
        "{took:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_far_away_gets_the_vm_that_only_it_can_take() {
    let mut world = World::fleet(&["roost-1", "roost-2"]).await;
    world.quote_deadline = Millis(50);
    world.restart(0).await.unwrap();
    with_memory(&world, &[100, 65536]);
    let far = &world.nodes[1];
    let late = Duration::from_millis(500);
    far.fake.state().slow.insert("advert", late);
    let create = vm("web", 1024);
    let plan = world.explain(0, &create).await.unwrap();
    assert_eq!(plan.decision.chosen[0].node, far.id());
    far.fake.state().slow.insert("advert", late);
    let created = world.create(0, &create).await.unwrap();
    assert_eq!(place_of(&created), far.id());

    // Now both have room for it, and only that node has the image.
    with_memory(&world, &[65536, 65536]);
    has_image(far, "debian", b"trixie");
    far.fake.state().slow.insert("advert", late);
    let plan = world.explain(0, &from_image("debian")).await.unwrap();
    assert_eq!(plan.decision.chosen[0].node, far.id());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_slow_to_look_at_itself_still_hears_the_others() {
    let mut world = World::fleet(&["roost-1", "roost-2"]).await;
    world.quote_deadline = Millis(400);
    world.restart(0).await.unwrap();
    with_memory(&world, &[65536, 65536]);
    let late = Duration::from_millis(500);
    world.nodes[0].fake.state().slow.insert("advert", late);
    let plan = world.explain(0, &vm("web", 1024)).await.unwrap();
    assert_eq!(plan.decision.chosen.len(), 2, "{:?}", plan.decision);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reservation_that_cannot_go_back_ends_no_create() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    with_memory(&world, &[65536, 1100]);
    let [own, other] = [0, 1].map(|at| world.nodes[at].fake.clone());
    let late = Duration::from_millis(REPLY_DEADLINE.0 + 500);
    own.state().slow.insert("reserve", late);
    own.state().broken = Some(("release", ProblemCode::Internal));
    // Still busy when the late reservation arrives.
    (other.state().slow).insert("reserve", Duration::from_secs(3));
    let created = world.create(0, &vm("web", 1024)).await.unwrap();
    assert_eq!(place_of(&created), world.nodes[1].id());
    assert_eq!(own.state().held.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_with_the_wrong_backend_is_passed_over() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    with_memory(&world, &[65536, 1100]);
    world.nodes[0].fake.state().broken = Some(("reserve", ProblemCode::Unsupported));
    let created = world.create(1, &vm("web", 1024)).await.unwrap();
    assert_eq!(place_of(&created), world.nodes[1].id());
}

#[tokio::test(flavor = "multi_thread")]
async fn two_nodes_that_want_the_last_slot_do_not_both_get_it() {
    let world = World::fleet(&["roost-1", "roost-2", "roost-3"]).await;
    with_memory(&world, &[256, 256, 1024]);
    let (one, other) = (vm("one", 1024), vm("other", 1024));
    let both = tokio::join!(world.create(0, &one), world.create(1, &other));
    let results = [both.0, both.1];
    let refused: Vec<_> = results
        .iter()
        .filter_map(|done| done.as_ref().err())
        .collect();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0].code, ProblemCode::NoCapacity);
    assert_eq!(world.nodes[2].fake.state().vms.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_manager_gets_its_vm_again_and_nobody_elses() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    with_memory(&world, &[1024, 65536]);
    let first = world
        .create_managed(0, &vm("web", 1024), Some("tofu"))
        .await;
    let first = first.unwrap();
    assert_eq!(first.vm.metadata.managed_by, Some(name("tofu").into()));
    let again = world
        .create_managed(0, &vm("web", 1024), Some("tofu"))
        .await;
    assert_eq!(again.unwrap().vm.metadata.id, first.vm.metadata.id);
    let placement = &world.nodes[0].fleet.placement;
    let (project, web) = (name("default"), name("web"));
    let found = placement
        .managed(&name("tofu").into(), &project, &web)
        .await;
    assert_eq!(found, Ok(place_of(&first)));
    let other = placement
        .managed(&name("other").into(), &project, &web)
        .await;
    assert_eq!(other.unwrap_err().code, ProblemCode::ExistsUnmanaged);
    let none = placement
        .managed(&name("tofu").into(), &project, &name("db"))
        .await;
    assert_eq!(none.unwrap_err().code, ProblemCode::NotFound);
    let two = world
        .create_managed(0, &vm("web", 1024), Some("other"))
        .await;
    assert_eq!(two.unwrap_err().code, ProblemCode::AlreadyExists);
}

/// An older manager does not say that its VM stays. A node that keeps none would refuse it, so whoever
/// chooses the node has to know that the VM has a manager.
#[tokio::test(flavor = "multi_thread")]
async fn a_vm_with_a_manager_goes_where_one_may_stay() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    // So much more is free on the second one that a slow answer does not outweigh it.
    with_memory(&world, &[1200, 65536]);
    world.nodes[1].fake.state().speaks =
        Some(|facts| facts["limits"] = json!({ "vm": { "persistent": false } }));
    let goes = json!({ "defaults": { "persistent": false } });
    let goes = PolicySpec::Settings(serde_json::from_value(goes).unwrap());
    put(&world, "fleet", goes).await;
    let [first, second] = [0, 1].map(|at| world.nodes[at].id());
    for (called, manager, may_run_on) in [
        ("plain", None, &[second, first][..]),
        ("declared", Some("tofu"), &[first]),
    ] {
        let create = vm(called, 1024);
        let home = &world.nodes[0];
        let target = Target::new_vm(name("default"), home.id());
        let permit = home.permit("placement.plan", &World::alice(), &target);
        let permit = permit.unwrap();
        let request = PlanRequest {
            id: None,
            project: name("default"),
            spec: create.spec.clone(),
        };
        let by = manager.map(|manager| name(manager).into());
        let plan = home.fleet.placement.plan(&permit, request, by);
        let chosen = plan.await.unwrap().decision.chosen;
        let chosen: Vec<_> = chosen.iter().map(|scored| scored.node).collect();
        assert_eq!(chosen, may_run_on, "{called}");
        let created = world.create_managed(0, &create, manager).await.unwrap();
        assert_eq!(place_of(&created), may_run_on[0], "{called}");
    }
}

/// Both have a service that is called nix.
#[tokio::test(flavor = "multi_thread")]
async fn a_name_that_two_nodes_declare_belongs_to_the_first() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    let nix = |at: usize| Manager::on(name(CONVERGER), world.nodes[at].id());
    let create = async |by: &Manager| {
        let manager = by.to_string();
        (world.create_managed(0, &vm("web", 1024), Some(&manager))).await
    };
    let first = create(&nix(0)).await.unwrap();
    assert_eq!(first.vm.metadata.managed_by, Some(nix(0)));
    let second = create(&nix(1)).await.unwrap_err();
    assert_eq!(second.code, ProblemCode::AlreadyExists, "{second}");
    let again = create(&nix(0)).await.unwrap();
    assert_eq!(again.vm.metadata.id, first.vm.metadata.id);
}

/// A VM can outlive its project on a node that was removed for a while.
#[tokio::test(flavor = "multi_thread")]
async fn a_manager_gets_a_new_vm_in_the_next_project_of_that_name() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    let declared = || CreateVm {
        project: name("lab"),
        ..vm("web", 1024)
    };
    make_project(&world, "lab").await;
    with_memory(&world, &[256, 65536]);
    let left = world.create_managed(0, &declared(), Some("tofu")).await;
    let delete = RosterOp::DeletePolicy {
        kind: PolicyKind::Project,
        name: name("lab"),
    };
    submit(&world.nodes[0], delete).await.unwrap();
    make_project(&world, "lab").await;
    with_memory(&world, &[65536, 256]);
    let next = world.create_managed(0, &declared(), Some("tofu")).await;
    let (left, next) = (left.unwrap(), next.unwrap());
    assert_ne!(next.vm.metadata.id, left.vm.metadata.id);
    let again = world.create_managed(0, &declared(), Some("tofu")).await;
    assert_eq!(again.unwrap().vm.metadata.id, next.vm.metadata.id);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_managed_vm_is_not_made_twice_when_its_node_is_away() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    with_memory(&world, &[1100, 65536]);
    let first = world
        .create_managed(0, &vm("web", 1024), Some("tofu"))
        .await;
    assert_eq!(place_of(&first.unwrap()), world.nodes[1].id());
    world.nodes[1].power_off();
    let away = world
        .create_managed(0, &vm("web", 1024), Some("tofu"))
        .await;
    let code = away.unwrap_err().code;
    assert!(
        matches!(code, ProblemCode::OutcomeUnknown | ProblemCode::Unreachable),
        "{code:?}"
    );
    assert!(world.nodes[0].fake.state().vms.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reservation_goes_back_after_a_restart() {
    let mut world = World::fleet(&["roost-1", "roost-2"]).await;
    let reservation = ReservationId::new(UnixMillis(5), [5; 10]);
    let abort = AbortRecord {
        reservation,
        vm: VmId::new(UnixMillis(5), [5; 10]),
        node: world.nodes[1].id(),
        lapses_at: roost_service::Clock::now(&*world.clock).after(RESERVATION_TTL),
    };
    let store = world.nodes[0].deps.store.clone();
    store
        .write(move |tx| tx.put(&abort, roost_store::Expect::Any))
        .await
        .unwrap();
    world.restart(0).await.unwrap();
    eventually("the other node has it back", async || {
        world.nodes[1].fake.state().released == [reservation]
    })
    .await;
    eventually("nothing is left to do", async || {
        let left = store.read(|tx| tx.list::<AbortRecord>()).await.unwrap();
        left.is_empty()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_says_why_a_node_was_not_chosen() {
    let world = World::fleet(&["roost-1", "roost-2", "roost-3"]).await;
    with_memory(&world, &[256, 8192, 8192]);
    world.nodes[2].power_off();
    let node = &world.nodes[0];
    let target = Target::new_vm(name("default"), node.id());
    let permit = node
        .permit("placement.plan", &World::alice(), &target)
        .unwrap();
    let request = PlanRequest {
        id: None,
        project: name("default"),
        spec: vm("web", 1024).spec,
    };
    let plan = node.fleet.placement.plan(&permit, request, None);
    let plan = plan.await.unwrap();
    let decision = plan.decision;
    assert_eq!(decision.chosen[0].node, world.nodes[1].id());
    let rejected: BTreeSet<_> = decision
        .rejected
        .iter()
        .map(|RejectedNode { name, .. }| name.as_str())
        .collect();
    assert_eq!(rejected, ["roost-1", "roost-3"].into());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_says_how_long_the_vm_would_live() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    // So much more is free on the second one that a slow answer does not outweigh it.
    with_memory(&world, &[1200, 65536]);
    world.nodes[1].fake.state().speaks = Some(|facts| {
        facts["limits"] =
            json!({ "vm": { "idleTimeoutSeconds": 3_600, "deleteAfterSeconds": 86_400 } });
    });
    let idle = json!({ "defaults": { "idleTimeoutSeconds": 7_200 } });
    let idle = PolicySpec::Settings(serde_json::from_value(idle).unwrap());
    put(&world, "fleet", idle).await;
    let (alice, bob) = (World::alice(), maker(&world).await);
    let home = &world.nodes[0];
    let target = Target::new_vm(name("default"), home.id());
    let plan = async |by: &Principal, manager: Option<&str>, create: &CreateVm| {
        let permit = home.permit("placement.plan", by, &target).unwrap();
        let request = PlanRequest {
            id: create.id,
            project: name("default"),
            spec: create.spec.clone(),
        };
        let manager = manager.map(|manager| name(manager).into());
        let plan = (home.fleet.placement).plan(&permit, request, manager);
        serde_json::to_value(plan.await.unwrap()).unwrap()
    };

    let asked = |more: serde_json::Value| {
        let mut spec = json!({ "memory": { "mib": 1024 } });
        let more = more.as_object().unwrap().clone();
        spec.as_object_mut().unwrap().extend(more);
        CreateVm {
            spec: serde_json::from_value(spec).unwrap(),
            ..vm("web", 1024)
        }
    };
    let week = 604_800;
    let stays = json!({ "persistent": {} });
    for (more, manager, lifetime) in [
        // The node that comes first cuts the default of the fleet, and gives the VM a hard end.
        (
            json!({}),
            None,
            json!({ "ephemeral": {
                "idleTimeoutSeconds": 3_600, "keepStoppedSeconds": week,
                "deleteAfterSeconds": 86_400,
            } }),
        ),
        (
            json!({ "placement": { "target": { "node": "roost-1" } } }),
            None,
            json!({ "ephemeral": { "idleTimeoutSeconds": 7_200, "keepStoppedSeconds": week } }),
        ),
        (
            json!({ "deleteAfterSeconds": 60 }),
            None,
            json!({ "ephemeral": { "idleTimeoutSeconds": 3_600, "deleteAfterSeconds": 60 } }),
        ),
        (
            json!({ "ttlSeconds": 60 }),
            None,
            json!({ "persistent": { "ttlSeconds": 60 } }),
        ),
        (json!({ "persistent": true }), None, stays.clone()),
        (json!({}), Some("tofu"), stays),
        (json!({ "memory": { "mib": 1 << 20 } }), None, json!(null)),
    ] {
        let create = asked(more);
        let planned = plan(&alice, manager, &create).await;
        assert_eq!(planned["lifetime"], lifetime, "{:?}", create.spec);
    }

    // Whoever may not read it from the new VM does not learn here what the settings say.
    let create = asked(json!({}));
    let planned = plan(&bob, None, &create).await;
    assert_eq!(planned["decision"]["chosen"][0]["name"], "roost-2");
    assert_eq!(planned.get("lifetime"), None);
    let who = parent(&world).await;
    let nodes = world.nodes.iter().map(|node| node.id()).collect();
    let on = RequestTarget::Place {
        via: home.id(),
        nodes,
    };
    let (needs, _) = asked_by(&world, &who, &create, on).unwrap();
    let permit = permit_of(&world, "placement.plan", &who, &create, &needs).unwrap();
    let request = PlanRequest {
        id: None,
        project: name("default"),
        spec: create.spec.clone(),
    };
    let planned = home.fleet.placement.plan(&permit, request, None).await;
    assert_eq!(planned.unwrap().lifetime, None);

    // What an earlier request has made need not be what the same request would make now.
    world.create(0, &create).await.unwrap();
    let planned = plan(&alice, None, &create).await;
    assert_eq!(planned["decision"]["chosen"][0]["name"], "roost-2");
    assert_eq!(planned.get("lifetime"), None);
}

async fn put(world: &World, called: &str, spec: PolicySpec) {
    let object = PolicyObject::new(name(called), Labels::default(), None, &spec).unwrap();
    let put = RosterOp::PutPolicy(Box::new(object));
    submit(&world.nodes[0], put).await.unwrap();
    world.agree().await;
}

/// Gives bob a role with this privilege.
async fn give_bob(world: &World, called: &str, privilege: Privilege, path: ScopePath) {
    let role = RoleSpec {
        description: String::new(),
        privileges: [privilege].into(),
    };
    put(world, called, PolicySpec::Role(role)).await;
    let acl = AclSpec {
        path,
        subject: Subject::User(name("bob")),
        role: name(called),
        propagate: true,
    };
    let entry = format!("bob-{called}");
    put(world, &entry, PolicySpec::Acl(acl)).await;
}

/// Bob, who may create VMs and look at none, at the first node.
async fn maker(world: &World) -> Principal {
    let bob = UserSpec {
        local_uids: [(name("roost-1"), 1000)].into(),
        ..UserSpec::default()
    };
    put(world, "bob", PolicySpec::User(bob)).await;
    for (called, right) in [
        ("maker", Privilege::VmCreate),
        ("keeper", Privilege::VmPersist),
    ] {
        give_bob(world, called, right, ScopePath::Root).await;
    }
    Principal::User {
        user: name("bob"),
        via: UserVia::LocalSocket {
            node: world.nodes[0].id(),
            uid: 1000,
        },
    }
}

/// What the first node, which bob has asked for the VM, asks the others.
fn for_bob(world: &World, create: &CreateVm) -> ReserveRequest {
    for_bob_as(world, create, None)
}

/// Bob says that `manager` will look after the VM.
fn for_bob_as(world: &World, create: &CreateVm, manager: Option<Manager>) -> ReserveRequest {
    let home = &world.nodes[0];
    let body = serde_json::to_vec(create).unwrap();
    let mut request = request(Method::Post, "/v1/vms", body.clone().into()).unwrap();
    let mut headers = vec![("content-type".into(), "application/json".into())];
    if let Some(manager) = &manager {
        let value = HeaderValue::from_str(manager.name.as_str()).unwrap();
        request.headers_mut().insert(MANAGER_HEADER, value);
        headers.push((MANAGER_HEADER.into(), manager.name.to_string()));
    }
    let target = RequestTarget::Place {
        via: home.id(),
        nodes: world.nodes.iter().map(|node| node.id()).collect(),
    };
    let on_behalf = Some(ChannelPrincipal::LocalUser {
        uid: 1000,
        user: name("bob"),
    });
    let evidence = CallerEvidence {
        proof: world.sign(&home.signer(), &mut request, target, &body, on_behalf),
        headers,
        lease: None,
    };
    ReserveRequest {
        vm: create.id.unwrap(),
        create: Bytes64(body),
        evidence,
        manager,
    }
}

/// What the second node says to such a request, and writes down.
async fn answer(world: &World, request: ReserveRequest) -> (ReserveReply, Verdict) {
    let node = &world.nodes[1];
    let permit = asked_by_home(world, 1, "noderpc.reserve");
    let reply = node.fleet.fleet.answer_reserve(&permit, request).await;
    let verdict = node.fake.state().audit.last().unwrap().verdict.clone();
    (reply.unwrap(), verdict)
}

fn asked_by_home(world: &World, at: usize, op: &'static str) -> Permit {
    let (home, node) = (&world.nodes[0], &world.nodes[at]);
    let home = Principal::Node { node: home.id() };
    let target = node.node_target(node.id());
    node.permit(op, &home, &target).unwrap()
}

/// They get the same request, and each has its own volumes and its own idea of what bob may use.
#[tokio::test(flavor = "multi_thread")]
async fn each_node_decides_by_itself_who_may_create_a_vm() {
    let world = World::fleet(&["roost-1", "roost-2", "roost-3", "roost-4"]).await;
    let bob = maker(&world).await;
    give_bob(&world, "network", Privilege::NetworkUse, ScopePath::Root).await;
    give_bob(&world, "volume", Privilege::VolumeUse, ScopePath::Root).await;
    for (called, node) in [("two", "roost-2"), ("four", "roost-4")] {
        let node = ScopePath::Node(NodeRef::Name(name(node)));
        give_bob(&world, called, Privilege::StorageUse, node).await;
    }
    for at in [1, 2] {
        let node = &world.nodes[at];
        let volume = (name("data"), node.project("default"));
        node.fake.state().volumes.push(volume);
    }
    let mut create = vm("web", 1024);
    create.spec.disks = serde_json::from_value(json!({
        "root": { "source": { "volume": "data" } },
        "swap": { "source": "blank", "size": 1 },
    }))
    .unwrap();
    let request = for_bob(&world, &create);
    let ask = async |at: usize| {
        let node = &world.nodes[at];
        let permit = asked_by_home(&world, at, "noderpc.reserve");
        let reply = node.fleet.fleet.answer_reserve(&permit, request.clone());
        let reply = reply.await.unwrap();
        let state = node.fake.state();
        let [record] = &state.audit[..] else {
            panic!("{:?}", state.audit);
        };
        assert_eq!(record.op, "vm.create");
        assert_eq!(record.principal.as_ref(), Some(&bob));
        let is_held = state.held.contains_key(&create.id.unwrap());
        assert_eq!(is_held, matches!(reply, ReserveReply::Reserved(_)));
        (reply, record.verdict.clone())
    };
    let refused = |reply: ReserveReply| match reply {
        ReserveReply::Refuse(refusal) => (refusal.class, refusal.reason),
        reply => panic!("{reply:?}"),
    };

    let (reply, verdict) = ask(1).await;
    assert!(matches!(reply, ReserveReply::Reserved(_)), "{reply:?}");
    assert!(matches!(verdict, Verdict::Allow { .. }), "{verdict:?}");

    let (reply, verdict) = ask(2).await;
    let reason = "storage.use on /storage/default is not allowed".to_owned();
    assert_eq!(refused(reply), (RefusalClass::Policy, reason));
    // After the right to use the volume.
    let code = DenyCode::UseDenied { index: 1 };
    assert_eq!(verdict, Verdict::Deny { code });

    // Bob does not hear that it is the volume that is not there.
    let (reply, verdict) = ask(3).await;
    let reason = "it does not know everything that the VM needs".to_owned();
    assert_eq!(refused(reply), (RefusalClass::Policy, reason));
    assert!(matches!(verdict, Verdict::Refused { .. }), "{verdict:?}");
}

/// The home node asks for bob, and what a service declares is changed as root of its node wrote it.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_gives_nobody_a_vm_in_the_name_of_a_service() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    maker(&world).await;
    give_bob(&world, "network", Privilege::NetworkUse, ScopePath::Root).await;
    let service = Manager::on(name(CONVERGER), world.nodes[0].id());
    let managed = for_bob_as(&world, &vm("declared", 1024), Some(service));
    let (reply, verdict) = answer(&world, managed).await;
    assert!(matches!(reply, ReserveReply::Refuse(_)), "{reply:?}");
    let code = DenyCode::NoRole;
    assert_eq!(verdict, Verdict::Deny { code });
    // Everybody else is only a tag.
    let managed = for_bob_as(&world, &vm("tagged", 1024), Some(name("tofu").into()));
    let (reply, verdict) = answer(&world, managed).await;
    assert!(matches!(reply, ReserveReply::Reserved(_)), "{reply:?}");
    assert!(matches!(verdict, Verdict::Allow { .. }), "{verdict:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_that_is_there_is_shown_only_to_whoever_may_read_it() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    maker(&world).await;
    let create = vm("web", 1024);
    let other = &world.nodes[1];
    other.fake.run(&create, &World::alice());
    let request = for_bob(&world, &create);
    let ask = || {
        let permit = asked_by_home(&world, 1, "noderpc.created");
        let request = request.clone();
        async move { other.fleet.fleet.answer_created(&permit, request).await }
    };
    let refused = ask().await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Forbidden, "{refused:?}");
    assert_eq!(refused.detail, "no role gives vm.read here");

    let id = create.id.unwrap();
    give_bob(&world, "reader", Privilege::VmRead, ScopePath::Vm(id)).await;
    let shown = ask().await.unwrap();
    assert_eq!(shown.vm.metadata.id, id.to_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_is_near_another_only_for_whoever_may_see_that() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    with_memory(&world, &[8192, 8192]);
    let home = &world.nodes[0];
    world.nodes[1].fake.run(&vm("db", 1), &World::alice());
    let bob = maker(&world).await;

    let near = async |who: &Principal, other: &str| {
        let target = Target::new_vm(name("default"), home.id());
        let permit = home.permit("placement.plan", who, &target).unwrap();
        let mut spec = vm("web", 1024).spec;
        spec.placement.prefer.near = Some(name(other));
        let project = name("default");
        let plan = (home.fleet.placement).plan(
            &permit,
            PlanRequest {
                id: None,
                project,
                spec,
            },
            None,
        );
        let chosen = plan.await.unwrap().decision.chosen;
        chosen
            .iter()
            .find(|scored| scored.node == home.id())
            .unwrap()
            .near
    };
    let alice = World::alice();
    let nobody = near(&alice, "nobody").await;
    assert_eq!(near(&alice, "db").await, 0, "the other node is near");
    assert_eq!(near(&bob, "db").await, nobody);

    let mut create = vm("web", 1024);
    create.spec.placement.prefer.near = Some(name("db"));
    let created = world.create(0, &create).await.unwrap();
    assert_eq!(place_of(&created), world.nodes[1].id());
    world.nodes[1].power_off();
    assert_eq!(near(&alice, "db").await, nobody);
    let mut create = vm("api", 1024);
    create.spec.placement.prefer.near = Some(name("db"));
    let created = world.create(0, &create).await.unwrap();
    assert_eq!(place_of(&created), home.id());
}

/// A guest of the first node that may create VMs anywhere.
async fn parent(world: &World) -> WorkloadId {
    let (vm, node) = (VmId::new(UnixMillis(7), [7; 10]), world.nodes[0].id());
    let who = WorkloadId {
        vm,
        node,
        incarnation: Incarnation::new(UnixMillis(8), [8; 10]),
        project: world.nodes[0].project("default"),
        chain: OwnerChain::new(world.nodes[0].creator("alice"), vm, node),
    };
    grant_to(world, "ci", roomy(), &who).await;
    who
}

fn roomy() -> Ceilings {
    Ceilings {
        max_vms: 10,
        total_vcpus: 64,
        total_memory: MiB(65536),
        total_disk: GiB(100),
        vm_vcpus: 4,
        vm_memory: MiB(4096),
        vm_disk: GiB(10),
        persistent: true,
        networks: ["user".parse().unwrap()].into(),
        nodes: NodeCeiling::Any,
        max_depth: 1,
        ..Ceilings::default_deny()
    }
}

async fn grant_to(world: &World, called: &str, ceilings: Ceilings, who: &WorkloadId) {
    let spec = GrantSpec {
        project: name("default"),
        bind: [VmRef::Id(who.vm)].into(),
        privileges: [Privilege::VmCreate].into(),
        ceilings,
        expires_at: None,
    };
    let resolved = GrantResolved {
        creator: world.nodes[0].creator("alice"),
        bound: [(who.vm, who.node)].into(),
        images: BTreeMap::new(),
    };
    let spec = PolicySpec::Grant {
        spec: Box::new(spec),
        resolved,
    };
    put(world, called, spec).await;
}

/// The guest asks its own node, which has a lease of the home node for this VM.
async fn create_by(
    world: &World,
    who: &WorkloadId,
    create: &CreateVm,
) -> Result<VmCreated, Problem> {
    let nodes = world.nodes.iter().map(|node| node.id()).collect();
    let via = world.nodes[0].id();
    create_with(world, who, create, RequestTarget::Place { via, nodes }).await
}

/// What the VM needs, and what a node hears about the guest that wants it. The lease has room for all
/// of it.
fn asked_by(
    world: &World,
    who: &WorkloadId,
    create: &CreateVm,
    target: RequestTarget,
) -> Result<(Needs, CallerEvidence), Problem> {
    let node = &world.nodes[0];
    let (me, roster, now) = (node.id(), node.roster(), world.clock.now());
    let nodes: Vec<_> = world.nodes.iter().map(|node| node.id()).collect();
    let guest = Principal::Workload(who.clone());
    let auth = roster.auth(me, now);
    let completed = settings::complete_for(&auth, &guest, None, &create.spec, &create.project)?;
    let needs = Needs::of(&Ask {
        create,
        spec: &completed.spec,
        me,
        nodes: &node.fleet.fleet.node_facts(),
        candidates: &nodes,
        image_sizes: &BTreeMap::new(),
        volumes: &BTreeMap::new(),
    })?;
    let grant = (roster.policy()).unique(PolicyKind::Grant, &name("ci"));
    let lease = Lease {
        fleet: roster.fleet_id(),
        id: LeaseId::new(now, rand::random()),
        grant: grant.unwrap(),
        child: create.id.unwrap(),
        chain: who.chain.clone(),
        project: node.project(create.project.as_str()),
        privileges: [Privilege::VmCreate].into(),
        demand: needs.demand.clone(),
        nodes,
        not_after: now.after(Millis(60_000)),
    };
    let body = serde_json::to_vec(create).unwrap();
    let mut request = request(Method::Post, "/v1/vms", body.clone().into()).unwrap();
    let on_behalf = Some(ChannelPrincipal::Workload(who.clone()));
    let evidence = CallerEvidence {
        proof: world.sign(&node.signer(), &mut request, target, &body, on_behalf),
        headers: vec![("content-type".into(), "application/json".into())],
        lease: Some(Signed::sign(&lease, &*node.deps.node.signer).unwrap()),
    };
    Ok((needs, evidence))
}

fn permit_of(
    world: &World,
    op: &'static str,
    who: &WorkloadId,
    create: &CreateVm,
    needs: &Needs,
) -> Result<Permit, Denied> {
    let node = &world.nodes[0];
    let (me, roster, now) = (node.id(), node.roster(), world.clock.now());
    let guest = Principal::Workload(who.clone());
    let uses: Vec<_> = (needs.uses.iter())
        .map(|(used, target)| Use {
            privilege: used.privilege(),
            target,
        })
        .collect();
    let access = AccessRequest {
        op,
        privilege: Privilege::VmCreate,
        guest: GuestExposure::Granted,
        principal: &guest,
        target: &Target::new_vm(create.project.clone(), me),
        uses: &uses,
        demand: Some(&needs.demand),
        grant: None,
        manager: None,
    };
    authorize(&roster.auth(me, now), &access)
}

async fn create_with(
    world: &World,
    who: &WorkloadId,
    create: &CreateVm,
    target: RequestTarget,
) -> Result<VmCreated, Problem> {
    let (needs, evidence) = asked_by(world, who, create, target)?;
    let body = serde_json::to_vec(create).unwrap();
    let permit = permit_of(world, "vm.create", who, create, &needs)?;
    let placement = &world.nodes[0].fleet.placement;
    placement
        .create(&permit, create.clone(), body, evidence, None)
        .await
}

/// What the first node, which runs the guest, asks the others.
fn for_guest(world: &World, who: &WorkloadId, create: &CreateVm) -> ReserveRequest {
    let nodes = world.nodes.iter().map(|node| node.id()).collect();
    let via = world.nodes[0].id();
    let target = RequestTarget::Place { via, nodes };
    let (_, evidence) = asked_by(world, who, create, target).unwrap();
    ReserveRequest {
        vm: create.id.unwrap(),
        create: Bytes64(serde_json::to_vec(create).unwrap()),
        evidence,
        manager: None,
    }
}

/// A guest cannot say which of them it uses, but its lease does.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_goes_by_the_grant_that_the_lease_of_a_guest_names() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    let who = parent(&world).await;
    let request = for_guest(&world, &who, &vm("child", 1024));
    let narrow = Ceilings {
        vm_memory: MiB(128),
        ..roomy()
    };
    grant_to(&world, "narrow", narrow, &who).await;
    let (reply, verdict) = answer(&world, request).await;
    assert!(matches!(reply, ReserveReply::Reserved(_)), "{reply:?}");
    assert!(matches!(verdict, Verdict::Allow { .. }), "{verdict:?}");
}

/// The home node counts what the lease says, so that is all that the guest may get for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_makes_no_vm_that_is_larger_than_its_lease() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    with_memory(&world, &[65536, 65536]);
    let who = parent(&world).await;
    let small = vm("child", 1024);
    let mut large = small.clone();
    large.spec.memory.mib = Some(MiB(2048));
    let mut request = for_guest(&world, &who, &large);
    request.evidence.lease = for_guest(&world, &who, &small).evidence.lease;
    let (reply, verdict) = answer(&world, request).await;
    assert!(matches!(reply, ReserveReply::Refuse(_)), "{reply:?}");
    let field = "memory".to_owned();
    let code = DenyCode::CeilingExceeded { field };
    assert_eq!(verdict, Verdict::Deny { code });
}

/// Bob may choose this node, and has no say about the others.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_asks_whether_it_may_be_chosen_and_not_the_others() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    maker(&world).await;
    give_bob(&world, "network", Privilege::NetworkUse, ScopePath::Root).await;
    let on_the_second = |called: &str| {
        let mut create = vm(called, 1024);
        create.spec.placement.target = PlacementTarget::Node(name("roost-2"));
        create
    };
    let refused = for_bob(&world, &on_the_second("web"));
    let (reply, verdict) = answer(&world, refused).await;
    assert!(matches!(reply, ReserveReply::Refuse(_)), "{reply:?}");
    let code = DenyCode::UseDenied { index: 1 };
    assert_eq!(verdict, Verdict::Deny { code });
    let node = ScopePath::Node(NodeRef::Name(name("roost-2")));
    give_bob(&world, "chooser", Privilege::NodeTarget, node).await;
    let allowed = for_bob(&world, &on_the_second("db"));
    let (reply, verdict) = answer(&world, allowed).await;
    assert!(matches!(reply, ReserveReply::Reserved(_)), "{reply:?}");
    assert!(matches!(verdict, Verdict::Allow { .. }), "{verdict:?}");
}

/// The node that took the request refuses these as well. A hostile one sends them on.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_takes_no_vm_that_is_more_than_its_caller_may_have() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    with_memory(&world, &[65536, 65536]);
    maker(&world).await;
    give_bob(&world, "network", Privilege::NetworkUse, ScopePath::Root).await;
    let who = parent(&world).await;
    let by_guest = |create: &CreateVm| for_guest(&world, &who, create);
    let mut passes_on = vm("passes-on", 1024);
    passes_on.spec.delegate = Some(DelegateSpec::default());
    let too_large = vm("too-large", 4097);
    let field = "vmMemory".to_owned();
    for (refused, code) in [
        (for_bob(&world, &passes_on), DenyCode::Escalation),
        (by_guest(&too_large), DenyCode::CeilingExceeded { field }),
    ] {
        let (reply, verdict) = answer(&world, refused).await;
        assert!(matches!(reply, ReserveReply::Refuse(_)), "{reply:?}");
        assert_eq!(verdict, Verdict::Deny { code });
    }
    for allowed in [
        for_bob(&world, &vm("of-bob", 4097)),
        by_guest(&vm("just-fits", 4096)),
    ] {
        let (reply, verdict) = answer(&world, allowed).await;
        assert!(matches!(reply, ReserveReply::Reserved(_)), "{reply:?}");
        assert!(matches!(verdict, Verdict::Allow { .. }), "{verdict:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_keeps_no_vm_for_somebody_who_may_only_have_ephemeral_ones() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    maker(&world).await;
    give_bob(&world, "network", Privilege::NetworkUse, ScopePath::Root).await;
    put(&world, "keeper", PolicySpec::Role(RoleSpec::default())).await;
    let mut web = vm("web", 1024);
    web.spec.persistent = Some(true);
    let mut stops = vm("stops", 1024);
    stops.spec.ttl_seconds = Some(3600);
    for persistent in [web, stops] {
        let (reply, verdict) = answer(&world, for_bob(&world, &persistent)).await;
        assert!(matches!(reply, ReserveReply::Refuse(_)), "{reply:?}");
        let code = DenyCode::UseDenied { index: 1 };
        assert_eq!(verdict, Verdict::Deny { code });
    }
    let mut job = vm("job", 1024);
    job.spec.delete_after_seconds = Some(3600);
    for ephemeral in [job, vm("plain", 1024)] {
        let (reply, _) = answer(&world, for_bob(&world, &ephemeral)).await;
        assert!(matches!(reply, ReserveReply::Reserved(_)), "{reply:?}");
    }
    // An older one does not say that the VM stays.
    let declared = for_bob_as(&world, &vm("declared", 1024), Some(name("tofu").into()));
    let (reply, verdict) = answer(&world, declared).await;
    assert!(matches!(reply, ReserveReply::Refuse(_)), "{reply:?}");
    let code = DenyCode::UseDenied { index: 1 };
    assert_eq!(verdict, Verdict::Deny { code });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_uses_up_its_lease_or_gives_it_back() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    with_memory(&world, &[256, 65536]);
    let who = parent(&world).await;
    let create = vm("child", 1024);
    let created = create_by(&world, &who, &create).await.unwrap();
    assert_eq!(place_of(&created), world.nodes[1].id());
    assert_eq!(world.nodes[0].fake.state().settled, [create.id.unwrap()]);

    with_memory(&world, &[256, 1100]);
    let create = vm("another", 1024);
    let refused = create_by(&world, &who, &create).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::NoCapacity, "{refused:?}");
    let fake = &world.nodes[0].fake;
    assert_eq!(fake.state().returned, [create.id.unwrap()]);

    // An error before any node is asked.
    let create = vm("third", 1024);
    let target = RequestTarget::Node(world.nodes[0].id());
    let failed = create_with(&world, &who, &create, target).await;
    assert_eq!(failed.unwrap_err().code, ProblemCode::Invalid);
    let state = fake.state();
    assert_eq!(state.returned[1..], [create.id.unwrap()]);
    assert_eq!(state.settled.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_home_node_hears_of_a_child_whose_answer_was_lost() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    with_memory(&world, &[256, 65536]);
    let who = parent(&world).await;
    let mut children = Vec::new();
    for called in ["one", "two"] {
        world.nodes[1].die_at("/v1/node/commit", Dies::After);
        let create = vm(called, 1024);
        let unknown = create_by(&world, &who, &create).await.unwrap_err();
        assert_eq!(unknown.code, ProblemCode::OutcomeUnknown);
        children.push(create.id.unwrap());
        world.nodes[1].power_on();
    }
    children.sort();
    // The one that cannot be reported does not hold up the other.
    let fake = &world.nodes[0].fake;
    fake.state().unsettled = Some(children[0]);
    world.clock.skip(Millis(2 * RESERVATION_TTL.0));
    eventually("the second child is known", async || {
        fake.state().settled == children[1..]
    })
    .await;
    fake.state().unsettled = None;
    eventually("both children are known", async || {
        fake.state().settled.len() == 2
    })
    .await;
    assert!(fake.state().returned.is_empty());
}
