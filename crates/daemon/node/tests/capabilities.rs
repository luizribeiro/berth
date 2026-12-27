//! What a node says when its backend or its host cannot do something.
#![allow(clippy::unwrap_used)]

mod common;

use std::sync::atomic::Ordering;

use roost_api::{AgentState, Condition, OpState, Problem, ProblemCode, StopReason};
use roost_caps::{Cap, CapSet};
use roost_fleet_core::{RefusalClass, ReserveReply};
use roost_privd_proto::{CoreRequest, HostRequest};
use roost_service::{
    DeleteOptions, PowerOptions, PowerVerb, StorageService, StreamRequest, WriteOptions,
};
use roost_spec::VmPhase;
use roost_types::{MiB, Millis, VmId};
use roost_vmm_proto::{AgentEvent, Observed, PauseReason, RunState, VmmEvent};
use serde_json::{Value, json};

use common::{Node, Proxy, World, create, id, roostd};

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

    async fn missing(&self, vm: VmId) -> Vec<(String, String)> {
        let missing = self.vm(vm).await.status.missing.into_iter();
        let missing = missing.map(|missing| (missing.capability, missing.message));
        missing.collect()
    }

    async fn operations(&self) -> usize {
        self.vms.operations(&self.admin()).await.unwrap().len()
    }
}

fn a_named_cpu() -> Value {
    json!({ "cpu": { "model": "EPYC-v4" } })
}

#[tokio::test]
async fn what_a_spec_asks_for_in_vain_is_refused_before_anything_is_made() {
    let caps = [
        Cap::CpuModels,
        Cap::BootOrder,
        Cap::GuestShutdownEvent,
        Cap::CloudInit,
        Cap::PortForward,
    ];
    let (world, node) = world_without(caps).await;
    let ordered = json!({ "disks": { "a": { "source": "blank", "size": 1, "bootOrder": 1 } } });
    let always = json!({ "runStrategy": "always" });
    for (spec, field) in [
        (a_named_cpu(), "cpu.model"),
        (json!({"cloudInit":{}}), "cloudInit"),
        (
            json!({"nics":{"lan":{"forwards":{"ssh":{"guestPort":22}}}}}),
            "nics.lan.forwards",
        ),
        (ordered, "disks.a.bootOrder"),
        (json!({}), "runStrategy"),
        (
            json!({ "placement": { "require": { "capabilities": ["cpu.models"] } } }),
            "placement.require.capabilities",
        ),
        (
            json!({ "placement": { "require": { "capabilities": ["cpu.later"] } } }),
            "placement.require.capabilities",
        ),
    ] {
        let mut spec = spec;
        if field != "runStrategy" {
            roost_spec::merge(&mut spec, always.clone());
        }
        let reply = node.reserve(node.new_id(), &create("web", spec)).await;
        let ReserveReply::Refuse(refusal) = reply.unwrap() else {
            panic!("{field} was not refused");
        };
        assert_eq!(refusal.class, RefusalClass::Unsupported);
        let fields: Vec<_> = refusal.unsupported.iter().map(|why| &*why.path).collect();
        assert_eq!(fields, [field]);
        let is_told = ["the backend fake cannot", "no capability cpu.later"];
        let is_told = is_told.iter().any(|text| refusal.reason.contains(text));
        assert!(is_told, "{refusal}");
    }
    assert_eq!(world.leftovers(), Vec::<String>::new());
    let advert = node.admission.advert().await.unwrap();
    let facts = advert.peek_unverified().unwrap().facts().unwrap();
    assert_eq!(facts.host_os.as_deref(), Some(std::env::consts::OS));
    assert_eq!(facts.host_arch, Some(roost_types::Arch::X86_64));
    let [offer] = &facts.offers[..] else {
        panic!("{facts:?}");
    };
    assert!(!offer.caps.contains(&Cap::CpuModels));
    assert!(offer.lacking.contains_key("cpu.models"));
}

#[tokio::test]
async fn a_stopped_vm_keeps_its_backend_on_ordinary_edits() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    node.try_power(vm, PowerVerb::Stop, false).await.unwrap();
    let before = node.vm(vm).await;
    let change = json!({"placement":{"require":{"backend":"other"}}});
    let error = node
        .patch(vm, change, WriteOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.fields[0].path, "placement.require.backend");
    assert_eq!(node.vm(vm).await.spec, before.spec);
    let same = json!({"placement":{"require":{"backend":"fake"}}});
    node.patch(vm, same, WriteOptions::default()).await.unwrap();
    node.try_power(vm, PowerVerb::Start, false).await.unwrap();
}

#[tokio::test]
async fn a_node_signs_what_it_is_and_what_it_has() {
    let world = World::new();
    let node = world.boot().await;
    let advert = node.admission.advert().await.unwrap();
    let facts = advert.peek_unverified().unwrap().facts().unwrap();
    assert_eq!(facts.version, env!("CARGO_PKG_VERSION"));
    assert!(!facts.cpu.unwrap().name.is_empty());
    let is_told = cfg!(target_arch = "x86_64");
    assert_eq!(facts.virtual_machine.is_some(), is_told);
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
async fn a_vm_that_stays_off_after_a_crash_says_so() {
    let (_world, node) = world_without([Cap::GuestPanicEvent]).await;
    for (name, spec, says) in [
        ("web", json!({}), true),
        ("db", json!({ "runStrategy": "always" }), false),
    ] {
        let vm = id(&node.create(name, spec).await);
        let conditions = node.vm(vm).await.status.conditions;
        let about = |condition: &Condition| condition.message.contains("a crash of a guest");
        assert_eq!(conditions.iter().any(about), says, "{conditions:?}");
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
async fn a_vm_whose_time_is_up_is_stopped_also_without_a_word() {
    let (world, node) = world_without([Cap::AcpiShutdown]).await;
    let vm = id(&node.create("web", json!({ "ttlSeconds": 3600 })).await);
    world.clock.pass(Millis(3_601_000));
    node.settled(vm, VmPhase::Stopped).await;
    let stopped = node.vm(vm).await.status.last_stop.unwrap();
    assert_eq!(stopped.reason, StopReason::Expired);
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
    assert_eq!(refused.unwrap_err().code, ProblemCode::Unavailable);
    let run = node
        .settled(vm, VmPhase::Unknown)
        .await
        .status
        .incarnation
        .unwrap();
    let observed = Observed::new(RunState::Running, run);
    proxy.tell(VmmEvent::Observed(observed)).await;
    node.settled(vm, VmPhase::Running).await;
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
async fn nothing_gives_way_to_a_request_that_is_refused() {
    let (world, node) = world_without([Cap::AcpiShutdown]).await;
    let vm = id(&node.create("web", json!({})).await);
    let all: CapSet = Cap::ALL.iter().copied().collect();
    let without = &all - &[Cap::AcpiShutdown].into();
    let mut proxy = Proxy::with_caps(&world, vm, without).await;
    let ready = VmmEvent::Agent(AgentEvent::ready("1.0", "boot"));
    proxy.tell(ready).await;
    let agent_is = async |state| {
        let is_so = async || (node.vm(vm).await.status.agent.state == state).then_some(());
        node.eventually("the state of the agent is known", is_so)
            .await;
    };
    agent_is(AgentState::Ready).await;
    world.host.deaf.store(true, Ordering::SeqCst);
    let permit = node.on("vm.stop", vm).await;
    let stop = (node.vms).power(&permit, PowerVerb::Stop, PowerOptions::default());
    let stop = stop.await.unwrap();
    let waits = async || {
        let steps = node.now(&stop).await.steps;
        steps.last()?.gives_up_at
    };
    let deadline = node.eventually("the guest was asked", waits).await;
    let sooner = PowerOptions {
        graceful: Some(Millis(10_000)),
        ..PowerOptions::default()
    };
    proxy
        .tell(VmmEvent::State(RunState::Paused {
            reason: PauseReason::GuestSuspended,
        }))
        .await;
    proxy
        .tell(VmmEvent::Agent(AgentEvent::report(common::report(
            "debian",
        ))))
        .await;
    node.eventually("the proxy reported after suspend", async || {
        node.vm(vm).await.status.agent.user
    })
    .await;
    let refused = node.vms.power(&permit, PowerVerb::Stop, sooner).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::Conflict);
    assert_eq!(waits().await, Some(deadline));

    drop(proxy);
    agent_is(AgentState::Lost).await;
    let refused = node.vms.power(&permit, PowerVerb::Stop, sooner).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::Unavailable);
    assert_eq!(waits().await, Some(deadline));
    let permit = node.on("vm.restart", vm).await;
    let refused = node.vms.power(&permit, PowerVerb::Restart, sooner).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::Locked);
    assert_eq!(node.now(&stop).await.state, OpState::Running);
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
    let permit = node.on("vm.log", vm).await;
    let refused = node.vms.log(&permit, false).await.unwrap_err();
    is_unsupported(&refused, "serial console");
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
async fn a_vm_shows_the_processor_that_its_guest_was_started_with() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    let sees = node.settled(vm, VmPhase::Running).await.status.cpu;
    assert!(!sees.as_ref().unwrap().name.is_empty());
    let changed = node.patch(vm, a_named_cpu(), WriteOptions::default()).await;
    let status = changed.unwrap().object.status;
    assert_eq!(status.pending_restart, ["cpu.model"]);
    assert_eq!(status.cpu, sees);
    node.try_power(vm, PowerVerb::Stop, false).await.unwrap();
    let stopped = node.settled(vm, VmPhase::Stopped).await;
    assert_eq!(stopped.status.cpu, None);
}

#[tokio::test]
async fn a_host_that_lost_something_says_so_before_a_start() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", a_named_cpu()).await);
    node.try_power(vm, PowerVerb::Stop, false).await.unwrap();
    drop(node);

    world.host.lack([Cap::CpuModels, Cap::GuestShutdownEvent]);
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

/// It runs as well without, so nobody is refused who does not insist on it.
#[tokio::test]
async fn a_vm_says_when_its_weight_has_no_effect() {
    let (_world, node) = world_without([Cap::CpuWeight]).await;
    let weight = json!({ "cpu": { "weight": 200 } });
    let usual = id(&node.create("usual", json!({})).await);
    let heavy = id(&node.create("heavy", weight.clone()).await);
    assert_eq!(node.vm(usual).await.status.conditions, []);
    let conditions = node.vm(heavy).await.status.conditions;
    let [condition] = &conditions[..] else {
        panic!("{conditions:?}");
    };
    assert_eq!((&*condition.kind, condition.ok), ("cpuWeight", false));
    let what = "cannot give a VM more or less of busy CPUs than others on this host";
    assert!(condition.message.contains(what), "{condition:?}");

    let mut insists = weight;
    insists["placement"] = json!({ "require": { "capabilities": ["cpu.weight"] } });
    let reply = node.reserve(node.new_id(), &create("sure", insists)).await;
    let ReserveReply::Refuse(refusal) = reply.unwrap() else {
        panic!("somebody who insists on a weight got a VM without it");
    };
    assert_eq!(refusal.class, RefusalClass::Unsupported);
}

/// Its owner would believe that the VM leaves the CPUs to others.
#[tokio::test]
async fn a_weight_that_cannot_reach_a_vm_that_runs_is_refused() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", a_named_cpu()).await);
    drop(node);
    world.host.lack([Cap::CpuModels]);
    let node = world.boot().await;
    let weight = json!({ "cpu": { "weight": 25 } });
    let memory = json!({ "memory": { "mib": 512 } });
    let both = json!({ "cpu": { "weight": 25 }, "memory": { "mib": 512 } });
    let try_patch = async |change| node.patch(vm, change, WriteOptions::default()).await;
    let refused = async |change| {
        let refused = try_patch(change).await.unwrap_err();
        assert_eq!(refused.fields[0].path, "cpu.weight", "{refused:?}");
    };
    refused(weight.clone()).await;
    refused(both).await;
    try_patch(memory).await.unwrap();
    refused(weight.clone()).await;
    node.try_power(vm, PowerVerb::Stop, false).await.unwrap();
    let changed = try_patch(weight).await.unwrap().object;
    assert_eq!(changed.spec.cpu.weight, Some(25));
}

/// Otherwise its owner could neither keep it from starting with the host nor make it smaller.
#[tokio::test]
async fn a_vm_that_its_host_cannot_run_any_more_can_be_changed() {
    let world = World::new();
    world.host.has_autostart();
    let node = world.boot().await;
    let mut spec = a_named_cpu();
    spec["autostart"] = json!({ "enabled": true, "order": 1 });
    spec["disks"] = json!({ "data": { "source": "blank", "size": 1 } });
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
        json!({ "disks": { "data": null } }),
    ] {
        node.patch(vm, change, options()).await.unwrap();
    }
    assert!(!world.host.starts_with_host(vm));
    let volumes = world.storage.volumes(&node.admin()).await.unwrap();
    let kept = volumes.iter().map(|volume| volume.metadata.name.as_str());
    assert_eq!(kept.collect::<Vec<_>>(), ["web-data"]);
    let ordered = json!({ "disks": { "more": { "bootOrder": 1 } } });
    let refused = node.patch(vm, ordered, options()).await.unwrap_err();
    assert_eq!(refused.fields[0].path, "disks.more.bootOrder");
    // Not every host can do it, and no launch file reaches this one that would find out.
    let with_host = json!({ "autostart": { "enabled": true, "order": 1 } });
    let refused = node.patch(vm, with_host, options()).await.unwrap_err();
    assert_eq!(refused.fields[0].path, "autostart");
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
    let copy = node.copy(&permit, vm, node.a_clone("copy")).await;
    assert!(copy.unwrap_err().detail.contains("start it once"));
    node.try_power(vm, PowerVerb::Start, false).await.unwrap();
    let started = node.vm(vm).await;
    assert_eq!(started.spec.memory.mib, Some(MiB(512)));
    assert_eq!(started.status.pending_restart, Vec::<String>::new());
    node.try_power(vm, PowerVerb::Restart, false).await.unwrap();
}

/// Only the node that has the volume knows what it lies on, and it has to say so before a start and
/// when the owner changes something else.
#[tokio::test]
async fn a_volume_that_lies_on_an_image_needs_what_an_image_does() {
    let world = World::new();
    let node = world.boot().await;
    let digest = world.storage.add_image("debian", 1);
    let image = json!({ "source": { "image": format!("sha256:{digest}") } });
    let first = json!({ "disks": { "root": image }, "runStrategy": "manual" });
    let first = id(&node.create("first", first).await);
    let permit = node.on("vm.delete", first).await;
    let options = DeleteOptions {
        keep_volumes: true,
        ..DeleteOptions::default()
    };
    let deleted = node.vms.delete(&permit, options).await.unwrap();
    assert_eq!(node.finished(&deleted).await.error, None);
    let volumes = world.storage.volumes(&node.admin()).await.unwrap();
    let kept = &volumes[0].metadata.name;
    let spec = json!({
        "disks": { "root": { "source": { "volume": kept } } },
        "runStrategy": "manual",
    });
    let vm = id(&node.create("second", spec).await);
    drop(node);

    world.host.lack([Cap::DiskOverlay]);
    let node = world.boot().await;
    let conditions = node.vm(vm).await.status.conditions;
    assert_eq!(conditions.len(), 1, "{conditions:?}");
    assert!(conditions[0].message.contains("disks.root.source"));
    assert_eq!(node.vm(vm).await.status.conditions, conditions);
    let smaller = json!({ "memory": { "mib": 512 } });
    let patch = node.patch(vm, smaller, WriteOptions::default());
    patch.await.unwrap();
}

#[tokio::test]
async fn unavailable_image_isolation_refuses_new_overlays_but_still_boots_them() {
    let mut world = World::new();
    let node = world.boot().await;
    let digest = world.storage.add_image("debian", 1);
    let spec = json!({
        "disks": { "root": { "source": { "image": format!("sha256:{digest}") } } },
        "runStrategy": "manual",
    });
    let existing = id(&node.create("existing", spec.clone()).await);
    drop(node);

    world.image_isolation = false;
    let node = world.boot().await;
    let vm = node.new_id();
    let request = create("fresh", spec);
    let ReserveReply::Refuse(refusal) = node.reserve(vm, &request).await.unwrap() else {
        panic!("an unavailable worker must prevent reservation");
    };
    assert_eq!(refusal.class, RefusalClass::Unsupported);
    assert_eq!(refusal.unsupported[0].path, "disks.root.source");
    assert!(
        refusal.unsupported[0]
            .message
            .contains("image isolation is unavailable")
    );
    let advert = node.admission.advert().await.unwrap();
    let facts = advert.peek_unverified().unwrap().facts().unwrap();
    let offer = &facts.offers[0];
    assert!(offer.caps.contains(&Cap::DiskOverlay));
    assert!(!offer.caps.contains(&Cap::DiskMaterialize));
    assert_eq!(
        offer.lacking["disk.materialize"],
        "image isolation is unavailable on this node"
    );
    node.try_power(existing, PowerVerb::Start, false)
        .await
        .unwrap();
}

/// Only a VMM may write down how large a disk on an image is. The host makes any other file longer.
#[tokio::test]
async fn a_disk_on_an_image_grows_only_with_a_vmm_that_can_do_that() {
    let (world, node) = world_without([Cap::DiskGrow]).await;
    let digest = world.storage.add_image("debian", 1);
    let spec = json!({
        "disks": {
            "root": { "source": { "image": format!("sha256:{digest}") } },
            "data": { "source": "blank", "size": 1 },
        },
        "runStrategy": "manual",
    });
    let vm = id(&node.create("web", spec).await);
    let grow = |disk: &str| json!({ "disks": { disk: { "size": 2 } } });
    let refused = node.patch(vm, grow("root"), WriteOptions::default());
    let refused = refused.await.unwrap_err();
    is_unsupported(&refused, "disk.grow");
    assert_eq!(refused.fields[0].path, "disks.root.size");
    let grown = node.patch(vm, grow("data"), WriteOptions::default()).await;
    assert!(grown.unwrap().changed);
}

/// The host would start the VM from its old launch file, and the owner would be told nothing of it.
#[test]
fn a_vm_whose_change_waits_starts_with_its_host_only_through_roostd() {
    let world = World::new();
    world.host.has_autostart();
    let vms = roostd(async {
        let node = world.boot().await;
        let mut spec = a_named_cpu();
        spec["autostart"] = json!({ "enabled": true, "order": 1 });
        spec["runStrategy"] = "manual".into();
        let mut vms = Vec::new();
        for called in ["up", "ended"] {
            let vm = id(&node.create(called, spec.clone()).await);
            node.try_power(vm, PowerVerb::Start, false).await.unwrap();
            vms.push(vm);
        }
        vms
    });
    world.host.lack([Cap::CpuModels]);
    roostd(async {
        let node = world.boot().await;
        for &vm in &vms {
            let smaller = json!({ "memory": { "mib": 512 } });
            let patch = node.patch(vm, smaller, WriteOptions::default());
            patch.await.unwrap();
            assert!(!world.host.starts_with_host(vm));
        }
        // A guest that shut down comes back with its host like any other.
        world.host.fake.exit(&vms[1], 0).unwrap();
        node.settled(vms[1], VmPhase::Stopped).await;
        world.host.looked().await;
        assert_eq!(node.vm(vms[1]).await.status.phase, VmPhase::Stopped);
    });
    world.host.reboot(&vms);
    world.host.lack([]);
    roostd(async {
        let node = world.boot().await;
        for &vm in &vms {
            node.settled(vm, VmPhase::Running).await;
            assert!(last_launch(&world, vm).contains("memory=512"));
            assert!(world.host.starts_with_host(vm));
        }
    });
}

/// What the VMM was last told about a VM.
fn last_launch(world: &World, vm: VmId) -> String {
    let requests = world.host.fake.requests().into_iter().rev();
    let mut launches = requests.filter_map(|request| match request {
        HostRequest::Core(CoreRequest::Apply { launch, .. }) if launch.vm == vm => Some(launch),
        _ => None,
    });
    format!("{:?}", launches.next().unwrap().vmm)
}

/// The VMM of a VM that has been running since before an update can lack what this node offers now.
#[tokio::test]
async fn what_only_a_newer_vmm_can_do_waits_for_a_restart() {
    let world = World::new();
    let causes = [Cap::GuestShutdownEvent, Cap::GuestPanicEvent];
    world.host.lack(causes);
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({ "runStrategy": "always" })).await);
    let all: CapSet = Cap::ALL.iter().copied().collect();
    let without = &all - &causes.into();
    let before = Proxy::with_caps(&world, vm, without.clone()).await;
    drop((node, before));
    world.host.lack([]);
    world.host.update();
    let node = world.boot().await;
    let _proxy = Proxy::with_caps(&world, vm, without).await;
    let require = |caps: Value| json!({ "require": { "capabilities": caps } });
    let change = json!({
        "runStrategy": "rerunOnFailure",
        "placement": require(json!(["lifecycle.pause"])),
    });
    let patch = node.patch(vm, change, WriteOptions::default());
    let generation = patch.await.unwrap().object.metadata.generation;
    node.eventually("the proxy is heard", async || {
        let status = node.vm(vm).await.status;
        let waits = status.pending_restart == ["runStrategy"];
        (waits && status.observed_generation < generation).then_some(())
    })
    .await;
    let change = json!({
        "runStrategy": "always",
        "placement": require(json!(["stop.cause.panic"])),
    });
    let patch = node.patch(vm, change, WriteOptions::default());
    let pending = patch.await.unwrap().object.status.pending_restart;
    assert_eq!(pending, ["placement.require.capabilities"]);
    node.try_power(vm, PowerVerb::Restart, true).await.unwrap();
    let status = node.vm(vm).await.status;
    assert_eq!(status.pending_restart, [""; 0]);
}

/// So a rollback of roostd costs at most the VMs that have something new.
#[test]
fn a_vm_of_a_newer_release_stops_only_itself() {
    let world = World::new();
    let (newer, other) = roostd(async {
        let node = world.boot().await;
        let manual = || json!({ "runStrategy": "manual" });
        let newer = id(&node.create("newer", manual()).await);
        let other = id(&node.create("other", manual()).await);
        node.rewrite(newer, |row| {
            let definition = &mut row["definition"];
            let has = definition["has"].as_array_mut().unwrap();
            has.push("cpu.later".into());
            let require = &mut definition["spec"]["placement"]["require"];
            require["capabilities"] = json!(["tpm"]);
        })
        .await;
        (newer, other)
    });
    let has_new = async |node: &Node| {
        let [condition] = &node.vm(newer).await.status.conditions[..] else {
            panic!("it should lack something");
        };
        let texts = ["no capability tpm", "the VM has cpu.later"];
        texts.map(|text| condition.message.contains(text))
    };
    roostd(async {
        let node = world.boot().await;
        assert_eq!(node.vms.list(&node.admin()).await.unwrap().len(), 2);
        node.try_power(other, PowerVerb::Start, false)
            .await
            .unwrap();
        assert_eq!(has_new(&node).await, [true, true]);
        let refused = node.try_power(newer, PowerVerb::Start, false).await;
        is_unsupported(&refused.unwrap_err(), "newer release");
        // Whoever withdraws the requirement still has a VM with the rest.
        let change = json!({
            "memory": { "mib": 512 },
            "placement": { "require": { "capabilities": [] } },
        });
        let patch = node.patch(newer, change, WriteOptions::default());
        patch.await.unwrap();
        assert_eq!(has_new(&node).await, [false, true]);
    });
    roostd(async {
        let node = world.boot().await;
        assert_eq!(has_new(&node).await, [false, true]);
    });
}

/// No guest has seen what no host could run, so withdrawing it leaves nothing behind.
#[test]
fn a_requirement_that_reached_no_host_can_be_withdrawn() {
    let world = World::new();
    world.host.lack([Cap::VmGenId]);
    let mut spec = a_named_cpu();
    spec["runStrategy"] = "manual".into();
    let vm = roostd(async {
        let node = world.boot().await;
        id(&node.create("web", spec).await)
    });
    let require = async |node: &Node, caps: Value| {
        let change = json!({ "placement": { "require": { "capabilities": caps } } });
        let patch = node.patch(vm, change, WriteOptions::default());
        patch.await.unwrap();
    };
    world.host.lack([Cap::CpuModels]);
    roostd(async {
        let node = world.boot().await;
        require(&node, json!(["identity.vmgenid"])).await;
        assert_eq!(node.missing(vm).await, []);
        require(&node, json!([])).await;
        assert_eq!(node.missing(vm).await.len(), 1);
    });
    world.host.lack([Cap::VmGenId]);
    roostd(async {
        let node = world.boot().await;
        node.try_power(vm, PowerVerb::Start, false).await.unwrap();
        assert!(!last_launch(&world, vm).contains("vmgenid="));
    });
}

/// A restart would be refused, so nobody may be told that it brings the rest.
#[test]
fn what_a_vm_was_promised_and_the_host_lost_meanwhile_is_not_promised_any_more() {
    let world = World::new();
    world.host.lack([Cap::VmGenId]);
    let vm = roostd(async {
        let node = world.boot().await;
        id(&node.create("web", json!({})).await)
    });
    for (lacks, told) in [
        (CapSet::new(), "when it restarts"),
        ([Cap::VmGenId].into(), "cannot tell a guest"),
    ] {
        world.host.lack(lacks);
        roostd(async {
            let node = world.boot().await;
            let caps = json!(["identity.vmgenid"]);
            let change = json!({ "placement": { "require": { "capabilities": caps } } });
            let patch = node.patch(vm, change, WriteOptions::default());
            patch.await.unwrap();
            let why = &node.missing(vm).await[0].1;
            assert!(why.contains(told), "{why}");
        });
    }
}

#[test]
fn a_vm_runs_without_what_it_only_wished_for_and_gets_no_other_hardware_later() {
    let world = World::new();
    world.host.lack([Cap::VmGenId]);
    let vm = roostd(async {
        let node = world.boot().await;
        let vm = id(&node.create("web", json!({})).await);
        let launch = last_launch(&world, vm);
        assert!(launch.contains("smbios=") && !launch.contains("vmgenid="));
        let [(cap, why)] = &node.missing(vm).await[..] else {
            panic!("not only one thing is missing");
        };
        assert_eq!(cap, "identity.vmgenid");
        assert!(
            why.contains("the backend fake cannot tell a guest"),
            "{why}"
        );
        vm
    });

    world.host.lack([]);
    world.host.update();
    roostd(async {
        let node = world.boot().await;
        node.try_power(vm, PowerVerb::Restart, false).await.unwrap();
        assert!(!last_launch(&world, vm).contains("vmgenid="));
        let more = json!({ "memory": { "mib": 512 } });
        node.patch(vm, more, WriteOptions::default()).await.unwrap();
        node.try_power(vm, PowerVerb::Restart, false).await.unwrap();
        assert!(!last_launch(&world, vm).contains("vmgenid="));
        let why = &node.missing(vm).await[0].1;
        assert!(why.contains("made without it"), "{why}");
        let asks = |caps: Value| json!({ "placement": { "require": { "capabilities": caps } } });
        let ask = asks(json!(["identity.vmgenid"]));
        let new = id(&node.create("new", json!({})).await);
        assert!(last_launch(&world, new).contains("vmgenid="));
        assert_eq!(node.missing(new).await, []);
        let patch = node.patch(new, ask.clone(), WriteOptions::default());
        let changed = patch.await.unwrap();
        assert_eq!(changed.object.status.pending_restart, [""; 0]);

        // Whoever asks for it gets it, and keeps it.
        let patch = node.patch(vm, ask.clone(), WriteOptions::default());
        let changed = patch.await.unwrap();
        let pending = changed.object.status.pending_restart;
        assert_eq!(pending, ["placement.require.capabilities"]);
        assert!(node.missing(vm).await[0].1.contains("when it restarts"));
        // Not if nobody asks for it any more before the guest has seen it.
        let nothing = asks(json!([]));
        let patch = node.patch(vm, nothing.clone(), WriteOptions::default());
        let changed = patch.await.unwrap();
        assert_eq!(changed.object.status.pending_restart, [""; 0]);
        node.try_power(vm, PowerVerb::Restart, false).await.unwrap();
        assert!(!last_launch(&world, vm).contains("vmgenid="));
        assert_eq!(node.missing(vm).await.len(), 1);

        node.patch(vm, ask, WriteOptions::default()).await.unwrap();
        node.try_power(vm, PowerVerb::Restart, false).await.unwrap();
        assert!(last_launch(&world, vm).contains("vmgenid="));
        let patch = node.patch(vm, nothing, WriteOptions::default());
        let changed = patch.await.unwrap();
        assert_eq!(changed.object.status.pending_restart, [""; 0]);
        node.try_power(vm, PowerVerb::Restart, false).await.unwrap();
        assert!(last_launch(&world, vm).contains("vmgenid="));
        assert_eq!(node.missing(vm).await, []);
    });
}

/// Its guest may have made its machine ID from it, or have written it down to notice that it is a copy.
#[test]
fn a_vm_and_its_copies_never_lose_what_the_vm_has() {
    let world = World::new();
    let has_all = roostd(async {
        let node = world.boot().await;
        let has_all = id(&node.create("web", json!({})).await);
        node.try_power(has_all, PowerVerb::Stop, false)
            .await
            .unwrap();
        has_all
    });

    world.host.lack([Cap::SmbiosIdentity, Cap::VmGenId]);
    roostd(async {
        let node = world.boot().await;
        let conditions = node.vm(has_all).await.status.conditions;
        assert_eq!(conditions.len(), 1);
        assert!(conditions[0].message.contains("the VM has had it so far"));
        let refused = node.try_power(has_all, PowerVerb::Start, false).await;
        is_unsupported(&refused.unwrap_err(), "VM generation id");
        let copy = async |vm| {
            let permit = node.on_credentials("vm.clone", vm).await;
            node.copy(&permit, vm, node.a_clone("copy")).await
        };
        is_unsupported(&copy(has_all).await.unwrap_err(), "SMBIOS UUID");

        // One that never had it knows no other value, so its copy lacks nothing.
        let has_none = id(&node.create("bare", json!({})).await);
        node.try_power(has_none, PowerVerb::Stop, false)
            .await
            .unwrap();
        let copy = copy(has_none).await.unwrap();
        assert_eq!(node.finished(&copy.operation).await.error, None);
        let copy = id(&copy.vm);
        node.try_power(copy, PowerVerb::Start, false).await.unwrap();
    });
}

#[tokio::test]
async fn a_joined_arm_node_is_chosen_only_for_supported_linux_guests() {
    use roost_backend_vz::VzLower;
    use roost_caps::{CpuFacts, HostFacts};
    use roost_fleet_core::{Candidate, decide, requirements};
    use roost_lower::Lower;
    use roost_service::FleetService;
    use roost_spec::CompleteSpec;
    use roost_types::Arch;

    let world = World::new();
    let (home, fleet) = world.boot_in_fleet().await;
    let arm = fleet.add_node_with_arch("studio", 10, Arch::Aarch64);
    let roster = fleet.roster();
    let advert = home.admission.advert().await.unwrap();
    let mut x86 = advert.peek_unverified().unwrap().facts().unwrap();
    x86.offers[0].arch = Arch::X86_64;
    x86.host_arch = Some(Arch::X86_64);
    let host = HostFacts {
        arch: Arch::Aarch64,
        kernel: "Darwin".into(),
        kvm: false,
        virtual_machine: None,
        nesting: false,
        weighs_cpus: false,
        cpu: CpuFacts {
            vendor: "Apple".into(),
            name: "Apple Silicon".into(),
            features: Default::default(),
            threads: 8,
        },
        memory: MiB(8192),
    };
    let probe = br#"{"minMemoryMiB":4,"maxVcpus":64,"maxMemoryMiB":524288,"minVcpus":1}"#;
    let facts = VzLower::interpret(&host, probe).unwrap();
    let mut mac = x86.clone();
    mac.host_arch = Some(host.arch);
    mac.host_os = Some("macos".into());
    mac.offers = vec![VzLower::declared(&facts).offer(&facts)];
    let candidates = [(roster.home(), x86), (arm, mac)].map(|(node, facts)| Candidate {
        node,
        facts: Ok(facts),
        rtt: None,
        recent_failures: 0,
    });
    let chosen = |spec| {
        let spec = CompleteSpec::built_in(serde_json::from_value(spec).unwrap());
        let needs = requirements(&spec, &Default::default());
        decide(&needs, &spec.placement, &candidates, &roster)
            .chosen
            .into_iter()
            .map(|n| n.node)
            .collect::<Vec<_>>()
    };
    let mut linux = json!({
        "firmware": { "kind": "linux" },
        "disks": { "root": { "source": "blank", "size": 1 } },
        "nics": { "lan": { "reach": "all" } },
        "runStrategy": "manual"
    });
    assert_eq!(chosen(json!({})), [roster.home()]);
    assert_eq!(chosen(linux.clone()), [arm]);
    linux["arch"] = "x86_64".into();
    assert!(chosen(linux.clone()).is_empty());
    linux["arch"] = "aarch64".into();
    linux["nics"]["lan"]["reach"] = "internet".into();
    assert!(chosen(linux).is_empty());
}

#[tokio::test]
async fn a_vm_with_a_disabled_backend_can_be_unprotected_but_never_reassigned() {
    let world = World::new();
    world.host.has_autostart();
    let node = world.boot().await;
    let vm = id(&node
        .create(
            "web",
            json!({
                "protected": true, "autostart": {"enabled": true, "order": 1}
            }),
        )
        .await);
    node.try_power(vm, PowerVerb::Stop, false).await.unwrap();
    node.rewrite(vm, |row| {
        row["definition"]["abi"]["backend"] = json!("absent")
    })
    .await;
    let before = node.definition(vm).await;
    let options = WriteOptions::default;
    node.patch(vm, json!({"autostart":null,"protected":false}), options())
        .await
        .unwrap();
    assert!(!world.host.starts_with_host(vm));
    let after = node.definition(vm).await;
    for field in ["has", "abi", "identity", "launch"] {
        assert_eq!(before[field], after[field], "{field}");
    }
    let restart = node.try_power(vm, PowerVerb::Start, false).await;
    is_unsupported(&restart.unwrap_err(), "absent");
    for change in [
        json!({"autostart":{"enabled":true}}),
        json!({"memory":{"mib": 3040}}),
    ] {
        let refused = node.patch(vm, change, options()).await.unwrap_err();
        is_unsupported(&refused, "absent");
    }
    node.try_delete(vm, false).await.unwrap();
}
