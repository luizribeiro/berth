//! What a node says when its backend or its host cannot do something.
#![allow(clippy::unwrap_used)]

mod common;

use berth_api::{OpState, Problem, ProblemCode};
use berth_caps::Cap;
use berth_fleet_core::{RefusalClass, ReserveReply};
use berth_service::{PowerOptions, PowerVerb, WriteOptions};
use berth_spec::VmPhase;
use berth_types::VmId;
use serde_json::{Value, json};

use common::{Node, World, create, id};

async fn world_without<const N: usize>(caps: [Cap; N]) -> (World, Node) {
    let world = World::new();
    world.host.lack(caps);
    let node = world.boot().await;
    (world, node)
}

fn is_unsupported(problem: &Problem, text: &str) {
    assert_eq!(problem.code, ProblemCode::Unsupported, "{problem:?}");
    assert!(problem.detail.contains(text), "{problem:?}");
}

impl Node {
    async fn try_power(&self, vm: VmId, verb: PowerVerb, force: bool) -> Result<(), Problem> {
        let permit = self.on(verb.op(), vm).await;
        let options = PowerOptions {
            force,
            ..PowerOptions::default()
        };
        let operation = self.vms.power(&permit, verb, options).await?;
        let operation = self.finished(&operation).await;
        assert_eq!(operation.state, OpState::Succeeded, "{operation:?}");
        Ok(())
    }
}

fn a_named_cpu() -> Value {
    json!({ "cpu": { "model": { "named": "EPYC-v4" } } })
}

#[tokio::test]
async fn what_a_spec_asks_for_in_vain_is_refused_before_anything_is_made() {
    let caps = [Cap::CpuModels, Cap::BootOrder, Cap::GuestPanicEvent];
    let (world, node) = world_without(caps).await;
    let ordered = json!({ "disks": { "a": { "source": "blank", "size": 1, "bootOrder": 1 } } });
    for (spec, field) in [
        (a_named_cpu(), "cpu.model"),
        (ordered, "disks.a.bootOrder"),
        (json!({ "runStrategy": "rerunOnFailure" }), "runStrategy"),
    ] {
        let reply = node.reserve(node.new_id(), &create("web", spec)).await;
        let ReserveReply::Refuse(refusal) = reply.unwrap() else {
            panic!("{field} was not refused");
        };
        assert_eq!(refusal.class, RefusalClass::Unsupported);
        let fields: Vec<_> = refusal.unsupported.iter().map(|why| &*why.path).collect();
        assert_eq!(fields, [field]);
        assert!(
            refusal.reason.contains("the backend fake cannot"),
            "{refusal}"
        );
    }
    assert_eq!(world.leftovers(), Vec::<String>::new());
    let advert = node.admission.advert().await.unwrap();
    let offer = advert.peek_unverified().unwrap().offer().unwrap();
    assert!(!offer.caps.contains(&Cap::CpuModels));
    assert!(offer.lacking.contains_key("cpu.models"));
}

/// The node that took the request may be newer. Another one like it may know what this is.
#[tokio::test]
async fn a_node_leaves_what_it_does_not_know_to_others() {
    let world = World::new();
    let node = world.boot().await;
    for spec in [
        json!({ "fromTheFuture": true }),
        json!({ "cpu": { "vcpus": 0 } }),
    ] {
        let reply = node.reserve(node.new_id(), &create("web", spec)).await;
        let ReserveReply::Refuse(refusal) = reply.unwrap() else {
            panic!("it was not refused");
        };
        assert_eq!(refusal.class, RefusalClass::Unsupported, "{refusal}");
    }
}

#[tokio::test]
async fn a_host_that_lost_something_says_so_before_a_start() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", a_named_cpu()).await);
    node.try_power(vm, PowerVerb::Stop, false).await.unwrap();
    drop(node);

    world.host.lack([Cap::CpuModels, Cap::GuestPanicEvent]);
    let node = world.boot().await;
    let refused = node.try_power(vm, PowerVerb::Start, false).await;
    let refused = refused.unwrap_err();
    is_unsupported(&refused, "leave out cpu.model");
    assert_eq!(refused.fields[0].path, "cpu.model");

    // What has nothing to do with it can still change, but not into something else that is missing.
    let halted = json!({ "runStrategy": "halted" });
    let options = WriteOptions::default();
    node.patch(vm, halted, options.clone()).await.unwrap();
    let rerun = json!({ "runStrategy": "rerunOnFailure" });
    let refused = node.patch(vm, rerun, options.clone()).await.unwrap_err();
    assert_eq!(refused.fields.len(), 1, "{refused:?}");
    assert_eq!(refused.fields[0].path, "runStrategy");

    let fixed = json!({ "runStrategy": "manual", "cpu": { "model": "host" } });
    node.patch(vm, fixed, options).await.unwrap();
    node.settled(vm, VmPhase::Stopped).await;
    node.try_power(vm, PowerVerb::Start, false).await.unwrap();
}
