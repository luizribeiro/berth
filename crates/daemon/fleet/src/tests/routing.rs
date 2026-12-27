//! Requests that another node answers, and what happens when it does not.

use std::collections::BTreeMap;

use roost_api::{
    AskProject, JoinFleet, Method, Problem, ProblemCode, ProjectContents, ProjectStep,
};
use roost_auth::{
    ChannelPrincipal, PolicyObject, PolicySpec, Principal, ProjectSpec, RequestTarget, Target,
};
use roost_fleet_core::{ImageFacts, Origin, RosterOp};
use roost_service::{FanoutCaller, ForwardReply, ForwardRequest};
use roost_types::{Arch, ImageFormat, Labels, Sha256, UnixMillis, VmId, VmRef};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

use super::world::{Dies, TestNode, World, name, vm};
use crate::records::FormerFleet;

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_is_found_from_every_node() {
    let world = World::fleet(&["roost-1", "roost-2", "roost-3"]).await;
    let create = vm("web", 1024);
    world.nodes[2].fake.run(&create, &World::alice());
    let project = name("default");
    let by_name = VmRef::Name(name("web"));
    for node in &world.nodes {
        let found = node.fleet.fleet.locate(&by_name, &project).await.unwrap();
        assert_eq!(found.peek_unverified().unwrap().node, world.nodes[2].id());
    }
    let fleet = &world.nodes[0].fleet.fleet;
    let missing = VmRef::Name(name("db"));
    let none = fleet.locate(&missing, &project).await.unwrap_err();
    assert_eq!(none.code, ProblemCode::NotFound);
    world.nodes[2].power_off();
    let away = fleet.locate(&by_name, &project).await.unwrap_err();
    assert_eq!(away.code, ProblemCode::Unreachable);
    assert!(away.detail.contains("roost-3"), "{away:?}");

    // Somebody restored a copy of the database on another node.
    world.nodes[2].power_on();
    world.nodes[1].fake.run(&create, &World::alice());
    let id = VmRef::Id(create.id.unwrap());
    let twice = fleet.locate(&id, &project).await.unwrap_err();
    assert_eq!(twice.code, ProblemCode::ClaimedTwice);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_that_two_nodes_have_says_nothing() {
    let world = World::fleet(&["roost-1", "roost-2", "roost-3"]).await;
    let (one, other) = (vm("web", 1024), vm("web", 1024));
    world.nodes[1].fake.run(&one, &World::alice());
    let project = name("default");
    let web = VmRef::Name(name("web"));
    let own = &world.nodes[1].fleet.fleet;
    let alice = World::alice();
    own.check_alone(&web, &project, &alice).await.unwrap();

    world.nodes[2].fake.run(&other, &alice);
    let twice = own.check_alone(&web, &project, &alice).await;
    let twice = twice.unwrap_err();
    assert_eq!(twice.code, ProblemCode::ClaimedTwice);
    let hint = twice.hint.unwrap();
    for id in [one.id, other.id] {
        assert!(hint.contains(&id.unwrap().to_string()), "{hint}");
    }
    let found = world.nodes[0].fleet.fleet.locate(&web, &project).await;
    assert_eq!(found.unwrap_err().code, ProblemCode::ClaimedTwice);
    // Whoever may not see the other one hears no more than that there is one.
    let Principal::User { via, .. } = alice.clone() else {
        unreachable!()
    };
    let nobody = Principal::User {
        user: name("nobody"),
        via,
    };
    let twice = own.check_alone(&web, &project, &nobody).await.unwrap_err();
    assert_eq!(twice.code, ProblemCode::ClaimedTwice);
    let said = format!("{twice:?}");
    assert!(said.contains(&one.id.unwrap().to_string()), "{said}");
    assert!(
        !said.contains(&other.id.unwrap().to_string()) && !said.contains("roost-3"),
        "{said}"
    );

    let free = async |called: &str, vm: VmId, caller| {
        let called = name(called);
        let free = own.check_free(&called, &project, vm, caller).await;
        free.map_err(|taken| (taken.code, taken.detail))
    };
    let (one, other) = (one.id.unwrap(), other.id.unwrap());
    let (code, said) = free("web", one, &alice).await.unwrap_err();
    assert_eq!(code, ProblemCode::AlreadyExists);
    assert!(said.contains(&other.to_string()), "{said}");
    let (code, said) = free("web", one, &nobody).await.unwrap_err();
    assert_eq!(code, ProblemCode::AlreadyExists);
    assert!(!said.contains(&other.to_string()), "{said}");
    free("shop", one, &alice).await.unwrap();

    // What one node has can still be used while another one is away.
    world.nodes[2].power_off();
    free("web", one, &alice).await.unwrap();
    own.check_alone(&web, &project, &alice).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn every_node_says_what_it_has_in_a_project() {
    let world = World::fleet(&["roost-1", "roost-2", "roost-3"]).await;
    for at in [0, 1, 2] {
        let create = vm(&format!("web-{at}"), 1024);
        world.nodes[at].fake.run(&create, &World::alice());
    }
    world.nodes[2].power_off();
    let ask = AskProject {
        project: world.nodes[0].project("default"),
        created_at: UnixMillis(1),
        asked_at: UnixMillis(2),
        step: ProjectStep::Look,
    };
    let fleet = &world.nodes[0].fleet.fleet;
    let replies = fleet.ask_project(ask).await.unwrap();
    let replies: BTreeMap<_, _> = (replies.into_iter())
        .map(|reply| (reply.name, reply.reply.map_err(|problem| problem.code)))
        .collect();
    let one = ProjectContents { vms: 1, volumes: 0 };
    let expected = [
        (name("roost-2"), Ok(one)),
        (name("roost-3"), Err(ProblemCode::Unreachable)),
    ];
    assert_eq!(replies, expected.into());
}

fn json(reply: ForwardReply) -> Value {
    match reply {
        ForwardReply::Response { body, status, .. } => {
            assert_eq!(status, 200);
            serde_json::from_slice(&body).unwrap()
        }
        ForwardReply::Upgraded(_) => panic!("nobody asked for a stream"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_goes_on_for_whoever_made_it() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    let request = ForwardRequest {
        node: world.nodes[1].id(),
        method: Method::Post,
        path_and_query: "/v1/vms/web/stop?project=default".into(),
        headers: vec![("content-type".into(), "application/json".into())],
        body: b"{}"[..].into(),
        on_behalf: ChannelPrincipal::LocalAdmin {
            uid: 0,
            manifest: None,
        },
    };
    let fleet = &world.nodes[0].fleet.fleet;
    let reply = json(fleet.forward(request.clone()).await.unwrap());
    assert_eq!(reply["node"], world.nodes[1].id().to_string());
    // Root of the first node, and not of the one that acts.
    let principal: Principal = serde_json::from_value(reply["principal"].clone()).unwrap();
    assert_eq!(principal, world.nodes[0].root());

    world.nodes[1].power_off();
    let failed = |reply: Result<ForwardReply, Problem>| reply.err().unwrap().code;
    let away = fleet.forward(request.clone()).await;
    assert_eq!(failed(away), ProblemCode::HostUnreachable);
    world.nodes[1].power_on();
    world.nodes[1].die_at("/v1/vms/web/stop", Dies::After);
    let lost = fleet.forward(request).await;
    assert_eq!(failed(lost), ProblemCode::OutcomeUnknown);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_goes_on_to_the_node_with_the_vm() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    let request = ForwardRequest {
        node: world.nodes[1].id(),
        method: Method::Get,
        path_and_query: "/v1/vms/web/console?project=default".into(),
        headers: vec![("upgrade".into(), "websocket".into())],
        body: Default::default(),
        on_behalf: ChannelPrincipal::LocalAdmin {
            uid: 0,
            manifest: None,
        },
    };
    let fleet = &world.nodes[0].fleet.fleet;
    let ForwardReply::Upgraded(stream) = fleet.forward(request.clone()).await.unwrap() else {
        panic!("the other node accepted the stream");
    };
    let mut stream = BufReader::new(stream);
    let mut hello = String::new();
    stream.read_line(&mut hello).await.unwrap();
    let principal: Principal = serde_json::from_str(&hello).unwrap();
    assert_eq!(principal, world.nodes[0].root());
    stream.write_all(b"login: ").await.unwrap();
    let mut heard = [0; 7];
    stream.read_exact(&mut heard).await.unwrap();
    assert_eq!(&heard, b"login: ");

    world.nodes[1].power_off();
    let away = fleet.forward(request).await.err().unwrap();
    assert_eq!(away.code, ProblemCode::HostUnreachable);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_list_names_the_node_that_is_away() {
    let world = World::fleet(&["roost-1", "roost-2", "roost-3"]).await;
    world.nodes[2].power_off();
    let entry = &world.nodes[0];
    let mut request = crate::peers::request(Method::Get, "/v1/vms", Default::default()).unwrap();
    let target = RequestTarget::Fanout { via: entry.id() };
    let proof = world.sign(&world.laptop(0), &mut request, target, b"", None);
    let own = Principal::LocalAdmin {
        node: entry.id(),
        uid: 1000,
        manifest: None,
    };
    for (caller, seen) in [
        (
            FanoutCaller::Proof {
                proof,
                headers: Vec::new(),
            },
            World::alice(),
        ),
        (
            FanoutCaller::Channel(ChannelPrincipal::LocalAdmin {
                uid: 1000,
                manifest: None,
            }),
            own,
        ),
    ] {
        let replies = entry.fleet.fleet.fanout("/v1/vms", caller).await.unwrap();
        let names: Vec<_> = replies.iter().map(|reply| reply.name.as_str()).collect();
        assert_eq!(names.len(), 2);
        for reply in replies {
            if reply.name == name("roost-3") {
                let problem = reply.reply.unwrap_err();
                assert_eq!(problem.code, ProblemCode::Unreachable);
                continue;
            }
            let answer = reply.reply.unwrap();
            let principal: Principal = serde_json::from_value(answer["principal"].clone()).unwrap();
            assert_eq!(principal, seen);
            // The other node must not ask everybody again.
            assert_eq!(answer["localOnly"], true);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_image_comes_from_another_node() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    let facts = ImageFacts {
        digest: Sha256::of(b"content"),
        format: ImageFormat::Raw,
        arch: Some(Arch::X86_64),
        size: 7,
        virtual_size: 1 << 30,
    };
    let known = (name("debian"), facts.clone());
    world.nodes[1].fake.state().images.push(known);
    let fleet = &world.nodes[0].fleet.fleet;
    let from = world.nodes[1].id();
    let open = |called: &'static str, digest| async move {
        fleet.open_image(from, &digest, Some(&name(called))).await
    };
    let mut content = open("debian", facts.digest).await.unwrap();
    assert_eq!(content.facts, facts);
    let mut bytes = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut content.bytes, &mut bytes)
        .await
        .unwrap();
    assert_eq!(bytes, b"content");
    let other_name = open("fedora", facts.digest).await;
    assert_eq!(other_name.err().unwrap().code, ProblemCode::NotFound);
    let unknown = open("debian", Sha256::of(b"other")).await;
    assert_eq!(unknown.err().unwrap().code, ProblemCode::NotFound);
}

/// Otherwise nobody of the project finds the VM any more, also not after somebody makes the project,
/// and a manifest makes it a second time.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_joins_only_a_fleet_that_has_the_projects_of_its_vms() {
    let world = World::new(&["roost-1", "roost-2"]).await;
    world.claim(0).await.unwrap();
    let (home, node) = (&world.nodes[0], &world.nodes[1]);
    let own = node.roster().fleet_id();
    let make_lab = async |node: &TestNode| {
        let lab = PolicySpec::Project(ProjectSpec::default());
        let lab = PolicyObject::new(name("lab"), Labels::default(), None, &lab).unwrap();
        let permit = node.as_root("project.put", &Target::project(name("lab")));
        let origin = Origin::local(node.id(), &node.root()).unwrap();
        let op = RosterOp::PutPolicy(Box::new(lab));
        let made = node.fleet.fleet.submit(&permit, op, origin).await;
        made.unwrap();
    };
    make_lab(node).await;
    let mut create = vm("web", 512);
    create.project = name("lab");
    node.fake.run(&create, &node.root());
    let before = node.project("lab");
    let (grant, token) = world.node_invite();
    world.announce(grant).await.unwrap();
    for _ in 0..2 {
        let refused = world.join_with(1, &token).await.unwrap_err();
        assert_eq!(refused.code, ProblemCode::Conflict);
        assert!(refused.detail.ends_with(": lab"), "{}", refused.detail);
        assert_eq!(node.roster().fleet_id(), own);
        node.fake.state().moved.clear();
    }
    make_lab(home).await;
    world.join_with(1, &token).await.unwrap();
    world.agree().await;
    let moved = (before, home.project("lab"));
    assert_eq!(node.fake.state().moved, [moved]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_joins_with_the_vms_that_it_has() {
    let mut world = World::new(&["roost-1", "roost-2"]).await;
    world.claim(0).await.unwrap();
    let own = world.nodes[1].roster().fleet_id();
    let create = vm("old", 512);
    let id = create.id.unwrap();
    world.nodes[1].fake.run(&create, &world.nodes[1].root());
    let default = |world: &World| world.nodes[1].project("default");
    let before = default(&world);
    let data = (name("data"), before.clone());
    world.nodes[1].fake.state().volumes.push(data);
    world.join(1).await.unwrap();
    world.agree().await;
    let moved = (before, default(&world));
    assert_ne!(moved.0, moved.1);
    let told = world.nodes[1].fake.state().moved.clone();
    assert_eq!(told, [moved.clone(), moved], "the VM and the volume");
    let found = |at: usize| {
        let fleet = world.nodes[at].fleet.fleet.clone();
        async move { fleet.locate(&VmRef::Id(id), &name("default")).await }
    };
    for at in 0..2 {
        let record = found(at).await.unwrap().peek_unverified().unwrap();
        assert_eq!(record.node, world.nodes[1].id());
        assert_eq!(record.fleet, world.nodes[0].roster().fleet_id());
    }
    let store = world.nodes[1].deps.store.clone();
    let former = store.read(move |tx| tx.get::<FormerFleet>(&own.to_string()));
    assert_eq!(former.await.unwrap().unwrap().record.fleet, own);

    // Not once more: other nodes count on it now.
    let (_, token) = world.node_invite();
    let node = &world.nodes[1];
    let permit = node.permit("fleet.join", &World::alice(), &node.node_target(node.id()));
    let join = JoinFleet {
        invite: token.to_text().to_string(),
        name: None,
    };
    let refused = node.fleet.fleet.join(&permit.unwrap(), join).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::Conflict);
    world.restart(1).await.unwrap();
    assert_eq!(
        *world.nodes[1].roster(),
        *world.nodes[0].roster(),
        "the new fleet is what is stored"
    );
}
