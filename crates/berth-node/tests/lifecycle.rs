//! What happens to a VM between its create and its end.
#![allow(clippy::unwrap_used)]

mod common;

use std::net::{Ipv4Addr, TcpListener};

use berth_api::{LocateRequest, OpState, PatchVm, ProblemCode, PutVm, StopReason};
use berth_auth::{Principal, Target, VmClassTag, WorkloadId};
use berth_fleet_core::ReserveReply;
use berth_privd_proto::{CoreRequest, HostRequest, RenderedLaunch, UnitVerb};
use berth_service::{DeleteOptions, PowerOptions, PowerVerb, StreamRequest, WriteOptions};
use berth_spec::{VmPhase, VmSpec};
use berth_types::{Labels, VmId, VmRef};
use serde_json::{Value, json};

use common::{Node, World, create, id, name};

impl Node {
    async fn delete(&self, vm: VmId) {
        let permit = self.on("vm.delete", vm).await;
        let operation = self.vms.delete(&permit, DeleteOptions::default()).await;
        let operation = self.finished(&operation.unwrap()).await;
        assert_eq!(operation.error, None);
    }

    /// Whether nobody holds the host port, going by what the node promises.
    async fn is_free(&self, port: u16) -> bool {
        let body = create("probe", json!({ "nics": forward(json!(port)) }));
        let vm = self.new_id();
        match self.reserve(vm, &body).await.unwrap() {
            ReserveReply::Reserved(_) => true,
            ReserveReply::Refuse(_) => false,
            reply => panic!("{reply:?}"),
        }
    }
}

fn forward(port: Value) -> Value {
    json!({ "lan": { "forwards": { "ssh": { "guestPort": 22, "hostPort": port } } } })
}

fn launches(world: &World) -> Vec<RenderedLaunch> {
    let requests = world.host.fake.requests().into_iter();
    let launches = requests.filter_map(|request| match request {
        HostRequest::Core(CoreRequest::Apply { launch, .. }) => Some(*launch),
        _ => None,
    });
    launches.collect()
}

#[tokio::test]
async fn deleting_a_vm_spares_the_volumes_of_others() {
    let world = World::new();
    let node = world.boot().await;
    let photos = world.storage.add_volume("photos", 1).await;
    let spec = json!({ "disks": { "photos": { "source": { "volume": "photos" } } } });
    let vm = id(&node.create("web", spec.clone()).await);
    let early = id(&node.create("early", json!({})).await);
    let unreachable = || world.workload.unreachable.lock().unwrap();
    unreachable().insert(early);
    node.delete(early).await;
    node.delete(vm).await;
    let left = world.leftovers();
    let photos = photos.to_string();
    assert!(
        !left.is_empty() && left.iter().all(|path| path.contains(&photos)),
        "{left:?}"
    );
    // It can be used again.
    node.create("other", spec).await;
    node.eventually("the grants know that the VM is gone", async || {
        (*world.workload.released.lock().unwrap() == [vm]).then_some(())
    })
    .await;
    unreachable().clear();
    node.eventually("the grants know about the other one", async || {
        (*world.workload.released.lock().unwrap() == [vm, early]).then_some(())
    })
    .await;
}

#[tokio::test]
async fn a_vm_is_stopped_with_the_time_that_it_was_promised() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node
        .create("web", json!({ "stop": { "gracefulTimeoutSeconds": 7 } }))
        .await);
    let stopped = node.power(vm, PowerVerb::Stop).await;
    assert_eq!(
        stopped.status.last_stop.unwrap().reason,
        StopReason::Requested
    );
    node.power(vm, PowerVerb::Stop).await;
    let requests = world.host.fake.requests();
    let graceful = requests.iter().find_map(|request| match request {
        HostRequest::Core(CoreRequest::Unit {
            verb: UnitVerb::Stop { graceful },
            ..
        }) => Some(graceful.0),
        _ => None,
    });
    assert_eq!(graceful, Some(7_000));
    let problem = {
        let permit = node.on("vm.reset", vm).await;
        let reset = node
            .vms
            .power(&permit, PowerVerb::Reset, PowerOptions::default());
        reset.await.unwrap_err()
    };
    assert_eq!(problem.code, ProblemCode::Conflict);
}

#[tokio::test]
async fn a_halted_vm_stays_down() {
    let world = World::new();
    let node = world.boot().await;
    let vm = node.create("web", json!({ "runStrategy": "halted" })).await;
    assert_eq!(vm.status.phase, VmPhase::Stopped);
    let permit = node.on("vm.start", id(&vm)).await;
    let start = node
        .vms
        .power(&permit, PowerVerb::Start, PowerOptions::default());
    assert_eq!(start.await.unwrap_err().code, ProblemCode::Conflict);
}

#[tokio::test]
async fn an_operation_locks_its_vm() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({ "runStrategy": "manual" })).await);
    world.host.cut(Some(common::Cut {
        calls_before: 0,
        works: false,
    }));
    let permit = node.on("vm.start", vm).await;
    let options = PowerOptions::default();
    let start = node
        .vms
        .power(&permit, PowerVerb::Start, options)
        .await
        .unwrap();
    let again = node
        .vms
        .power(&permit, PowerVerb::Start, options)
        .await
        .unwrap();
    assert_eq!(again.id, start.id, "the same thing is under way");
    let locked = node.vm(vm).await.status.lock.unwrap();
    assert_eq!(
        (locked.operation, locked.reason.as_str()),
        (start.id, "start")
    );
    let permit = node.on("vm.stop", vm).await;
    let stop = node.vms.power(&permit, PowerVerb::Stop, options).await;
    assert_eq!(stop.unwrap_err().code, ProblemCode::Locked);
    let permit = node.on("vm.unlock", vm).await;
    let unlock = node.vms.unlock(&permit).await;
    assert_eq!(
        unlock.unwrap_err().code,
        ProblemCode::Locked,
        "it still runs"
    );
    let all = node.vms.operations(&node.admin()).await.unwrap();
    let running = all
        .iter()
        .find(|operation| operation.id == start.id)
        .unwrap();
    assert_eq!(running.state, OpState::Running);
}

#[tokio::test]
async fn an_operation_says_which_steps_it_took() {
    let world = World::new();
    let node = world.boot().await;
    let created = node.begin(node.new_id(), create("web", json!({}))).await;
    let operation = node.finished(&created.operation).await;
    let steps: Vec<_> = operation
        .steps
        .iter()
        .map(|step| step.name.as_str())
        .collect();
    assert_eq!(steps, ["image", "volumes", "apply", "start", "bringup"]);
    assert!(
        operation
            .steps
            .iter()
            .all(|step| step.state == OpState::Succeeded)
    );
}

#[tokio::test]
async fn a_permit_reaches_only_its_own_vm_and_operation() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    let other = id(&node.create("other", json!({})).await);
    let read = node.on("vm.get", vm).await;
    let refused = node.vms.delete(&read, DeleteOptions::default()).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::Forbidden);

    let target = node.vms.target(&VmRef::Id(vm), &name("default")).await;
    let target = target.unwrap();
    let guest = Principal::Workload(WorkloadId {
        vm,
        incarnation: target.incarnation.unwrap(),
        node: node.me(),
        project: name("default"),
        chain: target.chain.unwrap(),
    });
    let itself = Target::workload(vm, node.me(), target.incarnation, VmClassTag::Sandbox);
    let roster = node.deps.late.fleet().unwrap().roster();
    let context = roster.auth(node.me(), node.deps.clock.now());
    let permit = node.permit_for(&context, &guest, "self.delete", &itself, None);
    let operation = node
        .vms
        .delete(&permit, DeleteOptions::default())
        .await
        .unwrap();
    assert_eq!(operation.vm, Some(vm));
    node.finished(&operation).await;
    assert_eq!(node.vm(other).await.status.phase, VmPhase::Running);
}

#[tokio::test]
async fn a_start_that_fails_gives_no_port_away() {
    let world = World::new();
    let node = world.boot().await;
    let fixed = {
        let anyone = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        anyone.local_addr().unwrap().port()
    };
    let spec = json!({
        "runStrategy": "manual",
        "nics": { "lan": { "forwards": {
            "any": { "guestPort": 22 },
            "fixed": { "guestPort": 80, "hostPort": fixed },
        } } },
    });
    let vm = node.create("web", spec).await;
    let before = vm.status.forwards.clone();
    let strangers = [
        node.occupy(before[0].host).await,
        node.occupy(before[1].host).await,
    ];
    let permit = node.on("vm.start", id(&vm)).await;
    let start = async || {
        let options = PowerOptions::default();
        node.vms.power(&permit, PowerVerb::Start, options).await
    };
    assert_eq!(start().await.unwrap_err().code, ProblemCode::Conflict);
    drop(strangers);

    for port in &before {
        assert!(!node.is_free(port.host.port()).await, "{port:?}");
    }
    // Another test may still hold one of them for a moment.
    let started = node
        .eventually("nobody holds the ports", async || match start().await {
            Err(problem) if problem.code == ProblemCode::Conflict => None,
            started => Some(started.unwrap()),
        })
        .await;
    assert_eq!(node.finished(&started).await.error, None);
    assert_eq!(node.vm(id(&vm)).await.status.forwards, before);
}

#[tokio::test]
async fn every_call_needs_the_permit_for_it() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    let read = node.on("vm.get", vm).await;
    let start = node.on("vm.start", vm).await;
    let vms = &node.vms;
    let write = WriteOptions::default;
    let mut refused = vec![
        ("get", vms.get(&start).await.err()),
        ("operation", vms.operation(&read).await.err()),
        ("unlock", vms.unlock(&read).await.err()),
        (
            "clone",
            vms.clone_vm(&read, node.a_clone("copy")).await.err(),
        ),
        (
            "delete",
            vms.delete(&read, DeleteOptions::default()).await.err(),
        ),
    ];
    let put = PutVm {
        labels: Labels::default(),
        spec: VmSpec::default(),
    };
    refused.push(("put", vms.put(&read, put, write()).await.err()));
    let patch = PatchVm {
        labels: None,
        spec: None,
    };
    refused.push(("patch", vms.patch(&read, patch, write()).await.err()));
    for verb in [
        PowerVerb::Start,
        PowerVerb::Stop,
        PowerVerb::Restart,
        PowerVerb::Reset,
    ] {
        let power = vms.power(&read, verb, PowerOptions::default()).await;
        refused.push((verb.op(), power.err()));
    }
    for request in [
        StreamRequest::Console { replay_bytes: 0 },
        StreamRequest::Connect { port: 22 },
    ] {
        let op = request.op();
        refused.push((op, vms.stream(&read, request).await.err()));
    }
    let locate = LocateRequest {
        vm: VmRef::Id(vm),
        project: name("default"),
    };
    refused.push(("held", vms.held(&read, locate).await.err()));
    for (call, problem) in refused {
        let code = problem.map(|problem| problem.code);
        assert_eq!(code, Some(ProblemCode::Forbidden), "{call}");
    }
}

#[tokio::test]
async fn an_update_of_berth_reaches_a_vm_at_its_next_restart() {
    let world = World::new();
    let old = world.boot().await;
    let before = old.create("web", json!({})).await;
    let vm = id(&before);
    world.host.update();
    let node = world.boot().await;
    let started = node.power(vm, PowerVerb::Start).await;
    assert_eq!(started.status.incarnation, before.status.incarnation);
    let after = node.power(vm, PowerVerb::Restart).await;
    assert_eq!(after.status.phase, VmPhase::Running);
    assert_eq!(after.metadata.generation, before.metadata.generation);
    let launches = launches(&world);
    let [first, second] = &launches[..] else {
        panic!("{launches:?}");
    };
    assert_ne!(first.runtime, second.runtime);
    assert_eq!(first.vmm, second.vmm, "the guest sees the same hardware");
}

#[tokio::test]
async fn a_create_is_remembered_for_as_long_as_its_vm() {
    let world = World::new();
    let node = world.boot().await;
    let body = create("web", json!({}));
    let vm = node.new_id();
    let created = node.begin(vm, body.clone()).await;
    node.finished(&created.operation).await;
    let old = node.power(vm, PowerVerb::Restart).await;
    let all = async || node.vms.operations(&node.admin()).await.unwrap();
    let restart = all().await.into_iter().max_by_key(|operation| operation.id);
    node.repeat(restart.unwrap().id, 600, |_| {}).await;
    node.power(id(&old), PowerVerb::Restart).await;
    assert!(all().await.len() < 600, "finished ones are forgotten");

    let again = node.reserve(vm, &body).await.unwrap();
    assert!(matches!(again, ReserveReply::Existing(_)), "{again:?}");
    let again = node.admission.created(vm).await.unwrap();
    assert_eq!(again.operation.id, created.operation.id);
}
