//! What becomes of a VM that runs and that nobody uses.
#![allow(clippy::unwrap_used)]

mod common;

use roost_api::{
    AgentState, BackupVm, DesiredPower, EventQuery, OpKind, OpState, Operation, Problem,
    ProblemCode, StopReason, Verdict, Vm,
};
use roost_auth::{AllowReason, SystemTask};
use roost_fleet_core::ReserveReply;
use roost_privd_proto::{CoreRequest, HostRequest, UnitVerb};
use roost_service::{Clock, DeleteOptions, PowerOptions, PowerVerb, StreamRequest, WriteOptions};
use roost_spec::VmPhase;
use roost_types::{GuestActivity, Millis, UnixMillis, VmId, VmUse};
use roost_vmm_proto::{
    Ack, AgentEvent, AgentRefusal, BackendError, PortEvent, ToBackend, VmmEvent,
};
use serde_json::{Value, json};

use common::{
    Node, World, create,
    guest::{Guest, IDLE_TIMEOUT, NOBODY, STEP, connected, exec},
    id, is_look, name, roostd_alone,
};

/// How often somebody took the power of a VM or told its VMM to quit.
fn cuts(world: &World) -> usize {
    let requests = world.host.fake.requests();
    let cuts = requests.iter().filter(|request| {
        matches!(
            request,
            HostRequest::Core(CoreRequest::Unit {
                verb: UnitVerb::Stop { .. } | UnitVerb::Kill,
                ..
            })
        )
    });
    cuts.count()
}

/// How often the node decided that nobody uses a VM.
async fn decided(node: &Node) -> usize {
    let reason = AllowReason::System(SystemTask::IdleStop);
    let own = Verdict::Allow { reason };
    let audit = node.audit().await;
    audit.iter().filter(|record| record.verdict == own).count()
}

/// Waits until the node waits for a guest that it has asked.
async fn waits(node: &Node, operation: &Operation) {
    node.eventually("the node waits for the guest", async || {
        let steps = node.now(operation).await.steps;
        steps.iter().any(|step| step.name == "stop").then_some(())
    })
    .await;
}

fn condition(vm: &Vm) -> Option<&str> {
    let mut all = vm.status.conditions.iter();
    let failed = all.find(|condition| condition.kind == OpKind::Stop.key())?;
    Some(&failed.message)
}

async fn ends(node: &Node, vm: VmId) -> StopReason {
    let stop = node.eventually("the end is noted", async || {
        node.vm(vm).await.status.last_stop
    });
    stop.await.reason
}

async fn ask(node: &Node, vm: VmId, what: OpKind) -> Result<Operation, Problem> {
    let verb = match what {
        OpKind::Delete => {
            let permit = node.on("vm.delete", vm).await;
            return node.vms.delete(&permit, DeleteOptions::default()).await;
        }
        OpKind::Start => PowerVerb::Start,
        OpKind::Restart => PowerVerb::Restart,
        OpKind::Reset => PowerVerb::Reset,
        _ => PowerVerb::Stop,
    };
    let permit = node.on(verb.op(), vm).await;
    let options = PowerOptions::default();
    node.vms.power(&permit, verb, options).await
}

/// shows vm.idle on any
#[tokio::test]
async fn a_guest_that_nobody_uses_is_asked_to_shut_down() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::unused(&world, &node).await;
    let vm = guest.vm;
    let id = guest.is_asked().await;
    let operation = guest.idle_stop().await;
    guest.answers(id, Ok(Ack::Done)).await;
    waits(&node, &operation).await;
    // Whoever reads that takes it for the time at which the power is cut.
    let steps = node.now(&operation).await.steps;
    assert!(steps.iter().all(|step| step.gives_up_at.is_none()));
    let status = node.vm(vm).await.status;
    assert_eq!(status.desired_power, DesiredPower::Stopped);
    guest.goes_down().await;
    let ended = node.finished(&operation).await;
    assert_eq!(ended.state, OpState::Succeeded);
    node.settled(vm, VmPhase::Stopped).await;
    world.host.looked().await;
    let status = node.vm(vm).await.status;
    assert_eq!(status.last_stop.unwrap().reason, StopReason::Idle);
    assert_eq!((status.restart_at, status.idle), (None, None));
    guest.passes(IDLE_TIMEOUT).await;
    assert_eq!(node.vm(vm).await.status.phase, VmPhase::Stopped);
    assert_eq!(cuts(&world), 0);
    assert_eq!(decided(&node).await, 1);
}

#[tokio::test]
async fn a_persistent_vm_may_be_unused_for_any_time() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::unused(&world, &node).await;
    node.lives(guest.vm, json!({ "persistent": true })).await;
    guest.goes_unused(Millis(2 * IDLE_TIMEOUT.0)).await;
    assert!(guest.counts().await >= 2 * IDLE_TIMEOUT.0 / 1_000);
    let status = node.vm(guest.vm).await.status;
    assert_eq!(status.phase, VmPhase::Running);
    assert_eq!(status.lock, None);
}

#[tokio::test]
async fn a_guest_that_says_no_goes_on_and_is_asked_less_and_less_often() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::unused(&world, &node).await;
    let vm = guest.vm;
    let mut id = guest.is_asked().await;
    for wait in [1, 2, 4, 8, 16, 32, 64] {
        let operation = guest.idle_stop().await;
        let no = BackendError::agent_refused(AgentRefusal::NotAllowed, "the guest says: not now");
        guest.answers(id, Err(no)).await;
        assert_eq!(node.finished(&operation).await.state, OpState::Failed);
        let now = node.settled(vm, VmPhase::Running).await;
        assert_eq!(now.status.desired_power, DesiredPower::Running);
        assert!(
            condition(&now)
                .unwrap()
                .ends_with("the guest says: not now")
        );
        let waited;
        (waited, id) = guest.asked_after().await;
        let expected = wait * 1_000..=wait * 1_000 + 4 * STEP.0;
        assert!(expected.contains(&(waited.0 + STEP.0)), "{wait}: {waited}");
    }
    let operation = guest.idle_stop().await;
    let no = BackendError::agent_refused(AgentRefusal::NotAllowed, "the guest says: not now");
    guest.answers(id, Err(no)).await;
    node.finished(&operation).await;
    guest.goes_down().await;
    // It did not go down for want of use.
    assert_eq!(ends(&node, vm).await, StopReason::Guest);
    assert_eq!(cuts(&world), 0);
}

/// Its agent looks last, and the report of a login may still be under way.
#[tokio::test]
async fn whoever_logs_in_at_the_last_moment_is_told_to_nobody_as_a_failure() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::unused(&world, &node).await;
    let vm = guest.vm;
    let id = guest.is_asked().await;
    let operation = guest.idle_stop().await;
    let no = BackendError::agent_refused(AgentRefusal::InUse, "somebody is logged in");
    guest.answers(id, Err(no)).await;
    let problem = node.finished(&operation).await.error.unwrap();
    assert_eq!(problem.code, ProblemCode::PreconditionFailed);
    let now = node.settled(vm, VmPhase::Running).await;
    assert_eq!(now.status.desired_power, DesiredPower::Running);
    assert_eq!(condition(&now), None);
    guest.starts_over().await;
}

#[tokio::test]
async fn a_guest_that_hangs_keeps_its_power_and_the_vm_says_how_to_cut_it() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::unused(&world, &node).await;
    let vm = guest.vm;
    let id = guest.is_asked().await;
    let operation = guest.idle_stop().await;
    let silent = BackendError::guest_unresponsive("it does not answer");
    guest.answers(id, Err(silent)).await;
    waits(&node, &operation).await;
    // The node hears all the time that nobody uses it.
    guest.goes_unused(Millis(92_000)).await;
    let ended = node.finished(&operation).await;
    assert_eq!(ended.error.unwrap().code, ProblemCode::Timeout);
    let now = node.settled(vm, VmPhase::Running).await;
    // It may still go down, and then it stays down.
    assert_eq!(now.status.desired_power, DesiredPower::Stopped);
    let says = condition(&now).unwrap();
    assert!(says.contains("roost vm stop --force"), "{says}");
    // Nobody uses it, but it was asked just now.
    guest.starts_over().await;
    guest.goes_unused(Millis(60_000)).await;
    assert_eq!(node.vm(vm).await.status.lock, None);
    assert_eq!(cuts(&world), 0);

    // Whatever it says the next time, it may still go down for the first.
    let id = guest.is_asked().await;
    let operation = guest.idle_stop().await;
    let no = BackendError::agent_refused(AgentRefusal::NotAllowed, "the guest says: not now");
    guest.answers(id, Err(no)).await;
    node.finished(&operation).await;
    guest.goes_down().await;
    let now = node.settled(vm, VmPhase::Stopped).await;
    assert_eq!(ends(&node, vm).await, StopReason::Idle);
    assert_eq!(now.status.restart_at, None);
    node.eventually("nothing is wrong any more", async || {
        condition(&node.vm(vm).await).is_none().then_some(())
    })
    .await;
}

/// A crash would be its end otherwise, because nothing starts a VM that is to be stopped.
#[tokio::test]
async fn a_vm_that_somebody_uses_after_its_guest_did_not_shut_down_is_like_any_other() {
    for how in ["meanwhile", "port", "login"] {
        let world = World::new();
        let node = world.boot().await;
        let mut guest = Guest::unused(&world, &node).await;
        let vm = guest.vm;
        // What was before the question does not count.
        drop(guest.open(exec()).await);
        guest.is_used_by(VmUse::Stream).await;
        guest.hangs(how == "meanwhile").await;
        if how != "meanwhile" {
            let query = EventQuery {
                since: None,
                project: None,
            };
            world.host.looked().await;
            let mut events = node.vms.events(&node.admin(), query).await.unwrap();
            assert_eq!(
                node.vm(vm).await.status.desired_power,
                DesiredPower::Stopped
            );
            if how == "port" {
                guest.ports(PortEvent::Used).await;
            } else {
                let somebody = GuestActivity {
                    logged_in: true,
                    ..NOBODY
                };
                guest.reports(Some(somebody)).await;
            }
            let news = events.recv().await.unwrap();
            assert_eq!(news.message, "runs on, because somebody uses it again");
        }
        let now = node.eventually("it is wanted again", async || {
            let now = node.vm(vm).await;
            (now.status.desired_power == DesiredPower::Running).then_some(now)
        });
        assert_eq!(condition(&now.await), None);
        guest.crashes().await;
        assert_eq!(cuts(&world), 0);
    }
}

/// It goes down for somebody who works in it, and not because nobody uses it.
#[tokio::test]
async fn whoever_starts_a_vm_whose_guest_hangs_may_shut_it_down_from_inside() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::unused(&world, &node).await;
    let vm = guest.vm;
    guest.hangs(false).await;
    let gate = world.host.hold_a_look().await;
    let start = ask(&node, vm, OpKind::Start).await.unwrap();
    assert_eq!(node.finished(&start).await.error, None);
    guest.goes_down().await;
    gate.open.notify_one();
    assert_eq!(ends(&node, vm).await, StopReason::Guest);
    guest.passes(IDLE_TIMEOUT).await;
    assert_eq!(node.vm(vm).await.status.phase, VmPhase::Stopped);
}

/// The guest said yes and hangs, and somebody wants to go on with it.
#[tokio::test]
async fn whoever_resets_a_guest_that_hangs_wants_the_vm_to_run() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::unused(&world, &node).await;
    let vm = guest.vm;
    let id = guest.is_asked().await;
    let operation = guest.idle_stop().await;
    guest.answers(id, Ok(Ack::Done)).await;
    waits(&node, &operation).await;
    guest.passes(Millis(100_000)).await;
    node.finished(&operation).await;
    let resets = async {
        let reset = ask(&node, vm, OpKind::Reset).await.unwrap();
        node.finished(&reset).await
    };
    let hears = async {
        let ToBackend::Cmd { id, .. } = guest.proxy.next().await else {
            panic!("not a command");
        };
        guest.answers(id, Ok(Ack::Done)).await;
    };
    let (reset, ()) = tokio::join!(resets, hears);
    assert_eq!(reset.error, None);
    let now = node.vm(vm).await;
    assert_eq!(now.status.desired_power, DesiredPower::Running);
    assert_eq!(condition(&now), None);
}

/// The node may take its time between the look at the VM and the stop, because it acts on one VM after
/// the other.
#[tokio::test]
async fn whoever_uses_the_vm_before_the_stop_begins_never_hears_of_it() {
    let world = World::new();
    let node = world.boot().await;
    let other = id(&node.create("other", json!({})).await);
    node.settled(other, VmPhase::Running).await;
    world.clock.pass(STEP);
    let mut guest = Guest::unused(&world, &node).await;
    guest.is_nearly_left().await;
    let look = world.host.hold_a_look().await;
    world.host.fake.exit(&other, 1).unwrap();
    // The next one finds that the other VM waits for its restart.
    let next = world.host.hold_next(is_look);
    look.open.notify_one();
    next.reached.notified().await;
    world.clock.pass(STEP);
    let starts_other = world.host.hold_next(is_look);
    next.open.notify_one();
    starts_other.reached.notified().await;
    guest.ports(PortEvent::Used).await;
    node.eventually("the node hears of it", async || {
        let shown = guest.shown().await;
        assert!(shown.unused_seconds >= IDLE_TIMEOUT.0 / 1_000 || shown.last_use.is_some());
        (guest.last_use().await? == VmUse::Port).then_some(())
    })
    .await;
    starts_other.open.notify_one();
    node.settled(other, VmPhase::Running).await;
    world.host.looked().await;
    let all = node.vms.operations(&node.admin()).await.unwrap();
    assert!(all.iter().all(|operation| operation.kind != OpKind::Stop));
}

/// Whatever somebody does after the node has decided and before it asks the guest.
#[tokio::test]
async fn whoever_uses_the_vm_at_the_last_moment_keeps_it() {
    for what in ["stream", "grant", "port", "label", "agent"] {
        let world = World::new();
        let node = world.boot().await;
        let mut guest = Guest::unused(&world, &node).await;
        let vm = guest.vm;
        let gate = guest.is_about_to_be_asked().await;
        let operation = guest.idle_stop().await;
        let mut keeps = None;
        match what {
            "stream" => {
                let permit = node.on("vm.exec", vm).await;
                let refused = node.vms.stream(&permit, exec()).await;
                let refused = refused.map(drop).unwrap_err();
                assert_eq!(refused.code, ProblemCode::Locked);
            }
            "grant" => keeps = Some(node.vms.guest_asks(vm)),
            "label" => drop(node.label(vm, "wanted").await.unwrap()),
            "port" => {
                guest.ports(PortEvent::Used).await;
                node.eventually("the node hears of it", async || {
                    let last = guest.last_use().await?;
                    (last == VmUse::Port).then_some(())
                })
                .await;
            }
            _ => {
                let lost = AgentEvent::lost("it hung up");
                guest.proxy.tell(VmmEvent::Agent(lost)).await;
                node.eventually("the node hears of it", async || {
                    let agent = node.vm(vm).await.status.agent.state;
                    (agent != AgentState::Ready).then_some(())
                })
                .await;
            }
        }
        gate.open.notify_one();
        let ended = node.finished(&operation).await;
        let problem = ended.error.unwrap();
        assert_eq!(problem.code, ProblemCode::PreconditionFailed, "{what}");
        let now = node.vm(vm).await;
        assert_eq!(now.status.phase, VmPhase::Running, "{what}");
        assert_eq!(now.status.desired_power, DesiredPower::Running, "{what}");
        assert_eq!(condition(&now), None, "{what}");
        drop(keeps);
    }
}

/// Both while the guest has not answered yet and while it goes down.
#[tokio::test]
async fn what_somebody_asks_for_takes_the_place_of_an_idle_stop() {
    for (what, has_answered) in [
        (OpKind::Stop, false),
        (OpKind::Stop, true),
        (OpKind::Restart, false),
        (OpKind::Restart, true),
        (OpKind::Delete, false),
        (OpKind::Delete, true),
    ] {
        let world = World::new();
        let node = world.boot().await;
        let mut guest = Guest::unused(&world, &node).await;
        let vm = guest.vm;
        let first = guest.run().await;
        let id = guest.is_asked().await;
        let idle = guest.idle_stop().await;
        if has_answered {
            guest.answers(id, Ok(Ack::Done)).await;
            waits(&node, &idle).await;
        }
        let wanted = ask(&node, vm, what).await.unwrap();
        assert_ne!(wanted.id, idle.id);
        let idle = node.finished(&idle).await.error.unwrap();
        assert_eq!(idle.code, ProblemCode::Conflict);
        assert!(idle.detail.contains(&format!("a {what} took its place")));
        assert_eq!(node.finished(&wanted).await.error, None, "{what}");
        if what == OpKind::Delete {
            assert_eq!(node.vms.list(&node.admin()).await.unwrap(), []);
            continue;
        }
        let now = node.vm(vm).await;
        let restarts = what == OpKind::Restart;
        let power = [DesiredPower::Stopped, DesiredPower::Running][usize::from(restarts)];
        assert_eq!(now.status.desired_power, power);
        assert_eq!(
            now.status.incarnation.is_some_and(|run| run != first),
            restarts
        );
        assert_eq!(now.status.last_stop.unwrap().reason, StopReason::Requested);
    }
}

/// The guest cannot be asked twice, and whoever comes back has to wait for the end.
#[tokio::test]
async fn while_a_guest_shuts_down_nobody_gets_a_stream_or_starts_or_changes_its_vm() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::unused(&world, &node).await;
    let vm = guest.vm;
    let id = guest.is_asked().await;
    let operation = guest.idle_stop().await;
    guest.answers(id, Ok(Ack::Done)).await;
    waits(&node, &operation).await;
    for request in [exec(), StreamRequest::Connect { port: 80 }] {
        let permit = node.on(request.op(), vm).await;
        let refused = node.vms.stream(&permit, request).await;
        let refused = refused.map(drop).unwrap_err();
        assert_eq!(refused.code, ProblemCode::Locked);
        assert!(refused.detail.contains("nobody used the VM"), "{refused}");
        assert!(refused.detail.contains(&operation.id.to_string()));
    }
    assert_eq!(guest.last_use().await, Some(VmUse::Stream));
    let permit = node.on("vm.rename", vm).await;
    let change = node.vms.rename(&permit, name("shop")).await;
    assert_eq!(change.unwrap_err().code, ProblemCode::Locked);
    assert_eq!(guest.last_use().await, Some(VmUse::Change));
    let start = ask(&node, vm, OpKind::Start).await.unwrap_err();
    assert_eq!(start.code, ProblemCode::Locked);
    // Its last words are for whoever wants to know why it does not go down.
    let console = StreamRequest::Console { replay_bytes: 0 };
    drop(guest.open(console).await);
    guest.goes_down().await;
    assert_eq!(node.finished(&operation).await.error, None);
    node.power(vm, PowerVerb::Start).await;
    let now = node.settled(vm, VmPhase::Running).await;
    assert_eq!(now.status.desired_power, DesiredPower::Running);
}

/// It would go as soon as it is down, so this cannot wait for the end of the idle stop.
#[tokio::test]
async fn a_vm_can_be_kept_while_it_shuts_down() {
    for (has_answered, is_applied) in [(false, true), (true, true), (true, false)] {
        let world = World::new();
        let node = world.boot().await;
        let mut guest = Guest::unused(&world, &node).await;
        let vm = guest.vm;
        node.lives(vm, json!({ "keepStoppedSeconds": 0 })).await;
        let id = guest.is_asked().await;
        let operation = guest.idle_stop().await;
        if has_answered {
            guest.answers(id, Ok(Ack::Done)).await;
            waits(&node, &operation).await;
        }
        // The host may have refused an earlier change of the hardware.
        node.rewrite(vm, move |row| {
            row["definition"]["applied"] = json!(is_applied);
        })
        .await;
        let change = async |change| node.patch(vm, change, WriteOptions::default()).await;
        let more = json!({ "persistent": true, "memory": { "mib": 512 } });
        assert_eq!(change(more).await.unwrap_err().code, ProblemCode::Locked);
        change(json!({ "persistent": true })).await.unwrap();
        if !has_answered {
            guest.answers(id, Ok(Ack::Done)).await;
        }
        waits(&node, &operation).await;
        guest.goes_down().await;
        assert_eq!(node.finished(&operation).await.error, None);
        for _ in 0..3 {
            world.host.looked().await;
        }
        let now = node.settled(vm, VmPhase::Stopped).await;
        assert_eq!(now.spec.persistent, Some(true));
        assert_eq!(now.status.last_stop.unwrap().reason, StopReason::Idle);
        assert_eq!(now.status.delete_at, None);
        node.power(vm, PowerVerb::Start).await;
        node.settled(vm, VmPhase::Running).await;
    }
}

/// Where roostd ends in the middle of an idle stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ends {
    BeforeItAsks,
    BeforeTheAnswer,
    WhileTheGuestShutsDown,
}

#[test]
fn an_idle_stop_goes_on_after_a_crash_of_roostd_and_asks_nobody_again() {
    for (ends, goes_down_meanwhile) in [
        (Ends::BeforeItAsks, false),
        (Ends::BeforeTheAnswer, false),
        (Ends::BeforeTheAnswer, true),
        (Ends::WhileTheGuestShutsDown, false),
        (Ends::WhileTheGuestShutsDown, true),
    ] {
        let case = format!("{ends:?}, {goes_down_meanwhile}");
        let world = World::new();
        let (vm, operation) = roostd_alone(async {
            let node = world.boot().await;
            let mut guest = Guest::unused(&world, &node).await;
            if ends == Ends::BeforeItAsks {
                guest.is_about_to_be_asked().await;
                return (guest.vm, guest.idle_stop().await);
            }
            let id = guest.is_asked().await;
            let operation = guest.idle_stop().await;
            if ends == Ends::WhileTheGuestShutsDown {
                guest.answers(id, Ok(Ack::Done)).await;
                waits(&node, &operation).await;
            }
            (guest.vm, operation)
        });
        if goes_down_meanwhile {
            world.host.fake.exit(&vm, 0).unwrap();
        }
        roostd_alone(async {
            let node = world.boot().await;
            if ends == Ends::BeforeItAsks {
                // Nobody knows any more whether somebody uses it.
                let ended = node.finished(&operation).await;
                let problem = ended.error.unwrap();
                assert_eq!(problem.code, ProblemCode::PreconditionFailed);
                let now = node.settled(vm, VmPhase::Running).await;
                assert_eq!(now.status.desired_power, DesiredPower::Running);
                return;
            }
            if !goes_down_meanwhile {
                world.host.looked().await;
                let status = node.vm(vm).await.status;
                assert_eq!(status.lock.unwrap().reason, "idle");
                assert_eq!(status.desired_power, DesiredPower::Stopped);
                world.host.fake.exit(&vm, 0).unwrap();
            }
            assert_eq!(node.finished(&operation).await.error, None, "{case}");
            let status = node.settled(vm, VmPhase::Stopped).await.status;
            assert_eq!(status.desired_power, DesiredPower::Stopped, "{case}");
            assert_eq!(status.last_stop.unwrap().reason, StopReason::Idle, "{case}");
            world.clock.pass(STEP);
            world.host.looked().await;
            assert_eq!(node.vm(vm).await.status.phase, VmPhase::Stopped, "{case}");
        });
        assert_eq!(cuts(&world), 0, "{case}");
    }
}

/// Its spec says that nobody wants it once it is stopped, and an idle stop is one like any other.
#[tokio::test]
async fn a_vm_may_go_as_soon_as_nobody_uses_it() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::unused(&world, &node).await;
    let vm = guest.vm;
    node.lives(vm, json!({ "keepStoppedSeconds": 0 })).await;
    let id = guest.is_asked().await;
    let operation = guest.idle_stop().await;
    guest.answers(id, Ok(Ack::Done)).await;
    waits(&node, &operation).await;
    guest.goes_unused(Millis(60_000)).await;
    assert_eq!(node.vm(vm).await.status.phase, VmPhase::Running);
    assert_eq!(cuts(&world), 0);
    // Whoever only copies the VM does not want it to stay.
    let permit = node.on("vm.backup", vm).await;
    let backup = node.vms.back_up(&permit, BackupVm::default()).await;
    assert_eq!(backup.unwrap_err().code, ProblemCode::Locked);
    let permit = node.on_credentials("vm.clone", vm).await;
    let copy = node.copy(&permit, vm, node.a_clone("copy")).await;
    assert_eq!(copy.unwrap_err().code, ProblemCode::Locked);
    guest.goes_down().await;
    node.eventually("nothing is left", async || {
        let all = node.vms.list(&node.admin()).await.unwrap();
        (all.is_empty() && world.leftovers().is_empty()).then_some(())
    })
    .await;
}

/// Nobody would come back for days, and others need the memory. The host asks nobody when it boots, so
/// it must not start the VM either.
#[test]
fn a_vm_that_was_stopped_as_idle_leaves_its_memory_to_others_until_it_starts() {
    let world = World::new();
    world.host.has_autostart();
    let vm = roostd_alone(async {
        let node = world.boot().await;
        let advert = node.admission.advert().await.unwrap();
        let facts = advert.peek_unverified().unwrap().facts().unwrap();
        let memory = json!({ "mib": facts.capacity.memory.0 / 2 + 1 });
        let second = create("second", json!({ "memory": memory }));
        let fits = async || {
            let reply = node.reserve(node.new_id(), &second).await.unwrap();
            matches!(reply, ReserveReply::Reserved(_))
        };
        let with_host = json!({
            "memory": memory,
            "autostart": { "enabled": true, "order": 1 },
        });
        let mut guest = Guest::unused_with(&world, &node, with_host).await;
        let vm = guest.vm;
        assert!(world.host.starts_with_host(vm));
        let id = guest.is_asked().await;
        let operation = guest.idle_stop().await;
        guest.answers(id, Ok(Ack::Done)).await;
        waits(&node, &operation).await;
        world.host.looked().await;
        assert!(!fits().await, "it still runs");
        guest.goes_down().await;
        node.finished(&operation).await;
        node.eventually("the memory is free", async || fits().await.then_some(()))
            .await;
        assert!(!world.host.starts_with_host(vm));
        let refused = ask(&node, vm, OpKind::Start).await.unwrap_err();
        assert_eq!(refused.code, ProblemCode::NoCapacity);
        // The reservation lapses.
        world.clock.pass(Millis(16_000));
        node.power(vm, PowerVerb::Start).await;
        assert!(!fits().await);
        node.eventually("it starts with its host again", async || {
            world.host.starts_with_host(vm).then_some(())
        })
        .await;
        let Guest { proxy, .. } = guest;
        drop(proxy);
        let proxy = connected(&world, vm).await;
        let mut guest = Guest {
            world: &world,
            node: &node,
            vm,
            proxy,
        };
        guest.tell_all().await;
        let id = guest.is_asked().await;
        guest.answers(id, Ok(Ack::Done)).await;
        guest.goes_down().await;
        node.eventually("the host does not start it", async || {
            (!world.host.starts_with_host(vm)).then_some(())
        })
        .await;
        vm
    });
    world.host.reboot(&[vm]);
    roostd_alone(async {
        let node = world.boot().await;
        world.host.looked().await;
        let status = node.vm(vm).await.status;
        assert_eq!(status.phase, VmPhase::Stopped);
        assert_eq!(status.last_stop.unwrap().reason, StopReason::Idle);
        assert!(!world.host.starts_with_host(vm));
    });
}

/// Whoever needs a VM that was stopped as idle starts it again, but not one that is to stay down.
#[tokio::test]
async fn a_vm_that_somebody_stops_after_an_idle_stop_is_one_that_somebody_stopped() {
    for has_room in [true, false] {
        let world = World::new();
        world.host.has_autostart();
        let node = world.boot().await;
        let advert = node.admission.advert().await.unwrap();
        let facts = advert.peek_unverified().unwrap().facts().unwrap();
        let memory = json!({ "mib": facts.capacity.memory.0 / 2 + 1 });
        let fits = async || {
            let another = create("other", json!({ "memory": memory }));
            let reply = node.reserve(node.new_id(), &another).await.unwrap();
            matches!(reply, ReserveReply::Reserved(_))
        };
        let with_host = json!({ "memory": memory, "autostart": { "enabled": true } });
        let mut guest = Guest::unused_with(&world, &node, with_host).await;
        let vm = guest.vm;
        let id = guest.is_asked().await;
        let operation = guest.idle_stop().await;
        guest.answers(id, Ok(Ack::Done)).await;
        waits(&node, &operation).await;
        guest.goes_down().await;
        node.finished(&operation).await;
        for _ in 0..2 {
            world.host.looked().await;
        }
        let before = node.vm(vm).await.status.last_stop.unwrap();
        assert_eq!(before.reason, StopReason::Idle);
        assert!(!world.host.starts_with_host(vm));
        if !has_room {
            assert!(fits().await);
        }
        node.power(vm, PowerVerb::Stop).await;
        for _ in 0..2 {
            world.host.looked().await;
        }
        let status = node.vm(vm).await.status;
        let stop = status.last_stop.unwrap();
        assert_eq!(stop.reason, StopReason::Requested);
        assert_eq!((stop.incarnation, stop.at), (before.incarnation, before.at));
        assert_eq!(status.desired_power, DesiredPower::Stopped);
        assert_eq!(node.activity(vm).await.unwrap()["endWasWanted"], true);
        assert_eq!(world.host.starts_with_host(vm), has_room);
        // Each time, what was set aside for the other one lapses.
        world.clock.pass(Millis(16_000));
        assert_eq!(fits().await, !has_room);
        world.clock.pass(Millis(16_000));
        node.power(vm, PowerVerb::Start).await;
        node.settled(vm, VmPhase::Running).await;
    }
}

/// shows vm.idle on any
#[tokio::test]
async fn a_vm_that_crashes_and_that_nobody_uses_stays_down() {
    for wants_it in [false, true] {
        let world = World::new();
        world.host.has_autostart();
        let node = world.boot().await;
        let with_host = json!({
            "autostart": { "enabled": true },
            "cloudInit": { "userData": "#!/bin/sh" },
        });
        let mut guest = Guest::unused_with(&world, &node, with_host).await;
        let vm = guest.vm;
        // Nobody asked for the end of its last run, so it is kept for a week all the same.
        node.lives(vm, json!({ "keepStoppedSeconds": 0 })).await;
        if !wants_it {
            // A start by roostd is no use.
            guest.goes_unused(Millis(60_000)).await;
            guest.crashes().await;
            guest.tell_all().await;
            assert!(guest.shown().await.unused_seconds >= 60);
        }
        guest.is_nearly_left().await;
        let run = guest.run().await;
        world.host.fake.exit(&vm, 1).unwrap();
        node.eventually("it waits for its restart", async || {
            node.vm(vm).await.status.restart_at.map(drop)
        })
        .await;
        let mut gate = world.host.hold_a_look().await;
        while decided(&node).await == 0 {
            world.clock.pass(STEP);
            let next = world.host.hold_next(is_look);
            gate.open.notify_one();
            next.reached.notified().await;
            gate = next;
        }
        if wants_it {
            // There is nothing to connect to yet, but somebody waits for the VM.
            let permit = node.on(exec().op(), vm).await;
            assert!(node.vms.stream(&permit, exec()).await.is_err());
        }
        gate.open.notify_one();
        if wants_it {
            node.eventually("the VM is up again", async || {
                let status = node.vm(vm).await.status;
                (status.incarnation.is_some_and(|now| now != run)).then_some(())
            })
            .await;
            continue;
        }
        node.eventually("the VM stays down", async || {
            let wanted = node.vm(vm).await.status.desired_power;
            (wanted == DesiredPower::Stopped).then_some(())
        })
        .await;
        for _ in 0..5 {
            world.clock.pass(STEP);
            world.host.looked().await;
        }
        let status = node.vm(vm).await.status;
        assert_eq!(status.phase, VmPhase::Stopped);
        assert_eq!((status.restart_at, status.lock), (None, None));
        let stop = status.last_stop.unwrap();
        assert_eq!((stop.reason, stop.incarnation), (StopReason::Crashed, run));
        let all = node.vms.operations(&node.admin()).await.unwrap();
        assert!(all.iter().all(|op| op.kind != OpKind::Stop));
        let permit = node.on("vm.rename", vm).await;
        node.vms.rename(&permit, name("shop")).await.unwrap();
        world.host.looked().await;
        assert!(!world.host.starts_with_host(vm), "a change claims nothing");
        node.power(vm, PowerVerb::Start).await;
        node.settled(vm, VmPhase::Running).await;
    }
}

/// The host has only the record of the run before, so the node never learns how this one ended. The
/// decision must not wait for that.
#[tokio::test]
async fn a_vm_that_nobody_uses_stays_down_also_if_nobody_wrote_down_how_it_ended() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::unused(&world, &node).await;
    let vm = guest.vm;
    guest.crashes().await;
    guest.tell_all().await;
    guest.is_nearly_left().await;
    world.host.vanishes(vm);
    for _ in 0..10 {
        world.clock.pass(STEP);
        world.host.looked().await;
    }
    let status = node.vm(vm).await.status;
    assert_eq!(status.desired_power, DesiredPower::Stopped);
    assert_eq!(decided(&node).await, 1);
}

/// A VM that never got as far as a run holds memory like any other that is to run.
#[tokio::test]
async fn a_vm_whose_starts_fail_gives_its_memory_back_once_nobody_wants_it() {
    let world = World::new();
    let node = world.boot().await;
    let advert = node.admission.advert().await.unwrap();
    let facts = advert.peek_unverified().unwrap().facts().unwrap();
    let memory = json!({ "mib": facts.capacity.memory.0 / 2 + 1 });
    let spec = json!({
        "memory": memory,
        "runStrategy": "manual",
        "autostart": { "enabled": true },
    });
    world.host.has_autostart();
    let vm = id(&node.create("web", spec).await);
    world.host.refuses_to_start(100);
    let permit = node.on("vm.start", vm).await;
    let start = (node.vms).power(&permit, PowerVerb::Start, PowerOptions::default());
    let start = node.finished(&start.await.unwrap()).await;
    assert!(start.error.is_some());
    let timers = json!({
        "idleTimeoutSeconds": IDLE_TIMEOUT.0 / 1_000,
        "keepStoppedSeconds": 3_600,
        "runStrategy": "always",
    });
    node.lives(vm, timers).await;
    world.host.looked().await;
    assert!(world.host.starts_with_host(vm));
    let fits = async || {
        let another = create("other", json!({ "memory": memory }));
        let reply = node.reserve(node.new_id(), &another).await.unwrap();
        matches!(reply, ReserveReply::Reserved(_))
    };
    assert!(!fits().await);
    let gate = world.host.hold_next(|request| {
        let HostRequest::Core(CoreRequest::SetAutostart { autostart, .. }) = request else {
            return false;
        };
        autostart.is_none()
    });
    let passes = async {
        // The count stands still during each start.
        for _ in 0..2 * IDLE_TIMEOUT.0 / STEP.0 {
            world.clock.pass(STEP);
            world.host.looked().await;
        }
    };
    tokio::select! {
        () = gate.reached.notified() => {}
        () = passes => panic!("the node goes on with it"),
    }
    // A host that boots now asks nobody, so others may have the memory only after this.
    let power = async || node.vm(vm).await.status.desired_power;
    assert_eq!(power().await, DesiredPower::Running);
    let other = "rerunOnFailure";
    let change = move |row: &mut Value| {
        row["definition"]["spec"]["runStrategy"] = json!(other);
    };
    node.rewrite(vm, change).await;
    gate.open.notify_one();
    node.eventually("the VM stays down", async || {
        (power().await == DesiredPower::Stopped).then_some(())
    })
    .await;
    assert!(fits().await);
    assert!(!world.host.starts_with_host(vm));
    let spec = node.definition(vm).await["spec"].take();
    assert_eq!(spec["runStrategy"], other, "what changed meanwhile stays");
}

#[tokio::test]
async fn a_vm_says_when_it_would_be_stopped_and_when_it_would_be_deleted() {
    let world = World::new();
    let node = world.boot().await;
    let mut guest = Guest::unused(&world, &node).await;
    let vm = guest.vm;
    let stop_at = async || node.vm(vm).await.status.idle.unwrap().stop_at;
    let delete_at = async || node.vm(vm).await.status.delete_at;
    guest.goes_unused(STEP).await;
    let shown = guest.shown().await;
    let left = IDLE_TIMEOUT.0 - shown.unused_seconds * 1_000;
    let at = shown.stop_at.unwrap();
    // It shows the count in whole seconds.
    let is_about = |a: UnixMillis, b: UnixMillis| a.0.abs_diff(b.0) < 2_000;
    assert!(is_about(at, world.clock.now().after(Millis(left))));
    guest.goes_unused(Millis(5 * STEP.0)).await;
    let later = stop_at().await.unwrap();
    assert!(is_about(later, at), "it is no later because of time alone");
    let open = guest.open(exec()).await;
    assert_eq!(stop_at().await, None);
    drop(open);
    guest.goes_unused(STEP).await;
    let later = node.eventually("the stream is closed", async || stop_at().await);
    assert!(later.await > at);
    node.lives(vm, json!({ "persistent": true })).await;
    assert_eq!(stop_at().await, None);
    let timers = json!({ "idleTimeoutSeconds": 300, "keepStoppedSeconds": 3_600 });
    node.lives(vm, timers).await;
    assert_eq!(delete_at().await, None, "it runs");

    let id = guest.is_asked().await;
    let operation = guest.idle_stop().await;
    assert_eq!(stop_at().await, None, "that is under way");
    guest.answers(id, Ok(Ack::Done)).await;
    guest.goes_down().await;
    node.finished(&operation).await;
    let first = node
        .eventually("the VM says when it goes", async || delete_at().await)
        .await;
    let hour = world.clock.now().after(Millis(3_600_000));
    assert!(is_about(first, hour));
    for _ in 0..5 {
        world.clock.pass(STEP);
        world.host.looked().await;
    }
    assert!(is_about(delete_at().await.unwrap(), first));
    let permit = node.on("vm.rename", vm).await;
    node.vms.rename(&permit, name("shop")).await.unwrap();
    world.host.looked().await;
    assert!(delete_at().await.unwrap() > first);
    node.power(vm, PowerVerb::Start).await;
    assert_eq!(delete_at().await, None);
}
