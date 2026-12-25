//! What the node and the proxy of a VM tell each other.
#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use berth_api::{AgentState, OpState, ProblemCode, StopReason, StreamChannel};
use berth_privd_proto::{CoreRequest, HostRequest};
use berth_service::{PowerOptions, PowerVerb, StreamFrame, StreamRequest, WriteOptions};
use berth_spec::VmPhase;
use berth_types::{Millis, VmId};
use berth_vmm_proto::{
    Ack, AgentCommand, AgentEvent, ExecDecoder, FromBackend, GuestRefusal, GuestRefused, StopCause,
    StopMode, StreamEnd, StreamKind, ToBackend, VmmCommand, VmmEvent, encode_exec,
};
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};

use common::{Gate, Node, Proxy, World, id};

/// A VM and its proxy, which has heard what the guest may do.
async fn linked(world: &World, node: &Node) -> (VmId, Proxy) {
    let vm = id(&node.create("web", json!({ "runStrategy": "manual" })).await);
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
async fn a_guest_is_served_as_the_run_that_its_proxy_belongs_to() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, mut proxy) = linked(&world, &node).await;
    let run = node.vm(vm).await.status.incarnation.unwrap();

    let guest = FromBackend::GuestRequest { conn: 1 };
    let mut guest = proxy.hand_over(&guest).await;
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

#[tokio::test]
async fn an_agent_hears_the_keys_that_the_vm_was_started_with() {
    let world = World::new();
    let node = world.boot().await;
    let with_key = |key: &str| {
        json!({
            "runStrategy": "manual",
            "cloudInit": { "user": "alice", "sshAuthorizedKeys": [key] },
        })
    };
    let vm = id(&node.create("web", with_key("ssh-ed25519 OLD")).await);
    let heard = async |proxy: &mut Proxy| {
        let ready = AgentEvent::ready("1.0", "boot");
        proxy.tell(VmmEvent::Agent(ready)).await;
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
    assert_eq!(heard(&mut proxy).await, ["ssh-ed25519 OLD"]);

    let change = with_key("ssh-ed25519 NEW");
    let changed = node.patch(vm, change, WriteOptions::default()).await;
    let pending = changed.unwrap().object.status.pending_restart;
    assert_eq!(pending, ["cloudInit.sshAuthorizedKeys"]);
    // The agent was restarted, and the guest was not.
    assert_eq!(heard(&mut proxy).await, ["ssh-ed25519 OLD"]);

    drop(proxy);
    node.power(vm, PowerVerb::Stop).await;
    start(&node, vm).await;
    let mut proxy = connected(&world, vm).await;
    assert_eq!(heard(&mut proxy).await, ["ssh-ed25519 NEW"]);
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
    assert_eq!(up.status.agent, Default::default());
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

    let patch = serde_json::from_value(json!({ "labels": { "tier": "web" } })).unwrap();
    let permit = node.on("vm.patch", vm).await;
    let options = WriteOptions::default();
    node.vms.patch(&permit, patch, options).await.unwrap();
    write.open.notify_one();
    world.host.looked().await;
    let stop = node.vm(vm).await.status.last_stop.unwrap();
    assert_eq!(stop.reason, StopReason::GuestPanic);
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

/// Lets the proxy answer the next request for a stream.
async fn answer_stream(proxy: &mut Proxy, expected: &StreamKind) -> UnixStream {
    let ToBackend::Cmd {
        id,
        cmd: VmmCommand::OpenStream { kind, .. },
        ..
    } = proxy.next().await
    else {
        panic!("not a stream");
    };
    assert_eq!(&kind, expected);
    let result = Ok(Ack::Stream(StreamEnd::Fd { index: 0 }));
    proxy.hand_over(&FromBackend::Ack { id, result }).await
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
        answer_stream(&mut proxy, &kind)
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
        answer_stream(&mut proxy, &kind)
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

    let exec: berth_types::ExecRequest =
        serde_json::from_value(json!({ "argv": ["true"] })).unwrap();
    let refused = node.vms.stream(&permit, StreamRequest::Exec(exec.clone()));
    assert_eq!(refused.await.err().unwrap().code, ProblemCode::Forbidden);
    let permit = node.on("vm.exec", vm).await;
    let kind = StreamKind::Exec(exec.clone());
    let (stream, mut guest) = tokio::join!(
        node.vms.stream(&permit, StreamRequest::Exec(exec)),
        answer_stream(&mut proxy, &kind)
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

#[tokio::test]
async fn a_reset_reaches_the_vmm_and_a_silent_proxy_blocks_nothing() {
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
            assert_eq!(status.phase, VmPhase::Running);
            status.conditions.into_iter().next()
        })
        .await;
    assert_eq!((condition.kind.as_str(), condition.ok), ("control", false));
    let permit = node.on("vm.stop", vm).await;
    let options = PowerOptions::default();
    let stop = node.vms.power(&permit, PowerVerb::Stop, options).await;
    assert_eq!(node.finished(&stop.unwrap()).await.error, None);
    let console = StreamRequest::Console { replay_bytes: 0 };
    let permit = node.on("vm.console", vm).await;
    let refused = node.vms.stream(&permit, console).await.err().unwrap();
    assert_eq!(refused.code, ProblemCode::Conflict);
}
