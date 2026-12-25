//! What a node says when its backend or its host cannot do something.
#![allow(clippy::unwrap_used)]

mod common;

use berth_api::{AgentState, Condition, OpState, Problem, ProblemCode};
use berth_caps::{Cap, CapSet};
use berth_fleet_core::{RefusalClass, ReserveReply};
use berth_service::{DeleteOptions, PowerOptions, PowerVerb, StreamRequest, WriteOptions};
use berth_spec::VmPhase;
use berth_types::VmId;
use berth_vmm_proto::{AgentEvent, VmmEvent};
use serde_json::{Value, json};

use common::{Node, Proxy, World, create, id};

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

    async fn try_delete(&self, vm: VmId, power_off: bool) -> Result<(), Problem> {
        let permit = self.on("vm.delete", vm).await;
        let options = DeleteOptions {
            power_off,
            ..DeleteOptions::default()
        };
        let operation = self.vms.delete(&permit, options).await?;
        assert_eq!(self.finished(&operation).await.error, None);
        Ok(())
    }

    async fn operations(&self) -> usize {
        self.vms.operations(&self.admin()).await.unwrap().len()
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

/// Nothing says that a VM may be cut off when a guest cannot be asked, so nobody may do it on the way.
#[tokio::test]
async fn a_vm_is_never_cut_off_without_a_word() {
    let (_world, node) = world_without([Cap::AcpiShutdown]).await;
    let vm = id(&node.create("web", json!({})).await);
    let before = node.operations().await;
    let problems = [
        node.try_power(vm, PowerVerb::Stop, false).await,
        node.try_power(vm, PowerVerb::Restart, false).await,
        node.try_delete(vm, false).await,
    ];
    for problem in problems {
        is_unsupported(&problem.unwrap_err(), "force it");
    }
    assert_eq!(node.vm(vm).await.status.phase, VmPhase::Running);
    assert_eq!(node.operations().await, before);

    node.try_power(vm, PowerVerb::Stop, true).await.unwrap();
    // One that is down needs no power button.
    node.try_delete(vm, false).await.unwrap();
}

#[tokio::test]
async fn an_agent_can_be_asked_instead_of_a_power_button_while_it_is_there() {
    let (world, node) = world_without([Cap::AcpiShutdown]).await;
    let vm = id(&node.create("web", json!({})).await);
    let all: CapSet = Cap::ALL.iter().copied().collect();
    let without = &all - &[Cap::AcpiShutdown].into();
    let agent_is = async |state| {
        let is_so = async || (node.vm(vm).await.status.agent.state == state).then_some(());
        node.eventually("the state of the agent is known", is_so)
            .await;
    };
    let ready = || VmmEvent::Agent(AgentEvent::ready("1.0", "boot"));
    let mut proxy = Proxy::with_caps(&world, vm, without.clone()).await;
    proxy.tell(ready()).await;
    agent_is(AgentState::Ready).await;

    // The next proxy has yet to find the agent.
    drop(proxy);
    agent_is(AgentState::Lost).await;
    let mut proxy = Proxy::with_caps(&world, vm, without).await;
    let refused = node.try_power(vm, PowerVerb::Stop, false).await;
    is_unsupported(&refused.unwrap_err(), "force it");
    proxy.tell(ready()).await;
    agent_is(AgentState::Ready).await;
    node.try_power(vm, PowerVerb::Stop, false).await.unwrap();

    // What the agent of the last run said is no word about the guest of this one.
    node.try_power(vm, PowerVerb::Start, false).await.unwrap();
    let refused = node.try_power(vm, PowerVerb::Stop, false).await;
    is_unsupported(&refused.unwrap_err(), "force it");
}

#[tokio::test]
async fn an_action_that_the_backend_lacks_is_refused_and_changes_nothing() {
    let caps = [Cap::Reset, Cap::SerialConsole, Cap::VsockChannel];
    let (_world, node) = world_without(caps).await;
    let vm = id(&node.create("web", json!({})).await);
    let before = node.operations().await;
    let reset = node.try_power(vm, PowerVerb::Reset, false).await;
    is_unsupported(&reset.unwrap_err(), "restart the VM");
    for (request, text) in [
        (StreamRequest::Console { replay_bytes: 0 }, "serial console"),
        (StreamRequest::Connect { port: 22 }, "port 22 of the guest"),
    ] {
        let permit = node.on(request.op(), vm).await;
        let refused = node.vms.stream(&permit, request).await.err().unwrap();
        is_unsupported(&refused, text);
    }
    assert_eq!(node.operations().await, before);
}

/// After an update the node knows a newer backend than the one that still runs the VM.
#[tokio::test]
async fn the_vmm_that_runs_a_vm_says_what_it_can_do() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    let all: CapSet = Cap::ALL.iter().copied().collect();
    let without = &all - &[Cap::SerialConsole].into();
    let _proxy = Proxy::with_caps(&world, vm, without).await;
    let permit = node.on("vm.console", vm).await;
    node.eventually("the proxy is heard", async || {
        let request = StreamRequest::Console { replay_bytes: 0 };
        let refused = node.vms.stream(&permit, request).await.err()?;
        (refused.code == ProblemCode::Unsupported).then_some(())
    })
    .await;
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

/// Otherwise its owner could neither keep it from starting with the host nor make it smaller.
#[tokio::test]
async fn a_vm_that_its_host_cannot_run_any_more_can_be_changed() {
    let world = World::new();
    world.host.has_autostart();
    let node = world.boot().await;
    let mut spec = a_named_cpu();
    spec["autostart"] = json!({ "order": 1 });
    let vm = id(&node.create("web", spec).await);
    node.try_power(vm, PowerVerb::Stop, false).await.unwrap();
    drop(node);

    world.host.lack([Cap::CpuModels, Cap::BootOrder]);
    let node = world.boot().await;
    let options = WriteOptions::default;
    assert!(world.host.starts_with_host(vm));
    for change in [
        json!({ "autostart": null }),
        json!({ "stop": { "gracefulTimeoutSeconds": 7 } }),
        json!({ "memory": { "mib": 512 } }),
        json!({ "ttlSeconds": 90_000 }),
        json!({ "disks": { "more": { "source": "blank", "size": 1 } } }),
    ] {
        node.patch(vm, change, options()).await.unwrap();
    }
    assert!(!world.host.starts_with_host(vm));
    let ordered = json!({ "disks": { "more": { "bootOrder": 1 } } });
    let refused = node.patch(vm, ordered, options()).await.unwrap_err();
    assert_eq!(refused.fields[0].path, "disks.more.bootOrder");
    let conditions = node.vm(vm).await.status.conditions;
    let says_why = |condition: &Condition| condition.message.contains("leave out cpu.model");
    assert!(conditions.iter().any(says_why), "{conditions:?}");
    drop(node);

    // What was stored meanwhile reaches the host with the first start that works.
    world.host.lack([]);
    world.host.update();
    let node = world.boot().await;
    assert_eq!(node.vm(vm).await.status.conditions, []);
    let permit = node.on_credentials("vm.clone", vm).await;
    let copy = node.vms.clone_vm(&permit, node.a_clone("copy")).await;
    assert!(copy.unwrap_err().detail.contains("start it once"));
    node.try_power(vm, PowerVerb::Start, false).await.unwrap();
    let started = node.vm(vm).await;
    assert_eq!(started.spec.memory.mib.0, 512);
    assert_eq!(started.status.pending_restart, Vec::<String>::new());
    node.try_power(vm, PowerVerb::Restart, false).await.unwrap();
}
