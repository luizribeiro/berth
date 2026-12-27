//! A fleet whose nodes have different versions of roost, as every fleet has while it is updated.
//! What a later version may say differently is in docs/adr/0055-what-may-grow.md.

use std::sync::atomic::Ordering;

use roost_api::ProblemCode;
use roost_service::NodeConfig;
use roost_types::VmRef;
use serde_json::json;

use super::{
    placing::place_of,
    rosters::{knows, put_user, submit},
    world::{World, name, vm},
};

/// The first node is the home of the fleet. Either it is updated first, or another one.
async fn work_together(newer: usize) {
    let mut world = World::new(&["roost-1", "roost-2"]).await;
    world.nodes[newer].is_newer.store(true, Ordering::SeqCst);
    world.claim(0).await.unwrap();
    world.join(1).await.unwrap();
    world.agree().await;
    let own = &world.nodes[newer].fake;
    own.state().speaks = Some(|facts| {
        facts["version"] = json!("9.0.0");
        facts["later"] = json!({ "only": "sundays" });
    });

    submit(&world.nodes[0], put_user("bob")).await.unwrap();
    world.agree().await;
    assert!(world.nodes.iter().all(|node| knows(node, "bob")));

    let project = name("default");
    for (called, asked, on) in [("a", 0, 1), ("b", 1, 0), ("c", 0, 0), ("d", 1, 1)] {
        let created = world.create_on(asked, &vm(called, 256), &[on]).await;
        assert_eq!(place_of(&created.unwrap()), world.nodes[on].id());
        for node in &world.nodes {
            let web = VmRef::Name(name(called));
            let found = node.fleet.fleet.locate(&web, &project).await.unwrap();
            assert_eq!(found.peek_unverified().unwrap().node, world.nodes[on].id());
        }
        let again = world.create(1 - asked, &vm(called, 256)).await;
        assert_eq!(again.unwrap_err().code, ProblemCode::AlreadyExists);
    }
    for node in &world.nodes {
        let nodes = node.fleet.fleet.nodes(&World::alice(), false).await;
        let mut versions: Vec<_> = (nodes.unwrap().into_iter())
            .map(|node| (node.metadata.name, node.status))
            .collect();
        versions.sort_by_key(|(name, _)| name.clone());
        for (at, (name, status)) in versions.iter().enumerate() {
            assert!(
                status.online && status.problem.is_none(),
                "{name}: {status:?}"
            );
            assert_eq!(status.version == "9.0.0", at == newer, "{name}");
        }
    }

    world.add("roost-3", NodeConfig::default()).await;
    world.join(2).await.unwrap();
    world.agree().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fleet_works_while_only_its_home_is_updated() {
    work_together(0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fleet_works_while_only_another_node_is_updated() {
    work_together(1).await;
}
