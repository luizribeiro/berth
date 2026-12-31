//! What the node and the proxy of a VM tell each other.
#![allow(clippy::unwrap_used)]

mod common;

use std::{sync::Arc, time::Duration};

use roost_api::{
    AgentState, Condition, GuestKeys, NodeSettings, OpState, Problem, ProblemCode, StopReason,
    StreamChannel,
};
use roost_host::HostEffects;
use roost_hostfx::{UnitKind, UnitManager as _};
use roost_privd_proto::{
    ActiveState, CoreRequest, HostRefusal, HostRequest, RefusalKind, UnitVerb,
};
use roost_service::{Growth, PowerOptions, PowerVerb, StreamFrame, StreamRequest, WriteOptions};
use roost_spec::VmPhase;
use roost_types::{DeviceSlot, GiB, Incarnation, Millis, NicReport, VmId};
use roost_vmm_proto::{
    Ack, AgentCommand, AgentEvent, AgentRefusal, BackendError, CloseReason, ExecDecoder,
    FromBackend, GuestRefusal, GuestRefused, Hint, Observed, PauseReason, RunState, StopCause,
    StopMode, StreamKind, ToBackend, VmmCommand, VmmEvent, encode_exec,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};

use common::{Gate, Node, Proxy, World, id, name, roostd};

/// Answers the next command to the VMM.
async fn answer(proxy: &mut Proxy, result: Result<Ack, BackendError>) -> VmmCommand {
    let ToBackend::Cmd { id, cmd, .. } = proxy.next().await else {
        panic!("not a command");
    };
    proxy.send(&FromBackend::Ack { id, result }).await;
    cmd
}

/// A VM and its proxy, which has heard what the guest may do.
async fn linked(world: &World, node: &Node) -> (VmId, Proxy) {
    linked_as(world, node, json!({ "runStrategy": "manual" })).await
}

async fn linked_as(world: &World, node: &Node, spec: Value) -> (VmId, Proxy) {
    let vm = id(&node.create("web", spec).await);
    start(node, vm).await;
    let proxy = connected(world, vm).await;
    (vm, proxy)
}

async fn start(node: &Node, vm: VmId) {
    let permit = node.on("vm.start", vm).await;
    let options = PowerOptions::default();
    let start = node.vms.power(&permit, PowerVerb::Start, options).await;
    assert_eq!(node.finished(&start.unwrap()).await.error, None);
}

async fn connected(world: &World, vm: VmId) -> Proxy {
    let mut proxy = Proxy::serve(world, vm).await;
    let ToBackend::GuestPolicy(policy) = proxy.next().await else {
        panic!("the guest's rights come first");
    };
    assert!(policy.self_enabled);
    proxy
}

#[tokio::test]
async fn process_samples_need_their_own_permit_and_identify_the_run() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, mut proxy) = linked(&world, &node).await;
    let read = node.on("vm.get", vm).await;
    assert!(node.vms.processes(&read).await.is_err());
    let exec = node.on("vm.exec", vm).await;
    assert!(node.vms.processes(&exec).await.is_err());
    let permit = node.on("vm.processes", vm).await;
    assert!(node.vms.processes(&permit).await.is_err());
    proxy
        .tell(VmmEvent::Agent(AgentEvent::ready("1.0", "boot")))
        .await;
    let metadata = answer(&mut proxy, Ok(Ack::Done)).await;
    assert!(matches!(
        metadata,
        VmmCommand::Agent(AgentCommand::SetMetadata(_))
    ));
    let mut old = permit.target().clone();
    old.incarnation = Some(Incarnation::new(roost_types::UnixMillis(1), [1; 10]));
    let previous = node.permit("vm.processes", &old);
    assert_eq!(
        node.vms.processes(&previous).await.unwrap_err().code,
        ProblemCode::Conflict
    );
    let reply = Ack::Processes(roost_types::ProcessSnapshot {
        boot_id: "boot".into(),
        uptime_ms: 1500,
        truncated: true,
        processes: vec![roost_types::GuestProcess {
            pid: 9,
            ppid: 1,
            uid: 1000,
            name: "private-task".into(),
            start_ticks: 42,
            cpu_usec: 2000,
            rss_bytes: 4096,
        }],
    });
    let look = world.host.hold_a_look().await;
    let before = world.host.fake.requests().len();
    let (result, command) =
        tokio::join!(node.vms.processes(&permit), answer(&mut proxy, Ok(reply)));
    assert_eq!(world.host.fake.requests().len(), before);
    look.open.notify_one();
    assert_eq!(command, VmmCommand::Agent(AgentCommand::Processes));
    let result = result.unwrap();
    assert_eq!(
        Some(result.incarnation),
        node.vm(vm).await.status.incarnation
    );
    assert_eq!(result.uptime_ms, 1500);
    assert_eq!(result.boot_id, "boot");
    assert!(result.truncated);
    assert_eq!(result.processes[0].name, "private-task");
    let status = node.vms.get(&read).await.unwrap();
    assert!(
        !serde_json::to_string(&status)
            .unwrap()
            .contains("private-task")
    );
    assert!(
        !serde_json::to_string(&node.audit().await)
            .unwrap()
            .contains("private-task")
    );
}

#[tokio::test]
async fn a_guest_is_served_as_the_run_that_its_proxy_belongs_to() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, mut proxy) = linked(&world, &node).await;
    let run = node.vm(vm).await.status.incarnation.unwrap();

    let guest = FromBackend::GuestRequest { conn: 1 };
    let mut guest = proxy.offer(&world, &guest).await;
    let refused = GuestRefused::new(GuestRefusal::OverBudget, "GET", "/v1/vms?key=1", 3);
    proxy.send(&FromBackend::GuestRefused(refused)).await;
    let mut attached = node
        .eventually("the guest is served", async || {
            world.workload.attached.lock().unwrap().pop()
        })
        .await;
    assert_eq!((attached.0, attached.1), (vm, run));
    guest.write_all(b"GET").await.unwrap();
    let mut request = [0; 3];
    attached.2.read_exact(&mut request).await.unwrap();
    assert_eq!(&request, b"GET");
    let refused = node
        .eventually("the refusal is known", async || {
            world.workload.refused.lock().unwrap().pop()
        })
        .await;
    assert_eq!((refused.vm, refused.count), (vm, 3));
    assert_eq!(refused.path_prefix, "/v1/vms");

    proxy
        .tell(VmmEvent::Agent(AgentEvent::ready("1.0", "boot")))
        .await;
    let agent = node
        .eventually("the agent is there", async || {
            let agent = node.vm(vm).await.status.agent;
            (agent.state != AgentState::Absent).then_some(agent)
        })
        .await;
    assert_eq!(
        (agent.state, agent.version.as_deref()),
        (AgentState::Ready, Some("1.0"))
    );
}

/// What somebody hears who runs a command in a guest that does not answer.
async fn refused(node: &Node, vm: VmId, proxy: &mut Proxy) -> (ProblemCode, String, String) {
    let refuses = async {
        let ToBackend::Cmd { id, .. } = proxy.next().await else {
            panic!("not a command");
        };
        let result = Err(BackendError::guest_unresponsive("it does not answer"));
        proxy.send(&FromBackend::Ack { id, result }).await;
    };
    let problem = tokio::join!(runs(node, vm), refuses).0;
    (problem.code, problem.detail, problem.hint.unwrap())
}

/// Why a command cannot run.
async fn runs(node: &Node, vm: VmId) -> Problem {
    let permit = node.on("vm.exec", vm).await;
    let exec = serde_json::from_value(json!({ "argv": ["true"] })).unwrap();
    let stream = node.vms.stream(&permit, StreamRequest::Exec(exec)).await;
    stream.err().unwrap()
}

#[tokio::test]
async fn whoever_comes_before_the_proxy_comes_too_early() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    let early = runs(&node, vm).await;
    assert_eq!(early.code, ProblemCode::GuestStarting, "{early:?}");
    world.clock.pass(Millis(6 * 60_000));
    let late = runs(&node, vm).await;
    assert_eq!(late.code, ProblemCode::Unavailable, "{late:?}");
    assert_eq!(late.detail, "the VMM cannot be reached");
}

#[tokio::test]
async fn an_agent_that_nobody_told_roost_of_may_still_come() {
    let world = World::new();
    let node = world.boot().await;
    let spec = json!({ "runStrategy": "manual", "agent": { "install": "off" } });
    let (vm, mut proxy) = linked_as(&world, &node, spec).await;
    let (code, detail, _) = refused(&node, vm, &mut proxy).await;
    assert_eq!(code, ProblemCode::AgentUnavailable);
    assert!(detail.ends_with("may still be starting"), "{detail}");
    world.clock.pass(Millis(6 * 60_000));
    let (_, detail, _) = refused(&node, vm, &mut proxy).await;
    assert!(detail.ends_with("agent.install is off"), "{detail}");
}

#[tokio::test]
async fn whoever_wants_something_of_a_guest_without_an_agent_learns_why_it_fails() {
    let world = World::new();
    world.host.has_guest_agent();
    let node = world.boot().await;
    let image = format!("sha256:{}", world.storage.add_image("system", 1));
    let disks = json!({ "root": { "source": { "image": image }, "size": 1 } });
    let spec = json!({ "runStrategy": "manual", "disks": disks });
    let (vm, mut proxy) = linked_as(&world, &node, spec).await;
    let refused = async |proxy: &mut Proxy| refused(&node, vm, proxy).await;
    let (code, detail, hint) = refused(&mut proxy).await;
    assert_eq!(code, ProblemCode::GuestStarting, "{detail}");
    assert_eq!(hint, "`roost vm console web` needs no agent");
    world.clock.pass(Millis(6 * 60_000));
    let (code, detail, _) = refused(&mut proxy).await;
    assert_eq!(code, ProblemCode::AgentUnavailable);
    let expected = "no guest agent has answered in web, so roost cannot run commands in it: the \
                    guest has not taken it; it may have no cloud-init";
    assert!(detail.starts_with(expected), "{detail}");

    let is = async |state| {
        node.eventually("the node heard it", async || {
            let agent = node.vm(vm).await.status.agent;
            (agent.state == state).then_some(())
        })
        .await;
    };
    let connected = AgentEvent::connected("1.0");
    proxy.tell(VmmEvent::Agent(connected)).await;
    is(AgentState::Connected).await;
    let ToBackend::Cmd { .. } = proxy.next().await else {
        panic!("the agent does not hear the keys");
    };
    let lost = AgentEvent::lost("the agent hung up");
    proxy.tell(VmmEvent::Agent(lost)).await;
    is(AgentState::Lost).await;
    world.clock.pass(Millis(3 * 60_000));
    let (_, detail, _) = refused(&mut proxy).await;
    let expected = "the guest agent in web has not answered for 3 min: the agent hung up";
    assert_eq!(detail, expected);

    let role = "vsock".to_owned();
    let hint = Hint::SidecarExited { role, code: None };
    proxy.tell(VmmEvent::Hint(hint)).await;
    let (_, detail, hint) = refused(&mut proxy).await;
    assert!(detail.contains("broke on the host"), "{detail}");
    assert_eq!(hint, "`roost vm restart web` brings it back");
}

#[tokio::test]
async fn a_port_forward_replaces_an_agent_that_is_not_there() {
    let world = World::new();
    let node = world.boot().await;
    let forwards = json!({ "ssh": { "hostAddress": "0.0.0.0", "guestPort": 22 } });
    let spec = json!({
        "runStrategy": "manual",
        "nics": { "lan": { "forwards": forwards } },
    });
    let vm = id(&node.create("web", spec).await);
    start(&node, vm).await;
    let mut proxy = connected(&world, vm).await;
    let host = node.vm(vm).await.status.forwards[0].host;
    let guest = node.occupy(host).await;
    guest.set_nonblocking(true).unwrap();
    let guest = tokio::net::TcpListener::from_std(guest).unwrap();
    let permit = node.on("vm.connect", vm).await;
    let connect = |port| node.vms.stream(&permit, StreamRequest::Connect { port });
    let refuse = async |proxy: &mut Proxy| {
        let ToBackend::Cmd { id, .. } = proxy.next().await else {
            panic!("not a command");
        };
        let result = Err(BackendError::guest_unresponsive("it does not answer"));
        proxy.send(&FromBackend::Ack { id, result }).await;
    };

    // The port is somebody else's while the network of the VM is down.
    let (stream, ()) = tokio::join!(connect(22), refuse(&mut proxy));
    let refused = stream.err().unwrap();
    assert_eq!(refused.code, ProblemCode::AgentUnavailable);
    let hint = refused.hint.unwrap();
    assert!(hint.contains("`roost vm ssh web`"), "{hint}");
    let accepted = tokio::time::timeout(Duration::from_millis(50), guest.accept());
    assert!(accepted.await.is_err());

    let net = UnitKind::Net.name(world.host.fake.paths(), &vm);
    world.host.fake.executor().units().start(&net).unwrap();
    let mut stream = connect(22).await.unwrap();
    assert_eq!(stream.forward, Some(host));
    let (mut inside, _) = guest.accept().await.unwrap();
    inside.write_all(b"SSH-2.0").await.unwrap();
    assert_eq!(&stream.output.recv().await.unwrap().data[..], b"SSH-2.0");
    let (stream, ()) = tokio::join!(connect(80), refuse(&mut proxy));
    assert_eq!(stream.err().unwrap().code, ProblemCode::AgentUnavailable);

    // The agent knows whether somebody listens in the guest, so it is asked first.
    let ready = AgentEvent::ready("1.0", "boot");
    proxy.tell(VmmEvent::Agent(ready)).await;
    let ToBackend::Cmd { .. } = proxy.next().await else {
        panic!("the agent does not hear the keys");
    };
    let (stream, ()) = tokio::join!(connect(22), refuse(&mut proxy));
    assert_eq!(stream.unwrap().forward, Some(host));
}

fn user_paused() -> RunState {
    RunState::Paused {
        reason: PauseReason::User,
    }
}

async fn report_state(proxy: &mut Proxy, run: Incarnation, state: RunState) {
    proxy
        .tell(VmmEvent::Observed(Observed::new(state, run)))
        .await;
}

async fn probe(proxy: &mut Proxy, run: Incarnation, state: RunState) {
    let ToBackend::Cmd { id, cmd, .. } = proxy.next().await else {
        panic!("not a command");
    };
    assert_eq!(cmd, VmmCommand::Probe);
    report_state(proxy, run, state).await;
    proxy
        .send(&FromBackend::Ack {
            id,
            result: Ok(Ack::Done),
        })
        .await;
}

async fn request_pause(node: &Node, vm: VmId, paused: bool) -> roost_api::Operation {
    let permit = node
        .on(if paused { "vm.pause" } else { "vm.resume" }, vm)
        .await;
    node.eventually("the node heard from the proxy", async || {
        match node.vms.set_paused(&permit, paused).await {
            Err(problem) if problem.code == ProblemCode::Unavailable => None,
            other => Some(other.unwrap()),
        }
    })
    .await
}

#[test]
fn user_pause_survives_reattachment_without_changing_desired_power() {
    let world = World::new();
    let (vm, run, power) = roostd(async {
        let node = world.boot().await;
        let (vm, mut proxy) = linked(&world, &node).await;
        let status = node.vm(vm).await.status;
        let run = status.incarnation.unwrap();
        report_state(&mut proxy, run, RunState::Running).await;
        let wrong = node.on("vm.reset", vm).await;
        assert_eq!(
            node.vms.set_paused(&wrong, true).await.unwrap_err().code,
            ProblemCode::Forbidden
        );
        let operation = request_pause(&node, vm, true).await;
        assert_eq!(operation.kind, roost_api::OpKind::Pause);
        probe(&mut proxy, run, RunState::Running).await;
        assert_eq!(
            answer(&mut proxy, Ok(Ack::Done)).await,
            VmmCommand::SetPaused {
                incarnation: run,
                paused: true
            }
        );
        probe(&mut proxy, run, user_paused()).await;
        assert_eq!(node.finished(&operation).await.error, None);
        let paused = node.settled(vm, VmPhase::Paused).await.status;
        assert_eq!(paused.incarnation, Some(run));
        assert_eq!(paused.desired_power, status.desired_power);
        assert!(
            paused
                .conditions
                .iter()
                .any(|why| why.kind == "paused" && why.message.contains("roost vm resume"))
        );
        let permit = node.on("vm.connect", vm).await;
        let connect = node
            .vms
            .stream(&permit, StreamRequest::Connect { port: 22 })
            .await
            .err()
            .unwrap();
        for problem in [connect, runs(&node, vm).await] {
            assert_eq!(problem.code, ProblemCode::Conflict);
            assert!(problem.detail.contains("roost vm resume"), "{problem}");
        }
        for verb in [PowerVerb::Stop, PowerVerb::Restart] {
            let permit = node.on(verb.op(), vm).await;
            let problem = node
                .vms
                .power(&permit, verb, PowerOptions::default())
                .await
                .unwrap_err();
            assert!(problem.detail.contains("roost vm resume"), "{problem}");
        }
        (vm, run, status.desired_power)
    });
    roostd(async {
        let node = world.boot().await;
        let mut proxy = connected(&world, vm).await;
        report_state(&mut proxy, run, user_paused()).await;
        node.settled(vm, VmPhase::Paused).await;
        let operation = request_pause(&node, vm, false).await;
        assert_eq!(operation.kind, roost_api::OpKind::Resume);
        probe(&mut proxy, run, user_paused()).await;
        assert_eq!(
            answer(&mut proxy, Ok(Ack::Done)).await,
            VmmCommand::SetPaused {
                incarnation: run,
                paused: false
            }
        );
        probe(&mut proxy, run, RunState::Running).await;
        assert_eq!(node.finished(&operation).await.error, None);
        let status = node.settled(vm, VmPhase::Running).await.status;
        assert_eq!(status.incarnation, Some(run));
        assert_eq!(status.desired_power, power);
        assert!(status.conditions.iter().all(|why| why.kind != "paused"));
        let permit = node.on("vm.resume", vm).await;
        assert_eq!(
            node.vms.set_paused(&permit, false).await.unwrap_err().code,
            ProblemCode::Conflict
        );
    });
}

#[tokio::test]
async fn a_user_cannot_turn_a_guest_suspend_or_fault_into_a_manual_pause() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, mut proxy) = linked(&world, &node).await;
    let run = node.vm(vm).await.status.incarnation.unwrap();
    for (reason, why) in [
        (PauseReason::GuestSuspended, "suspended"),
        (PauseReason::Watchdog, "watchdog"),
        (PauseReason::NeedsReset, "the VM failed"),
        (PauseReason::Unknown, "cause of this pause"),
        (PauseReason::IoError("disk-data".parse().unwrap()), "disk"),
    ] {
        report_state(&mut proxy, run, RunState::Paused { reason }).await;
        node.eventually(why, async || {
            let status = node.vm(vm).await.status;
            status
                .conditions
                .iter()
                .any(|condition| condition.message.contains(why))
                .then_some(())
        })
        .await;
        for verb in [PowerVerb::Stop, PowerVerb::Restart] {
            let permit = node.on(verb.op(), vm).await;
            let problem = node
                .vms
                .power(&permit, verb, PowerOptions::default())
                .await
                .unwrap_err();
            assert_eq!(problem.code, ProblemCode::Conflict);
            assert!(problem.detail.contains(why), "{problem}");
            assert!(!problem.detail.contains("resume"), "{problem}");
            assert!(problem.hint.unwrap().contains("stop --force"));
        }
        let delete = node.on("vm.delete", vm).await;
        let problem = node
            .vms
            .delete(&delete, roost_service::DeleteOptions::default())
            .await
            .unwrap_err();
        assert_eq!(problem.code, ProblemCode::Conflict);
        assert!(problem.detail.contains(why), "{problem}");
        for (op, paused) in [("vm.pause", true), ("vm.resume", false)] {
            let permit = node.on(op, vm).await;
            let problem = node.vms.set_paused(&permit, paused).await.unwrap_err();
            assert_eq!(problem.code, ProblemCode::Conflict);
        }
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(50), proxy.next())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn control_loss_invalidates_a_user_pause_until_the_same_run_is_observed() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, mut proxy) = linked(&world, &node).await;
    let run = node.vm(vm).await.status.incarnation.unwrap();
    report_state(&mut proxy, run, user_paused()).await;
    node.settled(vm, VmPhase::Paused).await;
    for event in [
        VmmEvent::State(RunState::Unknown),
        VmmEvent::Observed(Observed::new(RunState::Unknown, run)),
    ] {
        proxy.tell(event).await;
        node.settled(vm, VmPhase::Unknown).await;
        for verb in [PowerVerb::Stop, PowerVerb::Restart] {
            let permit = node.on(verb.op(), vm).await;
            let problem = node
                .vms
                .power(&permit, verb, PowerOptions::default())
                .await
                .unwrap_err();
            assert_eq!(problem.code, ProblemCode::Unavailable);
        }
        report_state(&mut proxy, run, RunState::Running).await;
        node.settled(vm, VmPhase::Running).await;
    }
    report_state(&mut proxy, run, user_paused()).await;
    node.settled(vm, VmPhase::Paused).await;
    proxy
        .tell(VmmEvent::ControlLost {
            reason: CloseReason::PeerClosed,
        })
        .await;
    proxy.tell(VmmEvent::State(user_paused())).await;
    report_state(
        &mut proxy,
        Incarnation::new(roost_types::UnixMillis(0), [0; 10]),
        user_paused(),
    )
    .await;
    node.settled(vm, VmPhase::Unknown).await;
    for (op, paused) in [("vm.pause", true), ("vm.resume", false)] {
        let permit = node.on(op, vm).await;
        assert_eq!(
            node.vms.set_paused(&permit, paused).await.unwrap_err().code,
            ProblemCode::Unavailable
        );
    }
    report_state(&mut proxy, run, user_paused()).await;
    node.settled(vm, VmPhase::Paused).await;
    drop(proxy);
    node.settled(vm, VmPhase::Unknown).await;
    let permit = node.on("vm.resume", vm).await;
    assert_eq!(
        node.vms.set_paused(&permit, false).await.unwrap_err().code,
        ProblemCode::Unavailable
    );
}

#[tokio::test]
async fn a_pause_is_not_complete_until_the_proxy_confirms_the_new_state() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, mut proxy) = linked(&world, &node).await;
    let run = node.vm(vm).await.status.incarnation.unwrap();
    report_state(&mut proxy, run, RunState::Running).await;
    let operation = request_pause(&node, vm, true).await;
    probe(&mut proxy, run, RunState::Running).await;
    assert_eq!(
        answer(&mut proxy, Ok(Ack::Done)).await,
        VmmCommand::SetPaused {
            incarnation: run,
            paused: true
        }
    );
    probe(&mut proxy, run, RunState::Running).await;
    let failed = node.finished(&operation).await;
    assert_eq!(failed.state, OpState::Failed);
    node.settled(vm, VmPhase::Running).await;
    let during = request_pause(&node, vm, true).await;
    probe(
        &mut proxy,
        run,
        RunState::Paused {
            reason: PauseReason::GuestSuspended,
        },
    )
    .await;
    assert_eq!(node.finished(&during).await.state, OpState::Failed);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), proxy.next())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn only_the_live_proxy_can_offer_a_pause() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({"runStrategy":"manual"})).await);
    let permit = node.on("vm.pause", vm).await;
    assert_eq!(
        node.vms.set_paused(&permit, true).await.unwrap_err().code,
        ProblemCode::Conflict
    );
    start(&node, vm).await;
    let mut proxy = Proxy::with_caps(&world, vm, roost_caps::CapSet::new()).await;
    assert!(matches!(proxy.next().await, ToBackend::GuestPolicy(_)));
    let run = node.vm(vm).await.status.incarnation.unwrap();
    report_state(&mut proxy, run, user_paused()).await;
    node.settled(vm, VmPhase::Paused).await;
    for (op, paused) in [("vm.pause", true), ("vm.resume", false)] {
        let permit = node.on(op, vm).await;
        assert_eq!(
            node.vms.set_paused(&permit, paused).await.unwrap_err().code,
            ProblemCode::Unsupported
        );
    }
}

#[tokio::test]
async fn a_guest_that_waits_for_space_goes_on_by_itself() {
    let world = World::new();
    let node = world.boot().await;
    let spec = json!({
        "runStrategy": "manual",
        "disks": { "data": { "source": "blank", "size": 1 } },
    });
    let (vm, mut proxy) = linked_as(&world, &node, spec).await;
    let slot: DeviceSlot = "disk-data".parse().unwrap();
    let paused = VmmEvent::State(RunState::Paused {
        reason: PauseReason::IoError(slot.clone()),
    });
    let failed = |no_space| {
        let slot = slot.clone();
        VmmEvent::Hint(Hint::BlockIoError { slot, no_space })
    };
    let says = async |text: &str| {
        node.eventually(text, async || {
            let status = node.vm(vm).await.status;
            let mut conditions = status.conditions.iter();
            let said = conditions.any(|it| it.message.contains(text) && !it.ok);
            (status.phase == VmPhase::Paused && said).then_some(())
        })
        .await;
    };
    proxy.tell(failed(true)).await;
    proxy.tell(paused.clone()).await;
    says("no space left in the pool default for the disk data").await;
    let permit = node.on("vm.connect", vm).await;
    let problem = node
        .vms
        .stream(&permit, StreamRequest::Connect { port: 22 })
        .await
        .err()
        .unwrap();
    assert_eq!(problem.code, ProblemCode::Conflict);
    assert!(problem.detail.contains("disk error"));
    assert!(!problem.detail.contains("default"));
    assert!(!problem.detail.contains("data"));
    // The node looks at its VMs every 2 s.
    tokio::time::sleep(Duration::from_secs(3)).await;
    world.clock.pass(Millis(30_000));
    let ToBackend::Cmd { id, cmd, .. } = proxy.next().await else {
        panic!("not a command");
    };
    let incarnation = node.vm(vm).await.status.incarnation.unwrap();
    assert_eq!(
        cmd,
        VmmCommand::RetryDisk {
            incarnation,
            disk: slot.clone(),
        }
    );
    let result = Ok(Ack::Done);
    proxy.send(&FromBackend::Ack { id, result }).await;
    proxy.tell(VmmEvent::State(RunState::Running)).await;
    node.eventually("the guest runs", async || {
        let status = node.vm(vm).await.status;
        (status.phase == VmPhase::Running && status.conditions.is_empty()).then_some(())
    })
    .await;

    // Only a person can tell what is wrong with a disk that fails otherwise.
    proxy.tell(failed(false)).await;
    proxy.tell(paused).await;
    says("cannot read or write the disk data").await;
    for _ in 0..2 {
        world.clock.pass(Millis(30_000));
        let command = tokio::time::timeout(Duration::from_secs(3), proxy.next());
        assert!(command.await.is_err());
    }
}

#[tokio::test]
async fn a_vm_says_which_addresses_its_card_has() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, mut proxy) = linked_as(&world, &node, json!({ "nics": { "lan": {} } })).await;
    let shows = async |state: AgentState, all: &[&str]| {
        let shows = async || {
            let status = node.vm(vm).await.status;
            let is_new = status.agent.state == state && status.agent.addresses == all;
            is_new.then_some(status.nics)
        };
        let cards = node.eventually("the node heard it", shows).await;
        let [card] = cards.try_into().unwrap();
        assert_eq!(card.name, common::name("lan"));
        (card.mac, card.addresses)
    };
    let (mac, addresses) = shows(AgentState::Absent, &[]).await;
    assert_eq!(addresses, None);

    let tell = async |proxy: &mut Proxy, addresses: &[&str]| {
        let mut report = common::report("debian");
        let addresses: Vec<_> = addresses.iter().map(|text| (*text).to_owned()).collect();
        // The guest made the second one itself, of the first.
        report.nics.push(NicReport {
            mac,
            addresses,
            ..report.nics[0].clone()
        });
        let report = AgentEvent::report(report);
        proxy.tell(VmmEvent::Agent(report)).await;
    };
    tell(&mut proxy, &[]).await;
    let (_, addresses) = shows(AgentState::Connected, &["10.0.2.15"]).await;
    assert_eq!(addresses, None, "it may still get some");
    let ready = AgentEvent::ready("1.0", "boot");
    proxy.tell(VmmEvent::Agent(ready)).await;
    let (_, addresses) = shows(AgentState::Ready, &["10.0.2.15"]).await;
    assert_eq!(addresses, Some(Vec::new()));

    tell(&mut proxy, &["10.0.2.15", "2001:db8::1"]).await;
    let all = ["10.0.2.15", "2001:db8::1"];
    let (_, addresses) = shows(AgentState::Ready, &all).await;
    assert_eq!(addresses, Some(all.map(str::to_owned).to_vec()));

    let change = json!({ "nics": { "lan": null, "eth0": {} } });
    let changed = node.patch(vm, change, WriteOptions::default()).await;
    assert!(!changed.unwrap().object.status.pending_restart.is_empty());
    let (still, addresses) = shows(AgentState::Ready, &all).await;
    assert_eq!(still, mac, "the guest has not seen the new one");
    assert_eq!(addresses, Some(all.map(str::to_owned).to_vec()));

    let lost = AgentEvent::lost("it hung up");
    proxy.tell(VmmEvent::Agent(lost)).await;
    let (_, addresses) = shows(AgentState::Lost, &[]).await;
    assert_eq!(addresses, None);
}

#[tokio::test]
async fn an_agent_that_is_lost_leaves_the_reason_and_no_addresses() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, mut proxy) = linked(&world, &node).await;
    let mut agent = async |event, state| {
        proxy.tell(VmmEvent::Agent(event)).await;
        node.eventually("the node heard it", async || {
            let agent = node.vm(vm).await.status.agent;
            (agent.state == state).then_some(agent)
        })
        .await
    };
    let starts = agent(AgentEvent::connected("1.0"), AgentState::Connected).await;
    assert_eq!(starts.version.as_deref(), Some("1.0"));
    let report = common::report("debian");
    let report = agent(AgentEvent::report(report), AgentState::Connected).await;
    assert_eq!((report.since, report.reason), (starts.since, None));
    let ready = agent(AgentEvent::ready("1.0", "boot"), AgentState::Ready).await;
    assert_eq!(ready.addresses, ["10.0.2.15"]);
    assert_eq!(ready.user, Some("debian".parse().unwrap()));

    world.clock.pass(Millis(1_000));
    let lost = agent(AgentEvent::lost("it hung up"), AgentState::Lost).await;
    assert_eq!(lost.reason.as_deref(), Some("it hung up"));
    assert_eq!(lost.addresses, Vec::<String>::new());
    assert!(lost.since > ready.since, "{lost:?}");
    let back = agent(AgentEvent::connected("1.1"), AgentState::Connected).await;
    assert_eq!((back.reason, back.version.as_deref()), (None, Some("1.1")));
}

#[tokio::test]
async fn the_first_connection_delivers_keys_added_while_the_guest_was_starting() {
    let world = World::new();
    world.host.has_guest_agent();
    let node = world.boot().await;
    let image = format!("sha256:{}", world.storage.add_image("system", 1));
    let keys = ["ssh-ed25519 AAAA me", "ssh-ed25519 AAAABBBB eva"];
    let spec = json!({
        "runStrategy": "manual",
        "disks": { "root": { "source": { "image": image }, "size": 1 } },
        "cloudInit": { "user": "me", "sshAuthorizedKeys": [keys[0]] },
    });
    let (vm, mut proxy) = linked_as(&world, &node, spec).await;
    let change = json!({ "cloudInit": { "sshAuthorizedKeys": keys } });
    let changed = node
        .patch(vm, change, WriteOptions::default())
        .await
        .unwrap();
    assert_eq!(changed.object.status.agent.state, AgentState::Starting);

    for (event, state) in [
        (AgentEvent::connected("1.0"), AgentState::Connected),
        (AgentEvent::ready("1.0", "boot"), AgentState::Ready),
    ] {
        proxy.tell(VmmEvent::Agent(event)).await;
        let command = answer(&mut proxy, Ok(Ack::Done)).await;
        let VmmCommand::Agent(AgentCommand::SetMetadata(metadata)) = command else {
            panic!("{command:?}");
        };
        assert_eq!(metadata.ssh_authorized_keys, keys);
        assert_eq!(node.vm(vm).await.status.agent.state, state);
    }
}

#[tokio::test]
async fn a_guest_hears_at_once_who_may_log_in() {
    let world = World::new();
    let node = world.boot().await;
    let with_key = |key: &str| {
        json!({
            "runStrategy": "manual",
            "cloudInit": { "user": "alice", "sshAuthorizedKeys": [key] },
        })
    };
    let vm = id(&node.create("web", with_key("ssh-ed25519 AAAA old")).await);
    let ready = async |proxy: &mut Proxy| {
        let ready = AgentEvent::ready("1.0", "boot");
        proxy.tell(VmmEvent::Agent(ready)).await;
    };
    let heard = async |proxy: &mut Proxy| {
        let ToBackend::Cmd { id, cmd, .. } = proxy.next().await else {
            panic!("not a command");
        };
        let VmmCommand::Agent(AgentCommand::SetMetadata(metadata)) = cmd else {
            panic!("{cmd:?}");
        };
        let result = Ok(Ack::Done);
        proxy.send(&FromBackend::Ack { id, result }).await;
        assert_eq!((metadata.vm, metadata.name.as_str()), (vm, "web"));
        assert_eq!(metadata.user.unwrap().as_str(), "alice");
        assert_eq!(metadata.hostname, None);
        metadata.ssh_authorized_keys
    };
    start(&node, vm).await;
    let mut proxy = connected(&world, vm).await;
    ready(&mut proxy).await;
    assert_eq!(heard(&mut proxy).await, ["ssh-ed25519 AAAA old"]);

    // An agent could log another user in at once as well, but only cloud-init makes that user.
    let mut change = with_key("ssh-ed25519 AAAA new");
    change["cloudInit"]["user"] = "bob".into();
    let change = node.patch(vm, change, WriteOptions::default());
    let (changed, keys) = tokio::join!(change, heard(&mut proxy));
    assert_eq!(keys, ["ssh-ed25519 AAAA new"]);
    let pending = changed.unwrap().object.status.pending_restart;
    assert_eq!(pending, ["cloudInit.user"]);
    // The agent was restarted, and the guest was not.
    ready(&mut proxy).await;
    assert_eq!(heard(&mut proxy).await, ["ssh-ed25519 AAAA new"]);
}

#[tokio::test]
async fn a_guest_without_an_agent_does_not_take_new_keys() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, _proxy) = linked(&world, &node).await;
    let change = json!({ "cloudInit": { "sshAuthorizedKeys": ["ssh-ed25519 AAAA new"] } });
    let changed = node.patch(vm, change, WriteOptions::default()).await;
    let pending = changed.unwrap().object.status.pending_restart;
    assert_eq!(pending, ["cloudInit"]);
}

#[tokio::test]
async fn a_disk_grows_under_a_guest_that_runs() {
    let world = World::new();
    let node = world.boot().await;
    let with_disk = |size: u64| {
        json!({
            "runStrategy": "manual",
            "disks": { "data": { "source": "blank", "size": size } },
        })
    };
    let vm = id(&node.create("web", with_disk(1)).await);
    start(&node, vm).await;
    let mut proxy = connected(&world, vm).await;
    for (size, result) in [
        (2, Ok(Ack::Done)),
        (3, Err(BackendError::control_lost())),
        (3, Ok(Ack::Done)),
        (4, Ok(Ack::NoChange)),
    ] {
        let change = node.patch(vm, with_disk(size), WriteOptions::default());
        let (changed, command) = tokio::join!(change, answer(&mut proxy, result.clone()));
        let disk = DeviceSlot::disk(&name("data"));
        let size = GiB(size);
        assert_eq!(command, VmmCommand::GrowDisk { disk, size });
        let object = changed.unwrap().object;
        let (status, now) = (&object.status, object.metadata.generation);
        if result.is_ok() {
            assert_eq!(status.pending_restart, Vec::<String>::new());
            assert_eq!(status.observed_generation, now);
        } else {
            assert_eq!(status.pending_restart, ["disks.data.size"]);
            assert!(status.observed_generation < now);
        }
    }
}

/// The spec of the VM says only which volume it is.
#[tokio::test]
async fn a_volume_grows_under_the_vm_that_uses_it() {
    let world = World::new();
    let node = world.boot().await;
    let volume = node.add_volume("backup", 1).await;
    let spec = json!({
        "runStrategy": "manual",
        "disks": { "data": { "source": { "volume": "backup" } } },
    });
    let vm = id(&node.create("web", spec).await);
    start(&node, vm).await;
    let mut proxy = connected(&world, vm).await;
    let grow = async |size, dry_run| {
        let growth = Growth {
            volume,
            size: GiB(size),
            is_on_image: false,
        };
        node.vms.grow_volume(growth, dry_run).await.unwrap();
    };
    let pending = async || {
        let vm = node.vm(vm).await;
        assert_eq!(vm.metadata.generation.0, 1);
        vm.status.pending_restart
    };
    grow(2, true).await;
    grow(1, false).await;
    let disk = DeviceSlot::disk(&name("data"));
    let ((), command) = tokio::join!(grow(2, false), answer(&mut proxy, Ok(Ack::Done)));
    let size = GiB(2);
    assert_eq!(command, VmmCommand::GrowDisk { disk, size });
    assert_eq!(pending().await, Vec::<String>::new());
    let lost = Err(BackendError::control_lost());
    tokio::join!(grow(3, false), answer(&mut proxy, lost));
    assert_eq!(pending().await, ["disks.data.size"]);
    tokio::join!(grow(3, false), answer(&mut proxy, Ok(Ack::Done)));
    assert_eq!(pending().await, Vec::<String>::new());
    let version = async || node.vm(vm).await.metadata.resource_version;
    let before = version().await;
    grow(3, false).await;
    assert_eq!(
        version().await,
        before,
        "a volume can change without its size"
    );
}

#[tokio::test]
async fn a_guest_gets_its_keys_before_it_is_ready_and_a_vm_shows_why_it_did_not() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, mut proxy) = linked(&world, &node).await;
    let conditions = async || {
        let conditions = node.vm(vm).await.status.conditions;
        let of_guest = conditions.into_iter().filter(|c| c.kind == "guestSettings");
        of_guest.map(|c| c.message).collect::<Vec<_>>()
    };
    let refusal = "the guest says: no user alice";
    let unheard = BackendError::guest_unresponsive("no answer");
    let answers = [
        (
            AgentEvent::connected("1.0"),
            Err(BackendError::agent_refused(AgentRefusal::NotFound, refusal)),
        ),
        (AgentEvent::ready("1.0", "boot"), Err(unheard)),
        (AgentEvent::ready("1.0", "boot"), Ok(Ack::Done)),
    ];
    let mut was_refused = false;
    for (event, result) in answers {
        proxy.tell(VmmEvent::Agent(event)).await;
        let ToBackend::Cmd { id, cmd, .. } = proxy.next().await else {
            panic!("not a command");
        };
        let is_introduction = matches!(cmd, VmmCommand::Agent(AgentCommand::SetMetadata(_)));
        assert!(is_introduction, "{cmd:?}");
        // By now the node has noted the answer before this one.
        let shown = conditions().await;
        assert_eq!(!shown.is_empty(), was_refused);
        assert!(shown.iter().all(|shown| shown.ends_with(refusal)));
        was_refused = true;
        proxy.send(&FromBackend::Ack { id, result }).await;
    }
    node.eventually("the condition is gone", async || {
        conditions().await.is_empty().then_some(())
    })
    .await;
}

/// An ssh server may answer before the guest has the keys that it goes by.
#[tokio::test]
async fn a_vm_says_whether_this_run_of_its_guest_has_the_keys() {
    let world = World::new();
    let node = world.boot().await;
    let key = |key: &str| json!({ "cloudInit": { "sshAuthorizedKeys": [key] } });
    let mut spec = key("ssh-ed25519 AAAA old");
    spec["runStrategy"] = "manual".into();
    let vm = id(&node.create("web", spec).await);
    let keys = async || node.vm(vm).await.status.agent.ssh_keys;
    let says = async |expected| {
        let is_so = async || (keys().await == Some(expected)).then_some(());
        node.eventually(expected.key(), is_so).await;
    };
    assert_eq!(keys().await, None, "it is down");

    start(&node, vm).await;
    let mut proxy = connected(&world, vm).await;
    assert_eq!(keys().await, Some(GuestKeys::Pending));
    let there = || VmmEvent::Agent(AgentEvent::connected("1.0"));
    let ready = || VmmEvent::Agent(AgentEvent::ready("1.0", "boot"));
    let refused = |refusal| Err(BackendError::agent_refused(refusal, "no"));
    proxy.tell(there()).await;
    answer(&mut proxy, refused(AgentRefusal::NotFound)).await;
    // The node reads in order, so it knows the answer once it knows this.
    let report = AgentEvent::report(common::report("debian"));
    proxy.tell(VmmEvent::Agent(report)).await;
    let user = async || node.vm(vm).await.status.agent.user;
    node.eventually("the report is known", user).await;
    assert_eq!(keys().await, Some(GuestKeys::Pending), "it has no user yet");
    proxy.tell(ready()).await;
    let hears_again = async |proxy: &mut Proxy, now, result| {
        let ToBackend::Cmd { id, .. } = proxy.next().await else {
            panic!("not a command");
        };
        assert_eq!(keys().await, Some(now));
        proxy.send(&FromBackend::Ack { id, result }).await;
    };
    let no_user = refused(AgentRefusal::NotFound);
    hears_again(&mut proxy, GuestKeys::Pending, no_user).await;
    says(GuestKeys::Refused).await;

    // The guest restarts by itself, or somebody resets it. It makes the user while it starts.
    proxy.tell(there()).await;
    let no_user = refused(AgentRefusal::NotFound);
    hears_again(&mut proxy, GuestKeys::Pending, no_user).await;
    proxy.tell(ready()).await;
    hears_again(&mut proxy, GuestKeys::Pending, Ok(Ack::Done)).await;
    says(GuestKeys::Taken).await;
    proxy.tell(there()).await;
    hears_again(&mut proxy, GuestKeys::Pending, Ok(Ack::Done)).await;
    says(GuestKeys::Taken).await;
    proxy.tell(ready()).await;
    hears_again(&mut proxy, GuestKeys::Taken, Ok(Ack::Done)).await;
    let guest_initiated = false;
    let reset = VmmEvent::Hint(Hint::Reset { guest_initiated });
    proxy.tell(reset).await;
    says(GuestKeys::Pending).await;
    proxy.tell(there()).await;
    let no_user = refused(AgentRefusal::NotFound);
    hears_again(&mut proxy, GuestKeys::Pending, no_user).await;
    proxy.tell(ready()).await;
    hears_again(&mut proxy, GuestKeys::Pending, Ok(Ack::Done)).await;
    says(GuestKeys::Taken).await;
    // The guest may have what it took before, and does not take it any more.
    proxy.tell(ready()).await;
    let forbids = refused(AgentRefusal::NotAllowed);
    hears_again(&mut proxy, GuestKeys::Taken, forbids).await;
    says(GuestKeys::Refused).await;
    proxy.tell(ready()).await;
    hears_again(&mut proxy, GuestKeys::Refused, Ok(Ack::Done)).await;
    says(GuestKeys::Taken).await;

    let change = node.patch(vm, key("ssh-ed25519 AAAA new"), WriteOptions::default());
    let hears = async {
        let ToBackend::Cmd { id, .. } = proxy.next().await else {
            panic!("not a command");
        };
        assert_eq!(keys().await, Some(GuestKeys::Pending), "it has the old one");
        let result = Ok(Ack::Done);
        proxy.send(&FromBackend::Ack { id, result }).await;
    };
    let (changed, ()) = tokio::join!(change, hears);
    changed.unwrap();
    assert_eq!(keys().await, Some(GuestKeys::Taken));

    // The guest took that key without a restart of the VM, and needs none when it restarts by itself.
    let agent = async |expected| {
        let is_so = async || {
            let vm = node.vm(vm).await;
            let agent = &vm.status.agent;
            assert_eq!(vm.status.pending_restart, Vec::<String>::new());
            assert_eq!(vm.status.observed_generation, vm.metadata.generation);
            ((agent.state, agent.ssh_keys) == expected).then_some(())
        };
        node.eventually("the agent", is_so).await;
    };
    let guest_initiated = true;
    let reset = VmmEvent::Hint(Hint::Reset { guest_initiated });
    proxy.tell(reset).await;
    agent((AgentState::Ready, Some(GuestKeys::Pending))).await;
    let lost = AgentEvent::lost("it hung up");
    proxy.tell(VmmEvent::Agent(lost)).await;
    agent((AgentState::Lost, Some(GuestKeys::Pending))).await;
    proxy.tell(there()).await;
    agent((AgentState::Connected, Some(GuestKeys::Pending))).await;
    hears_again(&mut proxy, GuestKeys::Pending, Ok(Ack::Done)).await;
    agent((AgentState::Connected, Some(GuestKeys::Taken))).await;

    drop(proxy);
    world.host.fake.exit(&vm, 0).unwrap();
    node.settled(vm, VmPhase::Stopped).await;
    assert_eq!(keys().await, None);
    start(&node, vm).await;
    let mut proxy = connected(&world, vm).await;
    // Who logs in is known from the run before, and whether they can is not.
    assert!(user().await.is_some());
    assert_eq!(keys().await, Some(GuestKeys::Pending));
    proxy.tell(there()).await;
    answer(&mut proxy, refused(AgentRefusal::NotAllowed)).await;
    says(GuestKeys::Refused).await;

    let without = json!({ "runStrategy": "always" });
    let vm = node.create("db", without).await;
    let vm = node.settled(id(&vm), VmPhase::Running).await;
    assert_eq!(vm.status.agent.ssh_keys, None, "there are none");
}

#[tokio::test]
async fn an_agent_that_is_ready_again_and_again_takes_one_command() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, mut proxy) = linked(&world, &node).await;
    let ready = || VmmEvent::Agent(AgentEvent::ready("1.0", "boot"));
    let introduction = async |proxy: &mut Proxy| match proxy.next().await {
        ToBackend::Cmd {
            id,
            cmd: VmmCommand::Agent(AgentCommand::SetMetadata(_)),
            ..
        } => id,
        other => panic!("{other:?}"),
    };
    proxy.tell(ready()).await;
    let first = introduction(&mut proxy).await;
    for _ in 0..200 {
        proxy.tell(ready()).await;
    }
    // The node reads in order, so it knows the others once it knows this.
    let refused = GuestRefused::new(GuestRefusal::OverBudget, "GET", "/v1/vms", 1);
    proxy.send(&FromBackend::GuestRefused(refused)).await;
    node.eventually("the refusal is known", async || {
        world.workload.refused.lock().unwrap().pop()
    })
    .await;

    let permit = node.on("vm.reset", vm).await;
    let options = PowerOptions::default();
    let reset = node.vms.power(&permit, PowerVerb::Reset, options).await;
    reset.unwrap();
    let ToBackend::Cmd { cmd, .. } = proxy.next().await else {
        panic!("not a command");
    };
    assert_eq!(cmd, VmmCommand::Reset);

    // One more tells the agent that came last.
    let (id, result) = (first, Ok(Ack::Done));
    proxy.send(&FromBackend::Ack { id, result }).await;
    introduction(&mut proxy).await;
}

#[tokio::test]
async fn the_vmm_tells_why_it_ended() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, mut proxy) = linked(&world, &node).await;
    let info = Some("Attempted to kill init!".to_owned());
    let cause = StopCause::GuestPanic { info };
    proxy.tell(VmmEvent::Exited { cause }).await;
    world.host.fake.exit(&vm, 0).unwrap();
    drop(proxy);
    let down = node.settled(vm, VmPhase::Stopped).await;
    let stop = node
        .eventually("the end is explained", async || {
            node.vm(vm).await.status.last_stop
        })
        .await;
    assert_eq!(stop.reason, StopReason::GuestPanic);
    assert_eq!(stop.detail, "Attempted to kill init!");

    // The next run has a proxy of its own, and nothing carries over.
    start(&node, vm).await;
    let _proxy = connected(&world, vm).await;
    let up = node.vm(vm).await;
    assert_ne!(up.status.incarnation, down.status.incarnation);
    let agent = up.status.agent;
    assert_eq!((agent.state, agent.version), (AgentState::Absent, None));
}

fn is_exit_record(request: &HostRequest) -> bool {
    matches!(request, HostRequest::Core(CoreRequest::ExitRecord { .. }))
}

/// The guest panics, and its proxy says so and ends. The node knows, and has not written it down.
async fn panics(world: &World, vm: VmId, mut proxy: Proxy) -> Arc<Gate> {
    let gate = world.host.hold_next(is_exit_record);
    let cause = StopCause::GuestPanic { info: None };
    proxy.tell(VmmEvent::Exited { cause }).await;
    world.host.fake.exit(&vm, 0).unwrap();
    drop(proxy);
    gate.reached.notified().await;
    gate
}

fn is_look(request: &HostRequest) -> bool {
    matches!(request, HostRequest::Core(CoreRequest::UnitStates))
}

fn is_start(request: &HostRequest) -> bool {
    matches!(
        request,
        HostRequest::Core(CoreRequest::Unit {
            verb: UnitVerb::Start,
            ..
        })
    )
}

/// Changes the record of a VM, also of one that is locked.
async fn label(node: &Node, vm: VmId) {
    let patch = serde_json::from_value(json!({ "labels": { "tier": "web" } })).unwrap();
    let permit = node.on("vm.patch", vm).await;
    let options = WriteOptions::default();
    node.vms.patch(&permit, patch, options).await.unwrap();
}

#[tokio::test]
async fn whoever_asks_while_the_end_is_written_down_hears_why_too() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, proxy) = linked(&world, &node).await;
    let write = panics(&world, vm, proxy).await;

    let answer = world.host.hold_next(is_exit_record);
    let written = async {
        answer.reached.notified().await;
        write.open.notify_one();
        // The next look begins when this one is over.
        world.host.hold_a_look().await.open.notify_one();
        answer.open.notify_one();
    };
    let (asked, ()) = tokio::join!(node.vm(vm), written);
    let stop = asked.status.last_stop.unwrap();
    assert_eq!(stop.reason, StopReason::GuestPanic);
    assert_eq!(node.vm(vm).await.status.last_stop, Some(stop));
}

#[tokio::test]
async fn a_change_while_the_end_is_written_down_does_not_cost_the_reason() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, proxy) = linked(&world, &node).await;
    let write = panics(&world, vm, proxy).await;

    label(&node, vm).await;
    write.open.notify_one();
    world.host.looked().await;
    let stop = node.vm(vm).await.status.last_stop.unwrap();
    assert_eq!(stop.reason, StopReason::GuestPanic);
}

#[tokio::test]
async fn a_start_right_after_the_end_does_not_cost_the_reason() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, proxy) = linked(&world, &node).await;
    let write = panics(&world, vm, proxy).await;
    let write_again = world.host.hold_next(is_exit_record);
    let permit = node.on("vm.start", vm).await;
    let start = (node.vms).power(&permit, PowerVerb::Start, PowerOptions::default());
    let start = start.await.unwrap();
    let reached = write_again.reached.notified();
    tokio::time::timeout(Duration::from_secs(10), reached)
        .await
        .expect("the start writes down why the VM was down");
    label(&node, vm).await;
    write_again.open.notify_one();
    assert_eq!(node.finished(&start).await.error, None);
    write.open.notify_one();
    let up = node.vm(vm).await;
    assert_eq!(up.status.phase, VmPhase::Running);
    let stop = up.status.last_stop.unwrap();
    assert_eq!(stop.reason, StopReason::GuestPanic);
    assert_ne!(Some(stop.incarnation), up.status.incarnation);
}

/// After the VMM ended, systemd still cleans up, and only then the host knows how the run ended.
#[tokio::test]
async fn a_start_waits_until_the_unit_is_down_to_hear_why() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, mut proxy) = linked(&world, &node).await;
    let before = world.host.starts();
    let cause = StopCause::GuestPanic { info: None };
    proxy.tell(VmmEvent::Exited { cause }).await;
    let unit = UnitKind::Vmm.name(world.host.paths(), &vm);
    let units = world.host.fake.executor().units();
    units.set(&unit, ActiveState::Deactivating);

    let permit = node.on("vm.start", vm).await;
    let start = (node.vms).power(&permit, PowerVerb::Start, PowerOptions::default());
    let start = start.await.unwrap();
    reaches(&node, "start").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(world.host.starts(), before);
    world.host.fake.exit(&vm, 0).unwrap();
    drop(proxy);
    assert_eq!(node.finished(&start).await.error, None);
    let up = node.vm(vm).await;
    assert_eq!(up.status.phase, VmPhase::Running);
    let stop = up.status.last_stop.unwrap();
    assert_eq!(stop.reason, StopReason::GuestPanic);
}

#[tokio::test]
async fn an_end_in_the_middle_of_a_start_keeps_its_reason() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, mut proxy) = linked(&world, &node).await;
    let permit = node.on("vm.start", vm).await;
    let look = world.host.hold_a_look().await;
    // The start asks whether the VM is up when it is asked for, when it begins, and before it
    // starts the unit.
    let questions = [(); 3].map(|()| world.host.hold_next(is_look));
    let start = (node.vms).power(&permit, PowerVerb::Start, PowerOptions::default());
    let (start, ()) = tokio::join!(start, async {
        for (n, question) in questions.iter().enumerate() {
            question.reached.notified().await;
            if n == 2 {
                let cause = StopCause::GuestPanic { info: None };
                proxy.tell(VmmEvent::Exited { cause }).await;
                world.host.fake.exit(&vm, 0).unwrap();
            }
            question.open.notify_one();
        }
    });
    drop(proxy);
    let start = start.unwrap();
    assert_eq!(node.finished(&start).await.error, None);
    look.open.notify_one();
    let up = node.vm(vm).await;
    assert_eq!(up.status.phase, VmPhase::Running);
    let stop = up.status.last_stop.unwrap();
    assert_eq!(stop.reason, StopReason::GuestPanic);
}

/// roost-privd restarts, and the start waits for it anyway.
#[tokio::test]
async fn a_host_that_does_not_answer_at_once_does_not_cost_the_reason() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, proxy) = linked(&world, &node).await;
    let write = panics(&world, vm, proxy).await;
    for _ in 0..3 {
        let restarts = HostRefusal::new(RefusalKind::Io, "it restarts");
        world.host.fake.refuse_next(is_exit_record, restarts);
    }
    let up = node.power(vm, PowerVerb::Start).await;
    write.open.notify_one();
    let stop = up.status.last_stop.unwrap();
    assert_eq!(stop.reason, StopReason::GuestPanic);
}

/// Waits until an operation works on the step.
async fn reaches(node: &Node, step: &str) {
    node.eventually("the operation gets there", async || {
        let all = node.vms.operations(&node.admin()).await.unwrap();
        let mut steps = all.iter().flat_map(|operation| &operation.steps);
        let is_there = steps.any(|now| now.name == step && now.state == OpState::Running);
        is_there.then_some(())
    })
    .await;
}

/// It was not the restart that ended the run which it began.
#[test]
fn a_vm_that_ends_well_after_a_restart_stays_down_although_roostd_crashed() {
    let world = World::new();
    let (vm, held) = roostd(async {
        let node = world.boot().await;
        let strategy = json!({ "runStrategy": "rerunOnFailure" });
        let vm = id(&node.create("web", strategy).await);
        let start = world.host.hold_next(is_start);
        let permit = node.on("vm.restart", vm).await;
        let restart = (node.vms).power(&permit, PowerVerb::Restart, PowerOptions::default());
        restart.await.unwrap();
        start.reached.notified().await;
        // One is for the regular look, and the restart does not get beyond the other.
        let held = [(); 2].map(|()| world.host.hold_next(is_look));
        start.open.notify_one();
        reaches(&node, "bringup").await;
        for question in &held {
            question.reached.notified().await;
        }
        (vm, held)
    });
    held.iter().for_each(|question| question.open.notify_one());
    world.host.fake.exit(&vm, 0).unwrap();
    let starts = world.host.starts();
    roostd(async {
        let node = world.boot().await;
        // For the restart, which waits for the VM to come up, and for the next try.
        node.eventually("the restart gives up", async || {
            world.clock.pass(Millis(70_000));
            let now = node.vm(vm).await;
            now.status.lock.is_none().then_some(())
        })
        .await;
        world.clock.pass(Millis(3_600_000));
        world.host.looked().await;
        let now = node.vm(vm).await.status;
        assert_eq!(now.phase, VmPhase::Stopped);
        assert_eq!(now.last_stop.unwrap().reason, StopReason::Guest);
        assert_eq!(world.host.starts(), starts);
    });
}

#[tokio::test]
async fn a_stop_that_came_too_late_is_not_why_a_vm_is_down() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, proxy) = linked(&world, &node).await;
    let write = world.host.hold_next(is_exit_record);
    world.host.fake.exit(&vm, 0).unwrap();
    drop(proxy);
    write.reached.notified().await;
    let down = node.power(vm, PowerVerb::Stop).await;
    write.open.notify_one();
    let stop = down.status.last_stop.unwrap();
    assert_eq!(stop.reason, StopReason::Guest);
}

/// The operation is over, and the next look at the VM writes it down.
#[tokio::test]
async fn a_stop_is_the_reason_also_if_the_host_did_not_answer_after_it() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    let get = node.on("vm.get", vm).await;
    let permit = node.on("vm.stop", vm).await;
    let look = world.host.hold_a_look().await;
    let restarts = HostRefusal::new(RefusalKind::Io, "it restarts");
    world.host.fake.refuse_next(is_exit_record, restarts);
    let stop = (node.vms).power(&permit, PowerVerb::Stop, PowerOptions::default());
    assert_eq!(node.finished(&stop.await.unwrap()).await.error, None);
    let shown = node.vms.get(&get).await.unwrap().status.last_stop;
    look.open.notify_one();
    world.host.looked().await;
    let written = node.vm(vm).await.status.last_stop;
    for stop in [shown, written] {
        assert_eq!(stop.unwrap().reason, StopReason::Requested);
    }
}

#[tokio::test]
async fn a_vm_that_ends_during_an_operation_shows_why() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, mut proxy) = linked(&world, &node).await;
    let is_apply =
        |request: &HostRequest| matches!(request, HostRequest::Core(CoreRequest::Apply { .. }));
    let apply = world.host.hold_next(is_apply);
    let more = json!({ "memory": { "mib": 4096 } });
    let during = async {
        apply.reached.notified().await;
        let cause = StopCause::GuestPanic { info: None };
        proxy.tell(VmmEvent::Exited { cause }).await;
        world.host.fake.exit(&vm, 0).unwrap();
        drop(proxy);
        let now = node.eventually("it has a reason", async || {
            let now = node.vm(vm).await.status;
            now.last_stop.map(|stop| (stop.reason, now.lock.is_some()))
        });
        let now = tokio::time::timeout(Duration::from_secs(10), now).await;
        apply.open.notify_one();
        now
    };
    let (patched, now) = tokio::join!(node.patch(vm, more, WriteOptions::default()), during);
    patched.unwrap();
    assert_eq!(now.unwrap(), (StopReason::GuestPanic, true));
}

/// A record is read first, and the host answers later, when it may be busy for long.
#[tokio::test]
async fn a_vm_that_is_down_never_shows_why_an_earlier_run_ended() {
    let world = World::new();
    let node = world.boot().await;
    let manual = json!({ "runStrategy": "manual" });
    let vm = id(&node.create("web", manual).await);
    node.power(vm, PowerVerb::Start).await;
    let first = node.power(vm, PowerVerb::Stop).await.status.last_stop;
    node.power(vm, PowerVerb::Start).await;

    let get = node.on("vm.get", vm).await;
    let permit = node.on("vm.stop", vm).await;
    let look = world.host.hold_a_look().await;
    let is_stop = |request: &HostRequest| {
        let HostRequest::Core(CoreRequest::Unit { verb, .. }) = request else {
            return false;
        };
        matches!(verb, UnitVerb::Stop { .. })
    };
    let stops = world.host.hold_next(is_stop);
    let stop = (node.vms).power(&permit, PowerVerb::Stop, PowerOptions::default());
    let stop = stop.await.unwrap();
    stops.reached.notified().await;
    let answer = world.host.hold_next(is_look);
    let (seen, ()) = tokio::join!(node.vms.get(&get), async {
        answer.reached.notified().await;
        stops.open.notify_one();
        node.finished(&stop).await;
        answer.open.notify_one();
    });
    look.open.notify_one();
    let seen = seen.unwrap().status;
    assert_eq!(seen.phase, VmPhase::Stopped);
    let (seen, first) = (seen.last_stop.unwrap(), first.unwrap());
    assert_ne!(seen.incarnation, first.incarnation);
}

/// Somebody started it past roost, and the node has not looked at the VM since.
#[tokio::test]
async fn a_failed_run_that_the_node_never_saw_shows_why() {
    let world = World::new();
    let node = world.boot().await;
    let manual = json!({ "runStrategy": "manual" });
    let vm = id(&node.create("web", manual).await);
    let get = node.on("vm.get", vm).await;
    let look = world.host.hold_a_look().await;
    let verb = UnitVerb::Start;
    let start = CoreRequest::Unit { vm, verb };
    world.host.fake.call(start.into()).await.unwrap();
    world.host.fake.exit(&vm, 1).unwrap();
    let seen = node.vms.get(&get).await.unwrap().status;
    look.open.notify_one();
    assert_eq!(seen.last_stop.unwrap().reason, StopReason::Crashed);
}

/// The host lists no unit that ended well, and the node has not looked at the VM since.
#[tokio::test]
async fn a_run_that_ended_before_its_start_did_shows_why() {
    let world = World::new();
    let node = world.boot().await;
    let manual = json!({ "runStrategy": "manual" });
    let vm = id(&node.create("web", manual).await);
    let get = node.on("vm.get", vm).await;
    let permit = node.on("vm.start", vm).await;
    let look = world.host.hold_a_look().await;
    let begins = world.host.hold_next(is_start);
    let start = (node.vms).power(&permit, PowerVerb::Start, PowerOptions::default());
    let start = start.await.unwrap();
    begins.reached.notified().await;
    // The first one says that the VM is up, and the second one comes with the end of the start.
    let [up, end] = [(); 2].map(|()| world.host.hold_next(is_look));
    begins.open.notify_one();
    up.reached.notified().await;
    up.open.notify_one();
    end.reached.notified().await;
    world.host.fake.exit(&vm, 0).unwrap();
    end.open.notify_one();
    assert_eq!(node.finished(&start).await.error, None);
    let seen = node.vms.get(&get).await.unwrap().status;
    look.open.notify_one();
    assert_eq!(seen.phase, VmPhase::Stopped);
    assert_eq!(seen.last_stop.unwrap().reason, StopReason::Guest);
}

#[tokio::test]
async fn a_copy_right_after_the_end_does_not_hide_the_reason() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, proxy) = linked(&world, &node).await;
    let write = panics(&world, vm, proxy).await;
    let makes = |request: &HostRequest| {
        matches!(
            request,
            HostRequest::Core(CoreRequest::AllocateUid { .. } | CoreRequest::Apply { .. })
        )
    };
    let copying = world.host.hold_next(makes);
    let permit = node.on_credentials("vm.clone", vm).await;
    let copy = node.copy(&permit, vm, node.a_clone("copy")).await;
    copying.reached.notified().await;
    let during = node.vm(vm).await;
    assert!(during.status.lock.is_some());
    let stop = during.status.last_stop.unwrap();
    assert_eq!(stop.reason, StopReason::GuestPanic);
    write.open.notify_one();
    copying.open.notify_one();
    let copied = node.finished(&copy.unwrap().operation).await;
    assert_eq!(copied.error, None);
}

/// The node looks at its VMs one after the other, and what it knows of the last one is old by then.
#[tokio::test]
async fn a_vm_that_was_started_during_a_look_has_not_ended() {
    let world = World::new();
    let node = world.boot().await;
    let slow = id(&node.create("slow", json!({})).await);
    let manual = json!({ "runStrategy": "manual" });
    let vm = id(&node.create("web", manual).await);

    let is_about_slow = move |request: &HostRequest| matches!(request, HostRequest::Core(CoreRequest::ExitRecord { vm }) if *vm == slow);
    let gate = world.host.hold_next(is_about_slow);
    world.host.fake.exit(&slow, 1).unwrap();
    gate.reached.notified().await;
    node.power(vm, PowerVerb::Start).await;
    gate.open.notify_one();
    world.host.looked().await;
    let now = node.vm(vm).await;
    assert_eq!(now.status.phase, VmPhase::Running);
    assert_eq!(now.status.last_stop, None);
}

#[tokio::test]
async fn a_vmm_that_had_to_be_told_to_quit_did_not_stop_when_asked() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, mut proxy) = linked(&world, &node).await;
    let permit = node.on("vm.stop", vm).await;
    let options = PowerOptions::default();
    let stop = node
        .vms
        .power(&permit, PowerVerb::Stop, options)
        .await
        .unwrap();
    let target = node.vms.operation_target(stop.id).await.unwrap();
    node.eventually("the VMM is gone as far as systemd knows", async || {
        let permit = node.permit("operation.get", &target);
        let steps = node.vms.operation(&permit).await.unwrap().steps;
        let step = steps.into_iter().find(|step| step.name == "stop")?;
        (step.state == OpState::Succeeded).then_some(())
    })
    .await;
    let mode = StopMode::Quit;
    let cause = StopCause::HostRequested { mode };
    proxy.tell(VmmEvent::Exited { cause }).await;
    drop(proxy);
    assert_eq!(node.finished(&stop).await.error, None);
    let stop = node.vm(vm).await.status.last_stop.unwrap();
    assert_eq!(stop.reason, StopReason::Forced);
}

/// Nobody hears the proxy here, as if it had been gone too soon.
#[tokio::test]
async fn a_power_cut_is_never_called_a_clean_stop() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    let at_once = PowerOptions {
        force: true,
        ..PowerOptions::default()
    };
    for (options, reason) in [
        (at_once, StopReason::Forced),
        (PowerOptions::default(), StopReason::Requested),
    ] {
        node.power(vm, PowerVerb::Start).await;
        let permit = node.on("vm.stop", vm).await;
        let stop = node.vms.power(&permit, PowerVerb::Stop, options).await;
        assert_eq!(node.finished(&stop.unwrap()).await.error, None);
        let stop = node.vm(vm).await.status.last_stop.unwrap();
        assert_eq!(stop.reason, reason, "{}", stop.detail);
    }
}

#[tokio::test]
async fn a_guest_that_does_not_shut_down_is_named_as_the_reason() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    world.host.fake.ignore_the_power_button(vm);
    node.power(vm, PowerVerb::Start).await;
    let stopped = node.power(vm, PowerVerb::Stop).await;
    let stop = stopped.status.last_stop.unwrap();
    assert_eq!(stop.reason, StopReason::Forced);
    let detail = "the guest did not shut down when it was asked to";
    assert!(stop.detail.starts_with(detail), "{}", stop.detail);
}

/// Lets the proxy answer the next request for a stream.
async fn answer_stream(world: &World, proxy: &mut Proxy, expected: &StreamKind) -> UnixStream {
    let ToBackend::Cmd {
        id,
        cmd: VmmCommand::OpenStream { stream, kind },
        ..
    } = proxy.next().await
    else {
        panic!("not a stream");
    };
    assert_eq!(&kind, expected);
    let result = Ok(Ack::Stream(stream));
    let ack = FromBackend::Ack { id, result };
    proxy.offer(world, &ack).await
}

#[tokio::test]
async fn streams_carry_what_the_guest_and_the_caller_say() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, mut proxy) = linked(&world, &node).await;
    let frame = |channel, data: &[u8]| StreamFrame {
        channel,
        data: data.to_vec().into(),
    };

    let permit = node.on("vm.console", vm).await;
    let request = StreamRequest::Console { replay_bytes: 9 };
    let kind = StreamKind::Serial { port: 0, replay: 9 };
    let (stream, mut guest) = tokio::join!(
        node.vms.stream(&permit, request),
        answer_stream(&world, &mut proxy, &kind)
    );
    let mut stream = stream.unwrap();
    guest.write_all(b"login: ").await.unwrap();
    let login = stream.output.recv().await.unwrap();
    assert_eq!(login, frame(StreamChannel::Stdout, b"login: "));
    // A console has no size.
    let resize = br#"{"t":"resize","c":{"cols":80,"rows":24}}"#;
    let resize = frame(StreamChannel::Control, resize);
    let typed = frame(StreamChannel::Stdin, b"root");
    for input in [resize, typed.clone()] {
        stream.input.send(input).await.unwrap();
    }
    drop(stream);
    let mut all = String::new();
    guest.read_to_string(&mut all).await.unwrap();
    assert_eq!(all, "root");

    let permit = node.on("vm.connect", vm).await;
    let kind = StreamKind::Connect { port: 80 };
    let (stream, mut guest) = tokio::join!(
        node.vms
            .stream(&permit, StreamRequest::Connect { port: 80 }),
        answer_stream(&world, &mut proxy, &kind)
    );
    let mut stream = stream.unwrap();
    let eof = frame(StreamChannel::Control, br#"{"t":"stdinEof"}"#);
    for input in [typed, eof.clone()] {
        stream.input.send(input).await.unwrap();
    }
    let mut request = String::new();
    guest.read_to_string(&mut request).await.unwrap();
    assert_eq!(request, "root");
    // The answer comes after the end of the request.
    guest.write_all(b"ok").await.unwrap();
    let answer = stream.output.recv().await.unwrap();
    assert_eq!(answer, frame(StreamChannel::Stdout, b"ok"));

    let exec: roost_types::ExecRequest =
        serde_json::from_value(json!({ "argv": ["true"] })).unwrap();
    let refused = node.vms.stream(&permit, StreamRequest::Exec(exec.clone()));
    assert_eq!(refused.await.err().unwrap().code, ProblemCode::Forbidden);
    let permit = node.on("vm.exec", vm).await;
    let kind = StreamKind::Exec(exec.clone());
    let (stream, mut guest) = tokio::join!(
        node.vms.stream(&permit, StreamRequest::Exec(exec)),
        answer_stream(&world, &mut proxy, &kind)
    );
    let mut stream = stream.unwrap();
    let large = vec![b'x'; 100 << 10];
    let large = frame(StreamChannel::Stdin, &large);
    stream.input.send(large).await.unwrap();
    stream.input.send(eof.clone()).await.unwrap();
    let (mut decoder, mut stdin) = (ExecDecoder::default(), 0);
    let last = loop {
        match decoder.take().unwrap() {
            Some(frame) if frame.channel == StreamChannel::Stdin as u8 => {
                stdin += frame.payload.len();
            }
            Some(frame) => break frame,
            None => {
                let mut bytes = [0; 4096];
                let count = guest.read(&mut bytes).await.unwrap();
                assert_ne!(count, 0);
                decoder.push(&bytes[..count]);
            }
        }
    };
    assert_eq!((stdin, &last.payload[..]), (100 << 10, &eof.data[..]));
    let error = encode_exec(StreamChannel::Stderr as u8, b"no").unwrap();
    guest.write_all(&error[..3]).await.unwrap();
    guest.write_all(&error[3..]).await.unwrap();
    let error = stream.output.recv().await.unwrap();
    assert_eq!(error, frame(StreamChannel::Stderr, b"no"));
    drop(guest);
    assert_eq!(stream.output.recv().await, None);
}

async fn incompatible_greeting(world: &World, node: &Node, vm: VmId) {
    let reason = CloseReason::Protocol("this endpoint speaks version 1.0".into());
    // The proxy might never answer a second time.
    Proxy::refuse(world, reason).await;
    let condition = node
        .eventually("the VM says that it is foreign", async || {
            let conditions = node.vm(vm).await.status.conditions;
            let foreign = |found: &Condition| found.message.contains("another version of roost");
            conditions.into_iter().find(foreign)
        })
        .await;
    assert_eq!((condition.kind.as_str(), condition.ok), ("control", false));
    for way in ["from inside", "`roost vm stop --force`", "start it again"] {
        assert!(condition.message.contains(way), "{condition:?}");
    }
}

async fn becomes_foreign(world: &World, node: &Node, vm: VmId) {
    let before = node.vm(vm).await.status;
    let starts = world.host.starts();
    incompatible_greeting(world, node, vm).await;
    world.host.looked().await;
    let during = node.vm(vm).await.status;
    assert_ne!(during.phase, VmPhase::Stopped);
    assert_eq!(during.incarnation, before.incarnation);
    assert_eq!(during.desired_power, before.desired_power);
    assert_eq!(world.host.starts(), starts);

    let stop = node.on("vm.stop", vm).await;
    let graceful = PowerOptions::default();
    let graceful = node.vms.power(&stop, PowerVerb::Stop, graceful).await;
    let pause = node.on("vm.pause", vm).await;
    let pause = node.vms.set_paused(&pause, true).await;
    let console = node.on("vm.console", vm).await;
    let request = StreamRequest::Console { replay_bytes: 0 };
    let console = node.vms.stream(&console, request).await;
    let reset = node.on("vm.reset", vm).await;
    let reset = node
        .vms
        .power(&reset, PowerVerb::Reset, PowerOptions::default())
        .await;
    let resume = node.on("vm.resume", vm).await;
    let resume = node.vms.set_paused(&resume, false).await;
    let processes = node.on("vm.processes", vm).await;
    let processes = node.vms.processes(&processes).await;
    for refused in [
        graceful.map(drop),
        pause.map(drop),
        console.map(drop),
        reset.map(drop),
        resume.map(drop),
        processes.map(drop),
    ] {
        let refused = refused.unwrap_err();
        assert_eq!(refused.code, ProblemCode::Unavailable);
        let text = "started by another version of roost";
        assert!(refused.detail.contains(text), "{refused}");
    }
    let options = PowerOptions {
        force: true,
        ..Default::default()
    };
    let stopped = node.vms.power(&stop, PowerVerb::Stop, options).await;
    assert_eq!(node.finished(&stopped.unwrap()).await.error, None);
    node.settled(vm, VmPhase::Stopped).await;
    start(node, vm).await;
    let again = node.settled(vm, VmPhase::Running).await.status;
    assert_ne!(again.incarnation, before.incarnation);
}

#[tokio::test]
async fn a_vm_whose_proxy_speaks_another_version_says_what_to_do() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({ "runStrategy": "manual" })).await);
    start(&node, vm).await;
    becomes_foreign(&world, &node, vm).await;
}

#[tokio::test]
async fn a_proxy_that_comes_back_with_another_version_is_noticed() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, proxy) = linked(&world, &node).await;
    drop(proxy);
    becomes_foreign(&world, &node, vm).await;
}

#[tokio::test]
async fn a_new_controller_applies_later_changes_to_the_guest_policy() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let (vm, proxy) = linked(&world, &node).await;
    drop(proxy);
    incompatible_greeting(&world, &node, vm).await;
    fleet.set_settings(NodeSettings {
        guest_api: false,
        ..NodeSettings::default()
    });
    tokio::time::pause();
    let mut proxy = Proxy::serve(&world, vm).await;
    tokio::time::resume();
    let ToBackend::GuestPolicy(policy) = proxy.next().await else {
        panic!("no policy")
    };
    assert!(!policy.self_enabled);
    fleet.set_settings(NodeSettings::default());
    world.host.looked().await;
    let ToBackend::GuestPolicy(policy) = proxy.next().await else {
        panic!("no policy")
    };
    assert!(policy.self_enabled);
}

#[tokio::test]
async fn reset_reaches_the_vmm_and_a_forced_stop_survives_loss_of_control() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, mut proxy) = linked(&world, &node).await;
    let reset = async || {
        let permit = node.on("vm.reset", vm).await;
        let options = PowerOptions::default();
        node.vms.power(&permit, PowerVerb::Reset, options).await
    };
    let operation = reset().await.unwrap();
    let ToBackend::Cmd { id, cmd, .. } = proxy.next().await else {
        panic!("not a command");
    };
    assert_eq!(cmd, VmmCommand::Reset);
    let result = Ok(Ack::Done);
    proxy.send(&FromBackend::Ack { id, result }).await;
    let done = node.finished(&operation).await;
    assert_eq!((done.state, done.error), (OpState::Succeeded, None));

    drop(proxy);
    let condition = node
        .eventually("the node misses the proxy", async || {
            world.clock.pass(Millis(10_000));
            let status = node.vm(vm).await.status;
            let condition = status.conditions.into_iter().next()?;
            assert_eq!(status.phase, VmPhase::Unknown);
            Some(condition)
        })
        .await;
    assert_eq!((condition.kind.as_str(), condition.ok), ("control", false));
    let permit = node.on("vm.stop", vm).await;
    let options = PowerOptions::default();
    assert_eq!(
        node.vms
            .power(&permit, PowerVerb::Stop, options)
            .await
            .unwrap_err()
            .code,
        ProblemCode::Unavailable
    );
    let options = PowerOptions {
        force: true,
        ..Default::default()
    };
    let stop = node.vms.power(&permit, PowerVerb::Stop, options).await;
    assert_eq!(node.finished(&stop.unwrap()).await.error, None);
    let console = StreamRequest::Console { replay_bytes: 0 };
    let permit = node.on("vm.console", vm).await;
    let refused = node.vms.stream(&permit, console).await.err().unwrap();
    assert_eq!(refused.code, ProblemCode::Conflict);
}
