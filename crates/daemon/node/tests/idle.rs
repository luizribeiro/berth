//! For how long nobody has used a VM, as its node counts it.
#![allow(clippy::unwrap_used)]

mod common;

use roost_api::{EventQuery, PatchVm, PutVm, StreamChannel};
use roost_privd_proto::{CoreRequest, HostRequest, UnitVerb};
use roost_service::{PowerOptions, PowerVerb, StreamFrame, StreamRequest, WriteOptions};
use roost_types::{GuestActivity, Millis, VmUse};
use roost_vmm_proto::{
    AgentEvent, BackendError, CloseReason, FromBackend, PauseReason, PortEvent, RunState,
    ToBackend, VmmEvent,
};
use serde_json::json;
use tokio::io::AsyncReadExt;

use common::{
    Proxy, World,
    guest::{Guest, NOBODY, STEP, connected, exec},
    id, is_look,
};

/// shows vm.idle on any
#[tokio::test]
async fn the_count_goes_on_only_while_the_node_knows_that_nobody_is_there() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::start(&world, &node, json!({})).await;
    guest.stands_still("no connection to the VM").await;
    guest.is_in(RunState::Running).await;
    guest.stands_still("is not ready").await;
    guest.ready().await;
    guest.stands_still("has not told lately").await;
    guest.reports(None).await;
    guest.stands_still("cannot tell whether").await;
    guest.reports(Some(NOBODY)).await;
    guest.stands_still("uses the network").await;
    guest.ports(PortEvent::Watched).await;
    guest.stands_still("less than two minutes").await;
    assert_eq!(guest.shown().await.unused_seconds, 0);
    guest.passes(Millis(120_000)).await;
    // By now the report is too old.
    guest.stands_still("has not told lately").await;
    guest.reports(Some(NOBODY)).await;
    let mut unused = guest.counts().await;

    let paused = RunState::Paused {
        reason: PauseReason::GuestSuspended,
    };
    let lost = VmmEvent::ControlLost {
        reason: CloseReason::PeerClosed,
    };
    let gone = VmmEvent::Agent(AgentEvent::lost("it hung up"));
    for (event, why) in [
        (VmmEvent::State(paused), "is paused"),
        (lost, "no connection to the VM"),
        (gone, "is not ready"),
    ] {
        let is_gone = matches!(event, VmmEvent::Agent(_));
        guest.proxy.tell(event).await;
        guest.stands_still(why).await;
        guest.is_in(RunState::Running).await;
        if is_gone {
            guest.ready().await;
            // What it told before it was gone does not count any more.
            guest.stands_still("has not told lately").await;
        }
        guest.reports(Some(NOBODY)).await;
        // Nobody used it meanwhile, for all that the node can tell.
        let before = unused;
        unused = guest.counts().await;
        assert!(unused >= before + 12, "{why}: {before} {unused}");
    }
    assert_eq!(guest.last_use().await, None);
}

/// Nobody can come over a network that it does not have.
#[tokio::test]
async fn a_vm_without_a_card_needs_nobody_to_watch_its_ports() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::start(&world, &node, json!({ "nics": {} })).await;
    guest.is_in(RunState::Running).await;
    guest.ready().await;
    guest.reports(Some(NOBODY)).await;
    guest.counts().await;
}

#[tokio::test]
async fn whoever_uses_the_guest_starts_the_count_over() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::quiet(&world, &node).await;
    guest.counts().await;
    guest.ports(PortEvent::Used).await;
    guest.is_used_by(VmUse::Port).await;
    guest.counts().await;
    for (logged_in, inhibited, by) in [(true, false, VmUse::Login), (false, true, VmUse::Inhibitor)]
    {
        let activity = GuestActivity {
            logged_in,
            inhibited,
        };
        guest.reports(Some(activity)).await;
        guest.is_used_by(by).await;
        guest.stays_in_use_by(by).await;
        guest.reports(Some(NOBODY)).await;
        guest.counts().await;
        assert_eq!(guest.last_use().await, Some(by));
    }
}

#[tokio::test]
async fn a_stream_is_use_for_as_long_as_it_is_open() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::quiet(&world, &node).await;
    for request in [exec(), StreamRequest::Connect { port: 80 }] {
        guest.counts().await;
        let (stream, inside) = guest.open(request).await;
        guest.stays_in_use_by(VmUse::Stream).await;
        // Whatever else the node knows or does not.
        guest.reports(None).await;
        guest.stays_in_use_by(VmUse::Stream).await;
        guest.reports(Some(NOBODY)).await;
        drop(inside);
        guest.counts().await;
        drop(stream);
    }
}

/// The guest is a runner that waits for a worker.
#[tokio::test]
async fn a_guest_that_waits_for_what_a_grant_gives_it_uses_its_vm() {
    let world = World::new();
    let node = world.boot().await;
    let guest = Guest::quiet(&world, &node).await;
    guest.counts().await;
    let (first, second) = (node.vms.guest_asks(guest.vm), node.vms.guest_asks(guest.vm));
    guest.stays_in_use_by(VmUse::Grant).await;
    drop(first);
    guest.stays_in_use_by(VmUse::Grant).await;
    drop(second);
    guest.counts().await;
}

/// Whoever tries wants the VM. Nothing stays open, or it would never be idle again.
#[tokio::test]
async fn a_stream_that_does_not_come_about_counts_once() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::quiet(&world, &node).await;
    guest.counts().await;
    let permit = node.on("vm.exec", guest.vm).await;
    let refuses = async {
        let ToBackend::Cmd { id, .. } = guest.proxy.next().await else {
            panic!("not a command");
        };
        let result = Err(BackendError::guest_unresponsive("it does not answer"));
        guest.proxy.send(&FromBackend::Ack { id, result }).await;
    };
    let (stream, ()) = tokio::join!(node.vms.stream(&permit, exec()), refuses);
    assert!(stream.is_err());
    guest.is_used_by(VmUse::Stream).await;
    guest.counts().await;
}

#[tokio::test]
async fn a_console_is_use_only_when_somebody_types() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::quiet(&world, &node).await;
    let request = StreamRequest::Console { replay_bytes: 0 };
    let (stream, mut inside) = guest.open(request).await;
    guest.counts().await;
    assert_eq!(guest.last_use().await, None);
    for (channel, data, counts) in [
        (
            StreamChannel::Control,
            &br#"{"t":"resize","c":{"cols":80,"rows":24}}"#[..],
            false,
        ),
        (StreamChannel::Stdin, b"root", true),
    ] {
        let data = data.to_vec().into();
        let frame = StreamFrame { channel, data };
        stream.input.send(frame).await.unwrap();
        if counts {
            let mut typed = [0; 4];
            inside.read_exact(&mut typed).await.unwrap();
            assert_eq!(&typed, b"root");
            guest.is_used_by(VmUse::Console).await;
        }
        guest.counts().await;
    }
}

#[tokio::test]
async fn a_connection_that_was_lost_starts_the_count_over() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::quiet(&world, &node).await;
    guest.ports(PortEvent::Used).await;
    guest.is_used_by(VmUse::Port).await;
    guest.counts().await;
    let Guest { vm, proxy, .. } = guest;
    drop(proxy);
    tokio::time::pause();
    let proxy = connected(&world, vm).await;
    tokio::time::resume();
    let mut guest = Guest {
        world: &world,
        node: &node,
        vm,
        proxy,
    };
    // The proxy says again what it knows, and until then nothing holds that it said before.
    guest.is_in(RunState::Running).await;
    // At once, and not only after half a minute: a proxy that was started again has forgotten what
    // the one before it heard.
    let idle = guest.cannot_tell("is not ready").await;
    assert!(idle.unused_seconds < 12, "{idle:?}");
    // It is still the last use that the node knows of.
    assert_eq!(idle.last_use.map(|last| last.by), Some(VmUse::Port));
    guest.stands_still("is not ready").await;
    guest.ready().await;
    guest.stands_still("has not told lately").await;
    guest.reports(Some(NOBODY)).await;
    guest.stands_still("uses the network").await;
    guest.ports(PortEvent::Watched).await;
    guest.stands_still("less than two minutes").await;
    assert_eq!(guest.shown().await.unused_seconds, 0);
}

#[tokio::test]
async fn a_vm_of_another_version_of_roost_is_never_idle() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    let reason = CloseReason::Protocol("this endpoint speaks version 1.0".into());
    Proxy::refuse(&world, reason).await;
    node.eventually("the VM is a foreign one", async || {
        let still = node.vm(vm).await.status.idle?.stands_still?;
        still.contains("another version of roost").then_some(())
    })
    .await;
    world.clock.pass(Millis(3_600_000));
    world.host.looked().await;
    let idle = node.vm(vm).await.status.idle.unwrap();
    assert_eq!(idle.unused_seconds, 0);
}

/// Otherwise a VM that crashes over and over would never be idle.
#[tokio::test]
async fn only_somebody_who_starts_a_vm_uses_it() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::quiet(&world, &node).await;
    let vm = guest.vm;
    guest.counts().await;
    let before = guest.counts().await;
    guest.crashes().await;
    guest.tell_all().await;
    let after = guest.counts().await;
    // Both what it had before and what is new.
    assert!(before >= 36 && after >= before + 24, "{before} {after}");
    assert_eq!(guest.last_use().await, None);

    let permit = node.on("vm.start", vm).await;
    let options = PowerOptions::default();
    let start = node.vms.power(&permit, PowerVerb::Start, options).await;
    assert_eq!(node.finished(&start.unwrap()).await.error, None);
    guest.is_used_by(VmUse::Change).await;

    // Down, it is not there to be used.
    node.power(vm, PowerVerb::Stop).await;
    node.eventually("the node saw that it is down", async || {
        let idle = node.vm(vm).await.status.idle;
        idle.is_none().then_some(())
    })
    .await;
}

/// Whoever used the VM meanwhile may have gone with that run.
#[tokio::test]
async fn a_vm_that_went_down_while_the_node_did_not_hear_of_it_starts_over() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::quiet(&world, &node).await;
    let before = guest.counts().await;
    // Its new proxy never says that anybody watches the ports.
    guest.crashes().await;
    guest.is_in(RunState::Running).await;
    guest.ready().await;
    guest.reports(Some(NOBODY)).await;
    guest.cannot_tell("uses the network").await;
    assert!(guest.shown().await.unused_seconds >= before);
    guest.half_a_minute_passes().await;
    guest.crashes().await;
    guest.starts_over().await;

    guest.tell_all().await;
    guest.counts().await;
    let Guest { vm, proxy, .. } = guest;
    drop(proxy);
    let idle = async || node.vm(vm).await.status.idle.unwrap();
    while idle().await.stands_still.is_none() {
        world.host.looked().await;
    }
    for _ in 0..9 {
        world.clock.pass(STEP);
        world.host.looked().await;
    }
    world.host.fake.exit(&vm, 1).unwrap();
    let down = node.eventually("the VM waits for its restart", async || {
        let status = node.vm(vm).await.status;
        status.restart_at.and(status.idle)
    });
    let idle = down.await;
    assert!(idle.unused_seconds < 12, "{idle:?}");
}

/// The node was not connected yet when somebody used a port.
#[tokio::test]
async fn an_earlier_use_that_the_proxy_knows_of_starts_the_count_over() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::quiet(&world, &node).await;
    guest.counts().await;
    guest.crashes().await;
    guest.is_in(RunState::Running).await;
    guest.ports(PortEvent::Watched).await;
    assert!(guest.shown().await.unused_seconds >= 24);
    guest.ports(PortEvent::UsedBefore).await;
    guest.starts_over().await;
    // Nobody knows when that was.
    assert_eq!(guest.last_use().await, None);
}

/// The node starts the VM by itself, and somebody who wants the same only waits for that.
#[tokio::test]
async fn whoever_joins_a_start_uses_the_vm() {
    let world = World::new();
    let node = world.boot().await;
    let guest = Guest::quiet(&world, &node).await;
    guest.counts().await;
    let is_start = |request: &HostRequest| {
        let verb = UnitVerb::Start;
        matches!(request, HostRequest::Core(CoreRequest::Unit { verb: is, .. }) if *is == verb)
    };
    let own = world.host.hold_next(is_start);
    let vm = guest.vm;
    world.host.fake.exit(&vm, 1).unwrap();
    node.eventually("the VM waits for its restart", async || {
        node.vm(vm).await.status.restart_at.map(drop)
    })
    .await;
    world.clock.pass(Millis(2_000));
    own.reached.notified().await;
    assert_eq!(guest.last_use().await, None);
    let own_start = node.vm(vm).await.status.lock.unwrap().operation;
    let permit = node.on("vm.start", vm).await;
    let options = PowerOptions::default();
    let joined = node.vms.power(&permit, PowerVerb::Start, options).await;
    assert_eq!(joined.unwrap().id, own_start);
    assert_eq!(guest.last_use().await, Some(VmUse::Change));
    own.open.notify_one();
}

/// The guest has the card until it restarts, so somebody can still come over it.
#[tokio::test]
async fn a_card_that_the_vm_is_to_lose_still_counts() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::start(&world, &node, json!({ "nics": { "lan": {} } })).await;
    guest.is_in(RunState::Running).await;
    guest.ready().await;
    guest.reports(Some(NOBODY)).await;
    guest.stands_still("uses the network").await;
    let none = json!({ "nics": { "lan": null } });
    let patched = node.patch(guest.vm, none, WriteOptions::default()).await;
    assert!(patched.unwrap().changed);
    assert!(node.vm(guest.vm).await.spec.nics.unwrap().is_empty());
    guest.stands_still("uses the network").await;
}

/// Whoever decides about an idle stop meanwhile has to see it, however little the node knows of the
/// VM by then.
#[tokio::test]
async fn a_stream_counts_before_the_node_looks_at_the_vm() {
    let world = World::new();
    let node = world.boot().await;
    let guest = Guest::quiet(&world, &node).await;
    guest.counts().await;
    let permit = node.on("vm.exec", guest.vm).await;
    // The next question can only be that of the stream then.
    let look = world.host.hold_a_look().await;
    let question = world.host.hold_next(is_look);
    let used = tokio::select! {
        _ = node.vms.stream(&permit, exec()) => panic!("it asked nothing"),
        used = async {
            question.reached.notified().await;
            guest.last_use().await
        } => used,
    };
    assert_eq!(used, Some(VmUse::Stream));
    look.open.notify_one();
}

#[tokio::test]
async fn whoever_changes_a_vm_uses_it_and_whoever_repeats_that_does_not() {
    let world = World::new();
    let node = world.boot().await;
    let guest = Guest::quiet(&world, &node).await;
    let vm = guest.vm;
    let options = WriteOptions::default;
    let longer = json!({ "stop": { "gracefulTimeoutSeconds": 30 } });
    guest.counts().await;
    assert!(
        node.patch(vm, longer.clone(), options())
            .await
            .unwrap()
            .changed
    );
    guest.is_used_by(VmUse::Change).await;
    let first = guest.shown().await.last_use;
    guest.counts().await;
    assert!(!node.patch(vm, longer, options()).await.unwrap().changed);
    let there = node.vm(vm).await;
    let same = PutVm {
        labels: there.metadata.labels.clone(),
        spec: there.spec.clone(),
    };
    let permit = node.on("vm.put", vm).await;
    let put = node.vms.put(&permit, same, options()).await;
    assert!(!put.unwrap().changed);
    let dry_run = WriteOptions {
        dry_run: true,
        ..options()
    };
    let shorter = json!({ "stop": { "gracefulTimeoutSeconds": 20 } });
    assert!(node.patch(vm, shorter, dry_run).await.unwrap().changed);
    assert_eq!(guest.shown().await.last_use, first);
    assert!(guest.counts().await >= 24);

    // Also what is only in the record and needs no operation.
    let permit = node.on("vm.patch", vm).await;
    let labels = PatchVm {
        switch_backend: None,
        labels: Some(serde_json::from_value(json!({ "is": "mine" })).unwrap()),
        spec: None,
    };
    node.vms.patch(&permit, labels, options()).await.unwrap();
    guest.starts_over().await;
    assert_ne!(guest.shown().await.last_use, first);
}

/// A change can take a while, and what the VM is used for then says nothing about later.
#[tokio::test]
async fn the_count_stands_still_while_an_operation_works_on_the_vm() {
    let world = World::new();
    let node = world.boot().await;
    let guest = Guest::quiet(&world, &node).await;
    guest.counts().await;
    let is_apply =
        |request: &HostRequest| matches!(request, HostRequest::Core(CoreRequest::Apply { .. }));
    let gate = world.host.hold_next(is_apply);
    let smaller = json!({ "memory": { "mib": 512 } });
    let changes = node.patch(guest.vm, smaller, WriteOptions::default());
    let during = async {
        gate.reached.notified().await;
        guest.stands_still("an operation on the VM").await;
        assert_eq!(guest.last_use().await, Some(VmUse::Change));
        gate.open.notify_one();
    };
    let (changed, ()) = tokio::join!(changes, during);
    changed.unwrap();
    guest.starts_over().await;
    guest.counts().await;
}

/// Whoever compares versions or follows events would hear of it all the time.
#[tokio::test]
async fn the_count_is_neither_a_change_nor_an_event() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::quiet(&world, &node).await;
    let query = EventQuery {
        since: None,
        project: None,
    };
    let admin = node.admin();
    let mut events = node.vms.events(&admin, query).await.unwrap();
    let before = node.vm(guest.vm).await.metadata;
    guest.counts().await;
    guest.ports(PortEvent::Used).await;
    guest.is_used_by(VmUse::Port).await;
    guest.ports(PortEvent::Watched).await;
    guest.counts().await;
    assert_eq!(node.vm(guest.vm).await.metadata, before);
    assert!(events.try_recv().is_err());
}
