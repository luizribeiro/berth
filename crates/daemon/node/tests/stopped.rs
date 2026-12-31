//! What becomes of a stopped VM that does not stay for good.
#![allow(clippy::unwrap_used)]

mod common;

use std::{
    collections::{BTreeMap, BTreeSet},
    panic::resume_unwind,
    sync::Mutex,
    thread,
};

use roost_api::{
    DesiredPower, EventQuery, OpKind, OpState, ProblemCode, PutVm, SnapshotVm, Step, Verdict,
};
use roost_auth::{AllowReason, Privilege, SystemTask};
use roost_caps::Cap;
use roost_host::HostEffects;
use roost_privd_proto::{
    CoreRequest, HostRefusal, HostRequest, RefusalKind, StorageRequest, UnitVerb, VolumeOp,
};
use roost_service::{Clock, DeleteOptions, NodeConfig, PowerOptions, PowerVerb, WriteOptions};
use roost_spec::VmPhase;
use roost_types::{Labels, Manager, Millis, Name, VmId};
use roost_vmm_proto::{Ack, Hint, StopCause, StopMode, VmmEvent};
use serde_json::{Value, json};

use common::{
    Node, World,
    guest::{Guest, IDLE_TIMEOUT, connected, exec, poweroff},
    id, is_look, killed_everywhere, name, roostd_alone,
};

/// The most that one look adds.
const STEP: Millis = Millis(5_000);
const MINUTE: Millis = Millis(60_000);
const HOUR: Millis = Millis(3_601_000);

/// Time passes while the node goes on looking at its VMs.
async fn passes(world: &World, time: Millis) {
    for _ in 0..time.0.div_ceil(STEP.0) {
        world.clock.pass(STEP);
        world.host.looked().await;
    }
}

/// What keeps a VM for a week however it ended.
const WEEK: u64 = 604_800;

/// An ephemeral VM that runs, and that nothing starts again when it ends.
async fn runs(node: &Node, called: &str, keep_stopped: u64) -> VmId {
    let spec = json!({ "runStrategy": "manual" });
    let vm = id(&node.create(called, spec).await);
    node.power(vm, PowerVerb::Start).await;
    node.settled(vm, VmPhase::Running).await;
    let timers = json!({ "keepStoppedSeconds": keep_stopped, "idleTimeoutSeconds": 3600 });
    node.lives(vm, timers).await;
    vm
}

async fn stopped(node: &Node, called: &str) -> VmId {
    let vm = runs(node, called, WEEK).await;
    node.power(vm, PowerVerb::Stop).await;
    vm
}

/// In how many seconds the VM goes if nobody does anything.
async fn goes_in(world: &World, node: &Node, vm: VmId) -> u64 {
    passes(world, STEP).await;
    let goes_at = node.vm(vm).await.status.delete_at.unwrap();
    (goes_at.0 - world.clock.now().0) / 1_000
}

/// The names of the VMs that there are.
async fn there(node: &Node) -> BTreeSet<String> {
    let all = node.vms.list(&node.admin()).await.unwrap().into_iter();
    all.map(|vm| vm.metadata.name.to_string()).collect()
}

/// How often the node decided that a VM was stopped for long enough.
async fn reaped(node: &Node) -> usize {
    let reason = AllowReason::System(SystemTask::StoppedReaper);
    let own = Verdict::Allow { reason };
    let audit = node.audit().await;
    audit.iter().filter(|record| record.verdict == own).count()
}

async fn is_gone(node: &Node, called: &str) {
    node.eventually("the VM is gone", async || {
        (!there(node).await.contains(called)).then_some(())
    })
    .await;
}

fn named<'a>(names: impl IntoIterator<Item = &'a str>) -> BTreeSet<String> {
    names.into_iter().map(str::to_owned).collect()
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
        assert_eq!(node.stopped_for(vm).await, Some(Millis(0)));
        passes(&world, Millis(90_000)).await;
        let count = node.stopped_for(vm).await.unwrap();
        assert!((5 * MINUTE.0..=6 * MINUTE.0).contains(&count.0), "{count}");
        assert_eq!(node.stopped_for(stays).await, Some(Millis(0)));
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

/// The names of the VMs of which there was an event that they are to go, in the order of the events.
/// Forgets the events before.
async fn told(node: &Node, seen: &mut u64) -> Vec<String> {
    let since = *seen;
    let events = node
        .deps
        .store
        .read(move |tx| tx.events_since(since, 1_000));
    let events = events.await.unwrap();
    *seen = events.last().map_or(since, |event| event.seq);
    let mut told = Vec::new();
    for event in events {
        if let Some((_, time)) = event.message.split_once("nobody has started it for ") {
            assert!(event.message.starts_with("is deleted in about a day"));
            told.push(format!("{} {time}", event.name.unwrap()));
        }
    }
    told
}

/// shows vm.idle on any
#[test]
fn a_day_before_a_stopped_vm_goes_there_is_one_event() {
    const DAY: u64 = 86_400;
    let world = World::new();
    let mut seen = 0;
    let vms = roostd_alone(async {
        let node = world.boot().await;
        let mut vms = Vec::new();
        for (called, kept) in [("week", WEEK), ("hours", DAY + 7_200), ("day", DAY)] {
            let vm = runs(&node, called, kept).await;
            node.power(vm, PowerVerb::Stop).await;
            vms.push(vm);
        }
        // Nobody wanted that it ends, so it is kept for longer than its spec says.
        let crashed = runs(&node, "crashed", 0).await;
        world.host.kills(crashed, false);
        passes(&world, Millis(20_000)).await;
        vms.push(crashed);
        // Nobody hears of a hard end, and a day would be too long for one that comes first.
        for (called, end) in [("ends", DAY), ("ends-later", 3 * DAY)] {
            let vm = runs(&node, called, WEEK).await;
            node.lives(vm, json!({ "deleteAfterSeconds": end })).await;
            node.power(vm, PowerVerb::Stop).await;
            vms.push(vm);
        }
        assert_eq!(told(&node, &mut seen).await, Vec::<String>::new());
        vms
    });
    let nearly = |after: u64| Millis((after - 60) * 1_000);
    let (week, rest) = ([vms[0], vms[3], vms[4], vms[5]], [vms[1], vms[2]]);
    roostd_alone(world.were_stopped_for(&week, nearly(WEEK - DAY)));
    roostd_alone(world.were_stopped_for(&rest, nearly(7_200)));
    let all = ["crashed 6d", "ends-later 6d", "hours 2h", "week 6d"].map(str::to_owned);
    roostd_alone(async {
        let node = world.boot().await;
        passes(&world, Millis(40_000)).await;
        assert_eq!(told(&node, &mut seen).await, Vec::<String>::new());
        passes(&world, Millis(40_000)).await;
        let mut now = told(&node, &mut seen).await;
        now.sort();
        assert_eq!(now, all);
        passes(&world, Millis(6 * MINUTE.0)).await;
        assert_eq!(told(&node, &mut seen).await, Vec::<String>::new());
    });
    // The next roostd knows that somebody has been told.
    roostd_alone(async {
        let node = world.boot().await;
        passes(&world, Millis(6 * MINUTE.0)).await;
        assert_eq!(told(&node, &mut seen).await, Vec::<String>::new());
        // It is stopped for another week from now on.
        node.label(vms[0], "wanted").await.unwrap();
        passes(&world, Millis(MINUTE.0)).await;
        assert_eq!(told(&node, &mut seen).await, Vec::<String>::new());
    });
    roostd_alone(world.were_stopped_for(&vms[..1], nearly(WEEK - DAY)));
    roostd_alone(async {
        let node = world.boot().await;
        passes(&world, Millis(2 * MINUTE.0)).await;
        assert_eq!(told(&node, &mut seen).await, ["week 6d"]);
    });
}

#[test]
fn whoever_changes_a_stopped_vm_or_its_power_starts_the_count_over() {
    let world = World::new();
    let requests = ["stop", "rename", "unlock", "label", "spec"];
    let days = Millis(500_000_000);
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
                "unlock" => {
                    let permit = node.on("vm.unlock", *vm).await;
                    node.vms.unlock(&permit).await.unwrap();
                }
                "label" => drop(node.label(*vm, "wanted").await.unwrap()),
                _ => node.lives(*vm, json!({ "cpu": { "vcpus": 1 } })).await,
            }
            // Somebody has stopped it all the same, so there is still a record of that.
            assert_eq!(node.stopped_for(*vm).await, Some(Millis(0)), "{request}");
        }
        passes(&world, Millis(6 * MINUTE.0)).await;
        for vm in &vms[..requests.len()] {
            let count = node.stopped_for(*vm).await.unwrap();
            assert!(count.0 <= 6 * MINUTE.0, "{count}");
        }
        assert!(node.stopped_for(vms[requests.len()]).await.unwrap() > days);
    });
}

/// The first look has read what the last roostd counted, and has not come to the VM yet.
#[test]
fn whoever_changes_a_stopped_vm_while_roostd_starts_has_the_whole_time_again() {
    let requests = ["stop", "rename", "start"];
    for request in requests {
        let world = World::new();
        let vm = roostd_alone(async {
            let node = world.boot().await;
            let vm = stopped(&node, "web").await;
            node.lives(vm, json!({ "keepStoppedSeconds": 3600 })).await;
            vm
        });
        roostd_alone(world.were_stopped_for(&[vm], Millis(HOUR.0 - MINUTE.0)));
        roostd_alone(async {
            let gate = world.host.hold_next(is_look);
            let node = world.boot().await;
            gate.reached.notified().await;
            match request {
                "stop" => drop(node.power(vm, PowerVerb::Stop).await),
                "rename" => {
                    let permit = node.on("vm.rename", vm).await;
                    node.vms.rename(&permit, name("shop")).await.unwrap();
                }
                _ => {
                    world.host.refuses_to_start(1);
                    start_fails(&node, vm).await;
                }
            }
            gate.open.notify_one();
            passes(&world, Millis(6 * MINUTE.0)).await;
            assert_eq!(there(&node).await.len(), 1, "{request}");
            let now = node.activity(vm).await.unwrap();
            // Whoever changes it says nothing of how it ended.
            let was_stopped = request != "start";
            assert_eq!(now["endWasWanted"] == true, was_stopped, "{request}");
            let count = node.stopped_for(vm).await.unwrap();
            assert!(count.0 <= 6 * MINUTE.0, "{request}: {count}");
        });
    }
}

/// Why a VM is kept for longer than its spec says.
const NEVER_RAN: &str = "for 7d, because it has not run yet";
const NEEDED: &str = "for 7d, because somebody may still have needed it when it went down";
const SHORTENED_LATER: &str = "for 7d, because a time below 1h holds only from its next stop on";

/// With 0, stopping the VM deletes it. Whoever stopped it before that was set has not done so.
#[tokio::test]
async fn whoever_lets_a_stopped_vm_go_at_once_has_a_week_to_think_again() {
    let world = World::new();
    let node = world.boot().await;
    let ways = ["patch", "put", "manager", "persistent"];
    let mut vms = Vec::new();
    for way in ways {
        let vm = stopped(&node, way).await;
        if way == "persistent" {
            node.lives(vm, json!({ "persistent": true })).await;
        }
        vms.push((way, vm));
    }
    let zero = json!({
        "persistent": false,
        "idleTimeoutSeconds": 3600,
        "keepStoppedSeconds": 0,
    });
    for (way, vm) in &vms {
        if !["put", "manager"].contains(way) {
            node.lives(*vm, zero.clone()).await;
            continue;
        }
        let mut spec = serde_json::to_value(node.vm(*vm).await.spec).unwrap();
        spec["keepStoppedSeconds"] = json!(0);
        let entry = PutVm {
            labels: Labels::default(),
            spec: serde_json::from_value(spec).unwrap(),
        };
        let options = WriteOptions {
            adopt: true,
            manager: (*way == "manager").then(|| Manager::on(name("nix"), node.me())),
            ..WriteOptions::default()
        };
        let permit = node.on_with("vm.put", *vm, &[Privilege::VmDelete]).await;
        assert!(node.vms.put(&permit, entry, options).await.unwrap().changed);
    }
    passes(&world, Millis(20_000)).await;
    assert_eq!(there(&node).await, named(ways));
    for (way, vm) in &vms {
        assert_eq!(node.vm(*vm).await.spec.keep_stopped_seconds, Some(0));
        let left = goes_in(&world, &node, *vm).await;
        assert!(left.abs_diff(WEEK) < 60, "{way}: {left}");
        let why = node.vm(*vm).await.status.kept_longer;
        assert_eq!(why.as_deref(), Some(SHORTENED_LATER), "{way}");
    }
}

/// Less than an hour leaves nobody the time to react to a change.
#[tokio::test]
async fn whoever_stops_a_vm_has_to_know_that_it_goes_within_the_hour() {
    let world = World::new();
    let node = world.boot().await;
    let changes: [(u64, &[u64], u64); 8] = [
        (600, &[600], 600),
        (600, &[1_800], 1_800),
        (600, &[1_800, 600], WEEK),
        (600, &[WEEK, 600], WEEK),
        (1_800, &[600], WEEK),
        // Whoever means days may write this.
        (WEEK, &[7], WEEK),
        (WEEK, &[3_599], WEEK),
        (WEEK, &[3_600], 3_600),
    ];
    for (n, (before, after, kept)) in changes.into_iter().enumerate() {
        let vm = runs(&node, &format!("vm-{n}"), before).await;
        node.power(vm, PowerVerb::Stop).await;
        for keep in after {
            node.lives(vm, json!({ "keepStoppedSeconds": keep })).await;
        }
        let left = goes_in(&world, &node, vm).await;
        assert!(left.abs_diff(kept) < 60, "{before} {after:?}: {left}");
        let why = node.vm(vm).await.status.kept_longer;
        let is_news = (kept == WEEK).then_some(SHORTENED_LATER);
        assert_eq!(why.as_deref(), is_news, "{before} {after:?}");
    }
}

/// The spec says nothing of the time that it is kept for.
#[tokio::test]
async fn a_limit_of_the_node_is_news_to_whoever_stopped_a_vm_that_was_to_stay() {
    let mut world = World::new();
    world.config = NodeConfig::parse("limits.vm = { keepStoppedSeconds = 60 }").unwrap();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({ "runStrategy": "manual" })).await);
    node.power(vm, PowerVerb::Start).await;
    node.power(vm, PowerVerb::Stop).await;
    node.lives(vm, json!({ "persistent": false })).await;
    assert_eq!(node.vm(vm).await.spec.keep_stopped_seconds, Some(60));
    let left = goes_in(&world, &node, vm).await;
    assert!(left.abs_diff(WEEK) < 60, "{left}");
}

/// The guest goes down while the VM is to go at once, and the host does not carry the change out.
#[tokio::test]
async fn a_change_that_the_host_refused_is_news_to_whoever_ended_the_vm() {
    let world = World::new();
    let node = world.boot().await;
    let vm = runs(&node, "web", 3_600).await;
    let mut proxy = connected(&world, vm).await;
    let is_apply =
        |request: &HostRequest| matches!(request, HostRequest::Core(CoreRequest::Apply { .. }));
    let apply = world.host.hold_next(is_apply);
    let refusal = HostRefusal::new(RefusalKind::Io, "the disk is broken");
    world.host.fake.refuse_next(is_apply, refusal);
    let change = json!({ "keepStoppedSeconds": 0, "memory": { "mib": 512 } });
    let change = node.patch(vm, change, WriteOptions::default());
    let ends = async {
        apply.reached.notified().await;
        assert_eq!(node.vm(vm).await.spec.keep_stopped_seconds, Some(0));
        world.host.looked().await;
        let look = world.host.hold_a_look().await;
        apply.open.notify_one();
        look
    };
    let (refused, look) = tokio::join!(change, ends);
    assert!(refused.unwrap_err().detail.contains("the disk is broken"));
    assert_eq!(node.vm(vm).await.spec.keep_stopped_seconds, Some(3_600));
    proxy.tell(poweroff()).await;
    world.host.fake.exit(&vm, 0).unwrap();
    look.open.notify_one();
    let left = goes_in(&world, &node, vm).await;
    assert!(left.abs_diff(3_600) < 60, "{left}");
    node.lives(vm, json!({ "keepStoppedSeconds": 0 })).await;
    let left = goes_in(&world, &node, vm).await;
    assert!(left.abs_diff(WEEK) < 60, "{left}");
}

#[tokio::test]
async fn a_note_that_could_not_be_taken_away_is_put_right() {
    let world = World::new();
    let node = world.boot().await;
    let vm = stopped(&node, "web").await;
    let noted = node.activity(vm).await.unwrap();
    assert_eq!(noted["endWasWanted"], true);
    world.host.refuses_to_start(1);
    start_fails(&node, vm).await;
    node.has_activity(noted).await;
    node.eventually("the next roostd does not read it", async || {
        let now = node.activity(vm).await.unwrap();
        now["endWasWanted"].is_null().then_some(())
    })
    .await;
}

/// shows vm.idle on any
#[tokio::test]
async fn an_ephemeral_vm_goes_once_it_was_stopped_for_as_long_as_its_spec_says() {
    let world = World::new();
    let node = world.boot().await;
    let vm = runs(&node, "web", 600).await;
    assert_eq!(node.vm(vm).await.status.kept_longer, None, "it runs");
    node.power(vm, PowerVerb::Stop).await;
    passes(&world, Millis(9 * MINUTE.0)).await;
    assert_eq!(there(&node).await, named(["web"]));
    let status = node.vm(vm).await.status;
    assert!(status.delete_at.is_some());
    assert_eq!(status.kept_longer, None);
    // The host slept. Nobody could do anything meanwhile.
    world.clock.pass(Millis(8 * 24 * 60 * MINUTE.0));
    world.host.looked().await;
    assert_eq!(there(&node).await, named(["web"]));
    world.clock.is_set_ahead(Millis(365 * 24 * 60 * MINUTE.0));
    world.host.looked().await;
    assert_eq!(there(&node).await, named(["web"]));
    passes(&world, Millis(2 * MINUTE.0)).await;
    is_gone(&node, "web").await;
    node.eventually("nothing is left", async || {
        (world.leftovers().is_empty() && node.stopped_for(vm).await.is_none()).then_some(())
    })
    .await;
    assert_eq!(reaped(&node).await, 1);
}

/// If nobody writes down how the new run ends, the one before it is the last one again.
#[tokio::test]
async fn a_start_by_the_host_leaves_no_note_about_the_run_before() {
    let world = World::new();
    let node = world.boot().await;
    let vm = stopped(&node, "web").await;
    let noted = node.activity(vm).await.unwrap();
    assert_eq!(noted["endWasWanted"], true);
    let verb = UnitVerb::Start;
    let start = CoreRequest::Unit { vm, verb };
    world.host.call(start.into()).await.unwrap();
    node.settled(vm, VmPhase::Running).await;
    node.eventually("nothing is left of the note", async || {
        let now = node.activity(vm).await.unwrap();
        (now["run"] != noted["run"] && now["endWasWanted"].is_null()).then_some(())
    })
    .await;
}

/// The record of the VM follows such a run only after a look. If the host loses all trace of it, the one
/// before it is the last one again.
#[tokio::test]
async fn a_run_that_the_host_starts_says_nothing_of_what_whoever_ended_the_last_one_knew() {
    let world = World::new();
    let node = world.boot().await;
    let vm = stopped(&node, "web").await;
    node.lives(vm, json!({ "keepStoppedSeconds": 0 })).await;
    world.host.looked().await;
    let look = world.host.hold_a_look().await;
    let verb = UnitVerb::Start;
    let start = CoreRequest::Unit { vm, verb };
    world.host.call(start.into()).await.unwrap();
    let before = node.activity(vm).await.unwrap();
    let next = world.host.hold_next(is_look);
    look.open.notify_one();
    next.reached.notified().await;
    let after = node.activity(vm).await.unwrap();
    assert_eq!(after["run"], before["run"]);
    assert_eq!(after["expectedSeconds"], Value::Null);
    next.open.notify_one();
}

/// How the last run of a VM can end, and whether the VM goes at once if its spec says that nobody
/// wants it once it is stopped. In every other case somebody has a week to notice.
const ENDS: [(End, bool); 67] = {
    use End::*;
    [
        (Stop, true),
        (Force, true),
        (StopAfterACrash, true),
        (StopThatWaits, true),
        (StopAfterAStart, true),
        (StopDuringALook, true),
        (StopThenZeroThenStop, true),
        (Poweroff, true),
        (PoweroffHint, true),
        (IdleStop, true),
        (IdleStopLater, true),
        (IdleStopAfterAStart, true),
        (IdleStopWithoutHints, true),
        (PoweroffAfterARefusal, true),
        // From here on nobody has asked for the end, or nobody knows whether somebody has.
        (NeverRan, false),
        (StopThenAStart, false),
        (StopThenAStartUnseen, false),
        (StopThenAStartByTheHost, false),
        (StopThenARestore, false),
        // Whoever ended it did not delete it then.
        (StopThenZero, false),
        (StopThenTwoChanges, false),
        (PoweroffThenZero, false),
        (IdleStopThenZero, false),
        (ZeroDuringAnIdleStop, false),
        (PoweroffDuringAStart, false),
        (PoweroffByTheHost, false),
        (ExitWithoutAWord, false),
        (Signal, false),
        (Crash, false),
        (RenameAfterACrash, false),
        (FailedStop, false),
        (Kill, false),
        (OutOfMemory, false),
        (Panic, false),
        (Reset, false),
        (Unit, false),
        (UnitAndPoweroff, false),
        (Expired, false),
        (FailedStart, false),
        (FailedStartAfterPoweroff, false),
        (FailedStartByTheNode, false),
        (FailedRestart, false),
        (RefusedStart, false),
        (RefusedStartAfterPoweroff, false),
        (KillAfterAStartByTheHost, false),
        (NothingWrittenDown, false),
        (NothingWrittenDownAfterAStartByTheHost, false),
        (GivenUpBeforeItRan, false),
        (GivenUpAfterPoweroff, false),
        (GivenUpAfterUnit, false),
        (GivenUpAfterReboot, false),
        (GivenUpAfterStarts, false),
        (IdleStopWithUse, false),
        (IdleStopWithUseUnseen, false),
        (IdleStopWithUseThenRefusal, false),
        (IdleStopWithRequest, false),
        (IdleStopThenSilence, false),
        (IdleStopThenRefusal, false),
        (IdleStopThenUnit, false),
        (IdleStopThenKill, false),
        (IdleStopThenSignal, false),
        // roostd is away while it ends.
        (ExitUnseen, false),
        (CrashUnseen, false),
        (UnitUnseen, false),
        (RebootUnseen, false),
        (IdleStopUnseen, false),
        (IdleStopUnanswered, false),
    ]
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Stop,
    Force,
    StopAfterACrash,
    /// roostd ends while the guest takes its time, and the next one finds the VM down.
    StopThatWaits,
    /// The VM is up already when somebody wants to start it.
    StopAfterAStart,
    /// The node has read the records of its VMs, and somebody starts and stops one of them.
    StopDuringALook,
    /// The VM is down already, but now a stop deletes it.
    StopThenZeroThenStop,
    Poweroff,
    PoweroffHint,
    IdleStop,
    /// The guest goes down long after the node has stopped waiting for that.
    IdleStopLater,
    IdleStopAfterAStart,
    /// The backend cannot tell whether a guest shut down.
    IdleStopWithoutHints,
    /// The guest says no to an idle stop, and goes down by itself later.
    PoweroffAfterARefusal,
    NeverRan,
    /// Somebody else is told that the VM is locked while its guest takes its time.
    StopThenAStart,
    /// The next roostd finds the VM down.
    StopThenAStartUnseen,
    /// Before the node has noted the end of the stop.
    StopThenAStartByTheHost,
    /// The VM gets the disks of an earlier time.
    StopThenARestore,
    StopThenZero,
    /// It was to go at once, then later, and then at once after all.
    StopThenTwoChanges,
    /// The node has not noted the end yet.
    PoweroffThenZero,
    /// The guest is down, but the idle stop may not have ended yet.
    IdleStopThenZero,
    /// The guest takes its time.
    ZeroDuringAnIdleStop,
    /// Somebody is told that the VM is up.
    PoweroffDuringAStart,
    /// Somebody on the host pressed the button, and could not note that.
    PoweroffByTheHost,
    /// The VMM ends with 0 and its proxy says nothing.
    ExitWithoutAWord,
    /// Somebody tells the VMM to quit, such as earlyoom.
    Signal,
    Crash,
    /// Somebody changes the VM, and the host takes part in it.
    RenameAfterACrash,
    /// The unit cannot be stopped, and crashes meanwhile.
    FailedStop,
    Kill,
    OutOfMemory,
    Panic,
    Reset,
    Unit,
    UnitAndPoweroff,
    Expired,
    FailedStart,
    /// Somebody wants it up again before the node has noted how it went down.
    FailedStartAfterPoweroff,
    FailedStartByTheNode,
    FailedRestart,
    RefusedStart,
    /// The node has not noted the end yet when somebody is told that there is no room for the VM.
    RefusedStartAfterPoweroff,
    KillAfterAStartByTheHost,
    /// The host has only the record of the run before.
    NothingWrittenDown,
    /// That one ended as somebody wanted.
    NothingWrittenDownAfterAStartByTheHost,
    /// Nobody uses the VM while it waits for a start, and the node stops trying.
    GivenUpBeforeItRan,
    GivenUpAfterPoweroff,
    GivenUpAfterUnit,
    /// After the boot, there is no room for it.
    GivenUpAfterReboot,
    /// Somebody wants it up again, and its unit cannot be started.
    GivenUpAfterStarts,
    IdleStopWithUse,
    /// The guest goes down long after that, and tells the next roostd.
    IdleStopWithUseUnseen,
    /// Long after that the guest says no to another idle stop, and then goes down for the first one.
    IdleStopWithUseThenRefusal,
    IdleStopWithRequest,
    /// Nobody tells the node whether somebody uses the VM.
    IdleStopThenSilence,
    /// The guest is asked again, and says no.
    IdleStopThenRefusal,
    IdleStopThenUnit,
    IdleStopThenKill,
    /// The guest agrees and hangs, and somebody tells the VMM to quit.
    IdleStopThenSignal,
    ExitUnseen,
    CrashUnseen,
    UnitUnseen,
    RebootUnseen,
    IdleStopUnseen,
    IdleStopUnanswered,
}

#[test]
fn a_vm_goes_at_once_only_if_somebody_wanted_its_end() {
    let next = Mutex::new(ENDS.into_iter());
    thread::scope(|scope| {
        // Most of the time they wait for the disk or for a restart.
        for _ in 0..8 {
            scope.spawn(|| {
                while let Some((end, at_once)) = { next.lock().unwrap().next() } {
                    // Whatever panics in there names its thread, and so the case.
                    let case = thread::Builder::new().name(format!("{end:?}"));
                    let case = case.spawn_scoped(scope, move || goes(end, at_once));
                    if let Err(panic) = case.unwrap().join() {
                        resume_unwind(panic);
                    }
                }
            });
        }
    });
}

/// If it does not go at once, it has to go after a week.
fn goes(end: End, at_once: bool) {
    let world = World::new();
    if end == End::IdleStopWithoutHints {
        world.host.lack([Cap::GuestShutdownEvent]);
    }
    let vm = roostd_alone(async {
        let node = world.boot().await;
        let vm = end.happens(&world, &node).await;
        // Otherwise the stop loses its patience.
        if !matches!(end, End::StopThatWaits | End::StopThenAStartUnseen) {
            passes(&world, Millis(20_000)).await;
        }
        vm
    });
    roostd_alone(end.happens_unseen(&world, vm));
    let is_gone = async |node: &Node| {
        node.eventually("the VM is gone", async || {
            there(node).await.is_empty().then_some(())
        })
        .await;
    };
    roostd_alone(async {
        let node = world.boot().await;
        passes(&world, Millis(20_000)).await;
        if at_once {
            // On a busy machine, the deletion takes longer than the looks.
            is_gone(&node).await;
        } else {
            let left = goes_in(&world, &node, vm).await;
            assert!(left.abs_diff(WEEK) < 60, "{left}");
            let whys: &[_] = match end {
                End::NeverRan | End::GivenUpBeforeItRan => &[NEVER_RAN],
                End::StopThenZero | End::StopThenTwoChanges | End::PoweroffThenZero => {
                    &[SHORTENED_LATER]
                }
                // The change can come before the end of the stop or after it.
                End::IdleStopThenZero => &[NEEDED, SHORTENED_LATER],
                _ => &[NEEDED],
            };
            let why = node.vm(vm).await.status.kept_longer.unwrap();
            assert!(whys.contains(&why.as_str()), "{why}");
        }
    });
    if !at_once {
        let nearly = Millis((WEEK - 60) * 1_000);
        roostd_alone(world.were_stopped_for(&[vm], nearly));
        roostd_alone(async {
            let node = world.boot().await;
            passes(&world, Millis(40_000)).await;
            assert_eq!(there(&node).await.len(), 1);
            passes(&world, Millis(40_000)).await;
            is_gone(&node).await;
        });
    }
    assert_eq!(world.leftovers(), Vec::<String>::new());
}

impl End {
    async fn happens(self, world: &World, node: &Node) -> VmId {
        let host = &world.host.fake;
        // A shorter time that comes after the end would be news to whoever ended the VM.
        let later = json!({ "keepStoppedSeconds": 3600, "idleTimeoutSeconds": 3600 });
        match self {
            Self::NeverRan => {
                let vm = id(&node.create("web", json!({ "runStrategy": "manual" })).await);
                node.lives(vm, later).await;
                return vm;
            }
            Self::Expired => {
                let spec = json!({ "ttlSeconds": 3600, "onExpire": "stop" });
                let vm = id(&node.create("web", spec).await);
                node.settled(vm, VmPhase::Running).await;
                world.clock.pass(HOUR);
                node.settled(vm, VmPhase::Stopped).await;
                // Only a persistent VM is stopped at an end, and somebody may change it later.
                let mut ephemeral = later;
                (ephemeral["ttlSeconds"], ephemeral["onExpire"]) = (Value::Null, Value::Null);
                node.lives(vm, ephemeral).await;
                return vm;
            }
            Self::StopThenARestore => {
                let pool = Name::default_storage();
                world.storage.add_pool(pool.as_str()).await;
                let disks = json!({ "data": { "source": "blank", "size": 1 } });
                let spec = json!({ "runStrategy": "manual", "disks": disks });
                let vm = id(&node.create("web", spec).await);
                node.power(vm, PowerVerb::Start).await;
                node.power(vm, PowerVerb::Stop).await;
                for action in ["create", "restore", "delete"] {
                    let permit = node.on_snapshot(&format!("vm.snapshot.{action}"), vm).await;
                    let seen = node.vm(vm).await.metadata.resource_version;
                    let name = name("before");
                    let done = node.vms.snapshot(&permit, SnapshotVm { name }, &seen).await;
                    assert_eq!(node.finished(&done.unwrap()).await.error, None);
                }
                // Only a persistent VM has snapshots.
                node.lives(vm, later).await;
                return vm;
            }
            Self::GivenUpBeforeItRan => {
                let vm = id(&node.create("web", json!({ "runStrategy": "manual" })).await);
                world.host.refuses_to_start(STARTS);
                start_fails(node, vm).await;
                node.lives(vm, comes_back()).await;
                self.is_given_up(world, node, vm).await;
                return vm;
            }
            Self::NothingWrittenDown
            | Self::GivenUpAfterPoweroff
            | Self::GivenUpAfterUnit
            | Self::GivenUpAfterReboot
            | Self::GivenUpAfterStarts
            | Self::IdleStop
            | Self::IdleStopLater
            | Self::IdleStopAfterAStart
            | Self::IdleStopWithoutHints
            | Self::IdleStopWithUse
            | Self::IdleStopWithUseUnseen
            | Self::IdleStopWithUseThenRefusal
            | Self::PoweroffAfterARefusal
            | Self::IdleStopWithRequest
            | Self::IdleStopThenSilence
            | Self::IdleStopThenRefusal
            | Self::IdleStopThenUnit
            | Self::IdleStopThenKill
            | Self::IdleStopThenSignal
            | Self::IdleStopThenZero
            | Self::ZeroDuringAnIdleStop
            | Self::IdleStopUnseen
            | Self::IdleStopUnanswered => return self.happens_unused(world, node).await,
            _ => {}
        }
        let vm = match self {
            Self::RenameAfterACrash => {
                let spec =
                    json!({ "runStrategy": "manual", "cloudInit": { "userData": "#!/bin/sh" } });
                let vm = id(&node.create("web", spec).await);
                node.power(vm, PowerVerb::Start).await;
                node.lives(vm, json!({ "keepStoppedSeconds": 0 })).await;
                vm
            }
            _ => runs(node, "web", 0).await,
        };
        let mut proxy = connected(world, vm).await;
        // Whoever ends the VM right after a change may not have heard of it.
        world.host.looked().await;
        match self {
            Self::Stop => ask(node, vm, PowerOptions::default()).await,
            Self::Force => {
                let options = PowerOptions {
                    force: true,
                    ..PowerOptions::default()
                };
                ask(node, vm, options).await;
            }
            Self::StopAfterACrash => {
                host.exit(&vm, 1).unwrap();
                node.eventually("the crash is noted", async || {
                    node.vm(vm).await.status.last_stop
                })
                .await;
                passes(world, STEP).await;
                ask(node, vm, PowerOptions::default()).await;
            }
            Self::RenameAfterACrash => {
                host.exit(&vm, 1).unwrap();
                node.eventually("the crash is noted", async || {
                    node.vm(vm).await.status.last_stop
                })
                .await;
                // Only a guest that reads its name from a disk of the host is told the new one.
                let permit = node.on("vm.rename", vm).await;
                node.vms.rename(&permit, name("shop")).await.unwrap();
                let all = node.vms.operations(&node.admin()).await.unwrap();
                assert!(all.iter().any(|op| op.kind == OpKind::Reconfigure));
            }
            Self::FailedStop => {
                let is_stop = |request: &HostRequest| {
                    let HostRequest::Core(CoreRequest::Unit { verb, .. }) = request else {
                        return false;
                    };
                    matches!(verb, UnitVerb::Stop { .. })
                };
                let gate = world.host.hold_next(is_stop);
                let refusal = HostRefusal::new(RefusalKind::Io, "the unit is broken");
                host.refuse_next(is_stop, refusal);
                let permit = node.on("vm.stop", vm).await;
                let options = PowerOptions::default();
                let stop = node.vms.power(&permit, PowerVerb::Stop, options).await;
                gate.reached.notified().await;
                host.exit(&vm, 1).unwrap();
                gate.open.notify_one();
                assert!(node.finished(&stop.unwrap()).await.error.is_some());
            }
            Self::StopThatWaits => {
                host.ignore_the_power_button(vm);
                // Only the stop knows by now that it deletes the VM.
                let gate = world.host.hold_a_look().await;
                for keep in [3_600, 0] {
                    node.lives(vm, json!({ "keepStoppedSeconds": keep })).await;
                }
                ask(node, vm, PowerOptions::default()).await;
                gate.open.notify_one();
                assert!(node.vm(vm).await.status.lock.is_some());
            }
            Self::StopAfterAStart => {
                node.power(vm, PowerVerb::Start).await;
                ask(node, vm, PowerOptions::default()).await;
            }
            Self::StopDuringALook => {
                node.lives(vm, json!({ "keepStoppedSeconds": 3600 })).await;
                node.power(vm, PowerVerb::Stop).await;
                let gate = world.host.hold_a_look().await;
                node.power(vm, PowerVerb::Start).await;
                node.lives(vm, json!({ "keepStoppedSeconds": 0 })).await;
                node.power(vm, PowerVerb::Stop).await;
                gate.open.notify_one();
            }
            Self::StopThenZero | Self::StopThenZeroThenStop => {
                node.lives(vm, json!({ "keepStoppedSeconds": 3600 })).await;
                let gate = world.host.hold_a_look().await;
                node.power(vm, PowerVerb::Stop).await;
                node.lives(vm, json!({ "keepStoppedSeconds": 0 })).await;
                gate.open.notify_one();
                if self == Self::StopThenZeroThenStop {
                    passes(world, Millis(20_000)).await;
                    ask(node, vm, PowerOptions::default()).await;
                }
            }
            Self::StopThenTwoChanges => {
                let gate = world.host.hold_a_look().await;
                node.power(vm, PowerVerb::Stop).await;
                for keep in [3_600, 0] {
                    node.lives(vm, json!({ "keepStoppedSeconds": keep })).await;
                }
                gate.open.notify_one();
            }
            Self::PoweroffThenZero => {
                node.lives(vm, json!({ "keepStoppedSeconds": 3600 })).await;
                world.host.looked().await;
                let gate = world.host.hold_a_look().await;
                proxy.tell(poweroff()).await;
                host.exit(&vm, 0).unwrap();
                node.lives(vm, json!({ "keepStoppedSeconds": 0 })).await;
                gate.open.notify_one();
            }
            Self::StopThenAStart | Self::StopThenAStartUnseen => {
                host.ignore_the_power_button(vm);
                ask(node, vm, PowerOptions::default()).await;
                let permit = node.on("vm.start", vm).await;
                let options = PowerOptions::default();
                let start = node.vms.power(&permit, PowerVerb::Start, options).await;
                assert_eq!(start.unwrap_err().code, ProblemCode::Locked);
                if self == Self::StopThenAStart {
                    proxy.tell(poweroff()).await;
                    host.exit(&vm, 0).unwrap();
                }
            }
            Self::StopThenAStartByTheHost => {
                // From here on nobody but the stop asks about the units.
                let look = world.host.hold_a_look().await;
                host.ignore_the_power_button(vm);
                let permit = node.on("vm.stop", vm).await;
                let options = PowerOptions::default();
                let stop = node.vms.power(&permit, PowerVerb::Stop, options).await;
                let stop = stop.unwrap();
                let mut gate = world.host.hold_a_look().await;
                host.exit(&vm, 0).unwrap();
                let has_seen_it = |steps: Vec<Step>| {
                    let mut steps = steps.iter();
                    steps.any(|step| step.name == "stop" && step.state == OpState::Succeeded)
                };
                while !has_seen_it(node.now(&stop).await.steps) {
                    let next = world.host.hold_next(is_look);
                    gate.open.notify_one();
                    next.reached.notified().await;
                    gate = next;
                }
                let verb = UnitVerb::Start;
                let start = CoreRequest::Unit { vm, verb };
                world.host.call(start.into()).await.unwrap();
                gate.open.notify_one();
                look.open.notify_one();
                assert_eq!(node.finished(&stop).await.error, None);
                passes(world, STEP).await;
                assert_eq!(node.vm(vm).await.status.phase, VmPhase::Running);
                world.host.kills(vm, false);
            }
            Self::PoweroffDuringAStart => {
                node.power(vm, PowerVerb::Start).await;
                proxy.tell(poweroff()).await;
                host.exit(&vm, 0).unwrap();
            }
            Self::PoweroffByTheHost => {
                let mode = StopMode::Acpi;
                proxy.tell(VmmEvent::Hint(Hint::HostStop { mode })).await;
                proxy.tell(poweroff()).await;
                host.exit(&vm, 0).unwrap();
            }
            Self::Poweroff | Self::Reset => {
                let cause = match self {
                    Self::Reset => StopCause::GuestReset,
                    _ => StopCause::GuestPoweroff,
                };
                proxy.tell(VmmEvent::Exited { cause }).await;
                host.exit(&vm, 0).unwrap();
            }
            Self::PoweroffHint | Self::Signal | Self::Panic => {
                let hint = match self {
                    Self::Panic => Hint::GuestPanicked { info: None },
                    _ => Hint::GuestShutdown {
                        guest_initiated: self == Self::PoweroffHint,
                        reason: None,
                    },
                };
                proxy.tell(VmmEvent::Hint(hint)).await;
                host.exit(&vm, 0).unwrap();
            }
            Self::ExitWithoutAWord => host.exit(&vm, 0).unwrap(),
            Self::Crash => host.exit(&vm, 1).unwrap(),
            Self::Kill => world.host.kills(vm, false),
            Self::OutOfMemory => world.host.kills(vm, true),
            Self::Unit => world.host.stops(vm).await,
            Self::UnitAndPoweroff => {
                let cause = StopCause::GuestPoweroff;
                proxy.tell(VmmEvent::Exited { cause }).await;
                world.host.stops(vm).await;
            }
            Self::FailedStart | Self::RefusedStart => {
                node.lives(vm, json!({ "keepStoppedSeconds": 3600 })).await;
                node.power(vm, PowerVerb::Stop).await;
                if self == Self::RefusedStart {
                    node.rewrite(vm, needs_too_much).await;
                } else {
                    world.host.refuses_to_start(1);
                }
                start_fails(node, vm).await;
            }
            Self::FailedStartAfterPoweroff | Self::RefusedStartAfterPoweroff => {
                let gate = world.host.hold_a_look().await;
                let cause = StopCause::GuestPoweroff;
                proxy.tell(VmmEvent::Exited { cause }).await;
                host.exit(&vm, 0).unwrap();
                if self == Self::RefusedStartAfterPoweroff {
                    node.rewrite(vm, needs_too_much).await;
                } else {
                    world.host.refuses_to_start(1);
                }
                start_fails(node, vm).await;
                gate.open.notify_one();
            }
            Self::FailedStartByTheNode => {
                node.lives(vm, json!({ "runStrategy": "always" })).await;
                world.host.refuses_to_start(1);
                let cause = StopCause::GuestPoweroff;
                proxy.tell(VmmEvent::Exited { cause }).await;
                host.exit(&vm, 0).unwrap();
                world.host.looked().await;
                world.clock.pass(STEP);
                node.eventually("the start fails", async || {
                    let all = node.vms.operations(&node.admin()).await.unwrap();
                    let mut starts = all.iter().filter(|op| op.kind == OpKind::Start);
                    starts.any(|op| op.state == OpState::Failed).then_some(())
                })
                .await;
                node.lives(vm, json!({ "runStrategy": "manual" })).await;
            }
            Self::FailedRestart => {
                world.host.refuses_to_start(1);
                let permit = node.on("vm.restart", vm).await;
                let options = PowerOptions::default();
                let restart = node.vms.power(&permit, PowerVerb::Restart, options).await;
                let restart = node.finished(&restart.unwrap()).await;
                assert!(restart.error.is_some());
            }
            Self::KillAfterAStartByTheHost | Self::NothingWrittenDownAfterAStartByTheHost => {
                node.lives(vm, json!({ "keepStoppedSeconds": 3600 })).await;
                node.power(vm, PowerVerb::Stop).await;
            }
            _ => {}
        }
        drop(proxy);
        vm
    }

    /// Nobody uses a VM that waits for its next start, for as long as its spec says.
    async fn is_given_up(self, world: &World, node: &Node, vm: VmId) {
        // The count stands still during each start.
        for _ in 0..2 * IDLE_TIMEOUT.0 / STEP.0 {
            if node.vm(vm).await.status.desired_power == DesiredPower::Stopped {
                return;
            }
            world.clock.pass(STEP);
            world.host.looked().await;
        }
        panic!("the node goes on with it: {self:?}");
    }

    /// Once nobody has used the VM for its idle timeout.
    async fn happens_unused(self, world: &World, node: &Node) -> VmId {
        let spec = json!({ "runStrategy": "always" });
        let mut guest = Guest::unused_with(world, node, spec).await;
        let vm = guest.vm;
        match self {
            Self::GivenUpAfterReboot => {
                world.host.stops(vm).await;
                node.eventually("the end is noted", async || {
                    node.vm(vm).await.status.last_stop
                })
                .await;
                node.rewrite(vm, needs_too_much).await;
                return vm;
            }
            Self::GivenUpAfterStarts => {
                node.power(vm, PowerVerb::Stop).await;
                world.host.refuses_to_start(STARTS);
                start_fails(node, vm).await;
                node.lives(vm, comes_back()).await;
                self.is_given_up(world, node, vm).await;
                return vm;
            }
            Self::NothingWrittenDown | Self::GivenUpAfterPoweroff | Self::GivenUpAfterUnit => {
                node.lives(vm, comes_back()).await;
                guest.crashes().await;
                guest.tell_all().await;
                guest.is_nearly_left().await;
                match self {
                    Self::GivenUpAfterUnit => world.host.stops(vm).await,
                    Self::GivenUpAfterPoweroff => {
                        let cause = StopCause::GuestPoweroff;
                        guest.proxy.tell(VmmEvent::Exited { cause }).await;
                        guest.goes_down().await;
                    }
                    _ => world.host.vanishes(vm),
                }
                self.is_given_up(world, node, vm).await;
                return vm;
            }
            _ => {}
        }
        let keep = match self {
            Self::IdleStopThenZero | Self::ZeroDuringAnIdleStop => 3_600,
            _ => 0,
        };
        let manual = json!({ "keepStoppedSeconds": keep, "runStrategy": "manual" });
        node.lives(vm, manual).await;
        if self == Self::IdleStopAfterAStart {
            node.power(vm, PowerVerb::Start).await;
        }
        if self == Self::PoweroffAfterARefusal {
            guest.refuses().await;
            guest.goes_down().await;
            return vm;
        }
        let is_used = matches!(
            self,
            Self::IdleStopWithUse | Self::IdleStopWithUseUnseen | Self::IdleStopWithUseThenRefusal
        );
        if is_used
            || matches!(
                self,
                Self::IdleStopLater | Self::IdleStopThenSilence | Self::IdleStopThenRefusal
            )
        {
            guest.hangs(is_used).await;
            match self {
                Self::IdleStopThenSilence => guest.passes(Millis(200_000)).await,
                Self::IdleStopThenRefusal | Self::IdleStopWithUseThenRefusal => {
                    guest.refuses().await;
                }
                _ => guest.goes_unused(Millis(60_000)).await,
            }
            if self != Self::IdleStopWithUseUnseen {
                guest.goes_down().await;
            }
            return vm;
        }
        let id = guest.is_asked().await;
        if self == Self::IdleStopUnanswered {
            return vm;
        }
        let operation = guest.idle_stop().await;
        guest.answers(id, Ok(Ack::Done)).await;
        node.eventually("the node waits for the guest", async || {
            let steps = node.now(&operation).await.steps;
            steps.iter().any(|step| step.name == "stop").then_some(())
        })
        .await;
        match self {
            Self::IdleStopUnseen => return vm,
            Self::IdleStopThenZero => {
                guest.goes_down().await;
                node.lives(vm, json!({ "keepStoppedSeconds": 0 })).await;
            }
            Self::ZeroDuringAnIdleStop => {
                node.lives(vm, json!({ "keepStoppedSeconds": 0 })).await;
                world.host.looked().await;
                guest.goes_down().await;
            }
            Self::IdleStopWithRequest => {
                let permit = node.on(exec().op(), vm).await;
                assert!(node.vms.stream(&permit, exec()).await.is_err());
                guest.goes_down().await;
            }
            Self::IdleStopThenUnit => {
                // Only the host's record says that the guest was asked again.
                guest.proxy.tell(poweroff()).await;
                world.host.stops(vm).await;
            }
            Self::IdleStopThenKill => world.host.kills(vm, false),
            Self::IdleStopWithoutHints => world.host.fake.exit(&vm, 0).unwrap(),
            Self::IdleStopThenSignal => {
                let hint = Hint::GuestShutdown {
                    guest_initiated: false,
                    reason: Some("host-signal".into()),
                };
                guest.proxy.tell(VmmEvent::Hint(hint)).await;
                world.host.fake.exit(&vm, 0).unwrap();
            }
            _ => guest.goes_down().await,
        }
        vm
    }

    /// Between two lives of roostd.
    async fn happens_unseen(self, world: &World, vm: VmId) {
        let host = &world.host.fake;
        match self {
            Self::StopThatWaits
            | Self::StopThenAStartUnseen
            | Self::ExitUnseen
            | Self::IdleStopUnseen
            | Self::IdleStopUnanswered => host.exit(&vm, 0).unwrap(),
            Self::CrashUnseen => host.exit(&vm, 1).unwrap(),
            Self::UnitUnseen => world.host.stops(vm).await,
            Self::RebootUnseen => world.host.reboot(&[vm]),
            Self::IdleStopWithUseUnseen => {
                let node = world.boot().await;
                let mut proxy = connected(world, vm).await;
                proxy.tell(poweroff()).await;
                host.exit(&vm, 0).unwrap();
                node.eventually("the end is noted", async || {
                    node.vm(vm).await.status.last_stop
                })
                .await;
            }
            Self::GivenUpAfterReboot => {
                world.host.reboot(&[vm]);
                let node = world.boot().await;
                node.lives(vm, comes_back()).await;
                self.is_given_up(world, &node, vm).await;
            }
            Self::KillAfterAStartByTheHost | Self::NothingWrittenDownAfterAStartByTheHost => {
                let verb = UnitVerb::Start;
                let start = CoreRequest::Unit { vm, verb };
                world.host.call(start.into()).await.unwrap();
                let node = world.boot().await;
                node.settled(vm, VmPhase::Running).await;
                node.lives(vm, json!({ "keepStoppedSeconds": 0 })).await;
                passes(world, STEP).await;
                if self == Self::KillAfterAStartByTheHost {
                    world.host.kills(vm, false);
                } else {
                    world.host.vanishes(vm);
                    passes(world, STEP).await;
                }
            }
            _ => {}
        }
    }
}

/// How many starts the node can try before it gives a VM up.
const STARTS: usize = 100;

/// The node starts it again whatever its end was, until nobody has used it for long enough.
fn comes_back() -> Value {
    json!({
        "keepStoppedSeconds": 3600,
        "idleTimeoutSeconds": IDLE_TIMEOUT.0 / 1_000,
        "runStrategy": "always",
    })
}

async fn start_fails(node: &Node, vm: VmId) {
    let permit = node.on("vm.start", vm).await;
    let start = (node.vms).power(&permit, PowerVerb::Start, PowerOptions::default());
    match start.await {
        Ok(start) => assert!(node.finished(&start).await.error.is_some()),
        Err(refused) => assert_eq!(refused.code, ProblemCode::NoCapacity),
    }
}

async fn ask(node: &Node, vm: VmId, options: PowerOptions) {
    let permit = node.on("vm.stop", vm).await;
    let stop = node.vms.power(&permit, PowerVerb::Stop, options).await;
    stop.unwrap();
}

/// Whatever somebody does after the node has decided and before it deletes the VM.
#[tokio::test]
async fn whoever_wants_the_vm_at_the_last_moment_keeps_it() {
    for what in ["start", "full", "rename", "label", "keep", "unit"] {
        let world = World::new();
        let node = world.boot().await;
        let vm = runs(&node, "web", 60).await;
        node.power(vm, PowerVerb::Stop).await;
        if what == "full" {
            node.rewrite(vm, needs_too_much).await;
        }
        passes(&world, Millis(55_000)).await;
        // The deletion asks as well whether the VM is down, right after the node has decided on it.
        let mut gate = world.host.hold_a_look().await;
        while reaped(&node).await == 0 {
            world.clock.pass(STEP);
            let next = world.host.hold_next(is_look);
            gate.open.notify_one();
            next.reached.notified().await;
            gate = next;
        }
        match what {
            "start" => drop(node.power(vm, PowerVerb::Start).await),
            "full" => {
                let permit = node.on("vm.start", vm).await;
                let options = PowerOptions::default();
                let refused = node.vms.power(&permit, PowerVerb::Start, options).await;
                assert_eq!(refused.unwrap_err().code, ProblemCode::NoCapacity);
            }
            "rename" => {
                let permit = node.on("vm.rename", vm).await;
                node.vms.rename(&permit, name("shop")).await.unwrap();
            }
            "label" => drop(node.label(vm, "wanted").await.unwrap()),
            "keep" => node.lives(vm, json!({ "persistent": true })).await,
            _ => {
                let start = CoreRequest::Unit {
                    vm,
                    verb: UnitVerb::Start,
                };
                world.host.call(start.into()).await.unwrap();
            }
        }
        gate.open.notify_one();
        world.host.looked().await;
        let all = node.vms.operations(&node.admin()).await.unwrap();
        let deletes = all.iter().any(|op| op.kind == OpKind::Delete);
        assert!(!deletes, "{what}");
        assert_eq!(there(&node).await.len(), 1, "{what}");
    }
}

/// As if others had got the memory of the VM.
fn needs_too_much(row: &mut Value) {
    row["mustClaim"] = json!(true);
    row["definition"]["spec"]["memory"]["mib"] = json!(1 << 24);
}

#[tokio::test]
async fn whoever_cannot_start_a_vm_for_lack_of_room_has_the_whole_time_again() {
    let world = World::new();
    let node = world.boot().await;
    let vm = stopped(&node, "web").await;
    passes(&world, Millis(6 * MINUTE.0)).await;
    assert!(node.stopped_for(vm).await.unwrap() > Millis(5 * MINUTE.0));
    node.rewrite(vm, needs_too_much).await;
    let permit = node.on("vm.start", vm).await;
    let options = PowerOptions::default();
    let refused = node.vms.power(&permit, PowerVerb::Start, options).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::NoCapacity);
    world.host.looked().await;
    assert_eq!(node.stopped_for(vm).await, Some(Millis(0)));
}

#[tokio::test]
async fn a_deletion_that_fails_is_tried_again_and_the_vm_says_why() {
    let world = World::new();
    let node = world.boot().await;
    let vm = runs(&node, "web", 0).await;
    let is_removal = |request: &HostRequest| {
        let HostRequest::Storage(StorageRequest::Volume(volume)) = request else {
            return false;
        };
        matches!(volume, VolumeOp::Remove { .. })
    };
    let deletions = async || {
        let all = node.vms.operations(&node.admin()).await.unwrap();
        all.iter().filter(|op| op.kind == OpKind::Delete).count()
    };
    for tries in 1..=4 {
        let refusal = HostRefusal::new(RefusalKind::Io, "the disk is broken");
        world.host.fake.refuse_next(is_removal, refusal);
        if tries == 1 {
            ask(&node, vm, PowerOptions::default()).await;
        }
        world.clock.pass(Millis(1_000 << tries));
        node.eventually("the VM says why", async || {
            let conditions = node.vm(vm).await.status.conditions;
            let mut all = conditions.iter();
            let says = all.any(|condition| condition.message.contains("the disk is broken"));
            (says && deletions().await == tries).then_some(())
        })
        .await;
    }
    // By now it waits for eight seconds.
    world.host.looked().await;
    assert_eq!(deletions().await, 4);
    world.clock.pass(Millis(8_000));
    is_gone(&node, "web").await;
    assert_eq!(world.leftovers(), Vec::<String>::new());
}

#[test]
fn the_deletion_of_a_stopped_vm_survives_a_crash_at_any_point() {
    let looks = Mutex::new(BTreeMap::new());
    let kills = killed_everywhere(
        World::new,
        async |world, node| {
            let vm = runs(node, "web", 0).await;
            let look = world.host.hold_a_look().await;
            node.power(vm, PowerVerb::Stop).await;
            looks.lock().unwrap().insert(vm, look);
            vm
        },
        async |node, vm| {
            looks.lock().unwrap()[&vm].open.notify_one();
            node.eventually("the deletion begins", async || {
                let all = node.vms.operations(&node.admin()).await.unwrap();
                all.into_iter().find(|op| op.kind == OpKind::Delete)
            })
            .await
        },
        async |world, node, _| {
            is_gone(node, "web").await;
            node.eventually("nothing is left", async || {
                let all = node.vms.operations(&node.admin()).await.unwrap();
                let ended = all.iter().all(|op| op.state == OpState::Succeeded);
                (ended && world.leftovers().is_empty()).then_some(())
            })
            .await;
        },
    );
    assert!(kills > 2, "{kills}");
}
