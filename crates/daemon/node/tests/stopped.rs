//! What becomes of a stopped VM that does not stay for good.
#![allow(clippy::unwrap_used)]

mod common;

use roost_api::EventQuery;
use roost_service::{DeleteOptions, PowerVerb};
use roost_spec::VmPhase;
use roost_types::{Millis, VmId};
use serde_json::json;

use common::{Node, World, id, name, roostd_alone};

/// The most that one look adds.
const STEP: Millis = Millis(5_000);
const MINUTE: Millis = Millis(60_000);

/// Time passes while the node goes on looking at its VMs.
async fn passes(world: &World, time: Millis) {
    for _ in 0..time.0.div_ceil(STEP.0) {
        world.clock.pass(STEP);
        world.host.looked().await;
    }
}

async fn stopped(node: &Node, called: &str) -> VmId {
    let vm = id(&node.create(called, json!({})).await);
    node.settled(vm, VmPhase::Running).await;
    node.power(vm, PowerVerb::Stop).await;
    node.lives(
        vm,
        json!({ "keepStoppedSeconds": 604_800, "idleTimeoutSeconds": 3600 }),
    )
    .await;
    vm
}

/// Whoever compares versions or follows events would hear of it all the time.
#[test]
fn the_count_survives_roostd_and_is_no_news_of_the_vm() {
    let world = World::new();
    let vm = roostd_alone(async {
        let node = world.boot().await;
        let vm = stopped(&node, "web").await;
        let stays = stopped(&node, "stays").await;
        node.lives(stays, json!({ "persistent": true })).await;
        world.host.looked().await;
        let query = EventQuery {
            since: None,
            project: None,
        };
        let mut events = node.vms.events(&node.admin(), query).await.unwrap();
        let before = node.vm(vm).await.metadata;
        passes(&world, Millis(4 * MINUTE.0)).await;
        // Each write goes to the disk.
        assert_eq!(node.stopped_for(vm).await, None);
        passes(&world, Millis(90_000)).await;
        let count = node.stopped_for(vm).await.unwrap();
        assert!((5 * MINUTE.0..=6 * MINUTE.0).contains(&count.0), "{count}");
        assert_eq!(node.stopped_for(stays).await, None);
        assert_eq!(node.vm(vm).await.metadata, before);
        assert!(events.try_recv().is_err());
        vm
    });
    // Nobody has seen how long it was stopped for meanwhile.
    world.clock.pass(Millis(24 * 60 * MINUTE.0));
    roostd_alone(async {
        let node = world.boot().await;
        let before = node.stopped_for(vm).await.unwrap();
        passes(&world, Millis(6 * MINUTE.0)).await;
        let count = node.stopped_for(vm).await.unwrap();
        let new = count.0 - before.0;
        assert!((5 * MINUTE.0..=6 * MINUTE.0).contains(&new), "{count}");

        let permit = node.on("vm.delete", vm).await;
        let deletion = node.vms.delete(&permit, DeleteOptions::default()).await;
        node.finished(&deletion.unwrap()).await;
        assert_eq!(node.stopped_for(vm).await, None);
    });
}

#[test]
fn whoever_changes_a_stopped_vm_or_its_power_starts_the_count_over() {
    let world = World::new();
    let (requests, days) = (["stop", "rename", "unlock"], Millis(500_000_000));
    let vms = roostd_alone(async {
        let node = world.boot().await;
        let mut vms = Vec::new();
        for called in requests.into_iter().chain(["nothing"]) {
            vms.push(stopped(&node, called).await);
        }
        vms
    });
    roostd_alone(world.were_stopped_for(&vms, days));
    roostd_alone(async {
        let node = world.boot().await;
        world.host.looked().await;
        for (request, vm) in requests.into_iter().zip(&vms) {
            assert_eq!(node.stopped_for(*vm).await, Some(days), "{request}");
            match request {
                "stop" => drop(node.power(*vm, PowerVerb::Stop).await),
                "rename" => {
                    let permit = node.on("vm.rename", *vm).await;
                    node.vms.rename(&permit, name("other")).await.unwrap();
                }
                _ => {
                    let permit = node.on("vm.unlock", *vm).await;
                    node.vms.unlock(&permit).await.unwrap();
                }
            }
            assert_eq!(node.stopped_for(*vm).await, None, "{request}");
        }
        passes(&world, Millis(6 * MINUTE.0)).await;
        for vm in &vms[..requests.len()] {
            let count = node.stopped_for(*vm).await.unwrap();
            assert!(count.0 <= 6 * MINUTE.0, "{count}");
        }
        assert!(node.stopped_for(vms[requests.len()]).await.unwrap() > days);
    });
}
