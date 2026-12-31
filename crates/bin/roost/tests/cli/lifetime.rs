//! What people read about when a VM is stopped or deleted.

use std::{
    collections::BTreeSet,
    process::{Output, Stdio},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use roost_api::ProblemCode;
use serde_json::{Value, json};
use tokio::{runtime::Runtime, task::JoinSet};

use crate::{
    fleet::INIT,
    login::{laptop, listening},
    replies::{self, VM, everything, operation},
    server::{Answer, Node, ok, problem},
    terminal::Terminal,
};

const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

/// It is a little less by the time that somebody reads it.
fn from_now(seconds: i64) -> Value {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let now = i64::try_from(now.as_millis()).unwrap();
    (now + seconds * 1_000).into()
}

fn vm(spec: &Value, status: &Value) -> Value {
    let mut vm = replies::vm();
    for (part, more) in [("spec", spec), ("status", status)] {
        let part = vm[part].as_object_mut().unwrap();
        part.extend(more.as_object().unwrap().clone());
    }
    vm
}

fn ephemeral(idle: u64, kept: u64) -> Value {
    json!({ "persistent": false, "idleTimeoutSeconds": idle, "keepStoppedSeconds": kept })
}

fn said(output: &Output) -> &str {
    assert!(output.status.success(), "{output:?}");
    str::from_utf8(&output.stderr).unwrap()
}

/// shows vm.idle on any
#[tokio::test(flavor = "multi_thread")]
async fn a_list_says_what_becomes_of_each_vm_next() {
    let timers = ephemeral(3_600, 604_800);
    let persistent = json!({ "persistent": true, "ttlSeconds": 60, "onExpire": "stop" });
    let idle = |at| json!({ "idle": { "unusedSeconds": 0, "stopAt": at } });
    let hard = json!({ "persistent": false, "deleteAfterSeconds": 60 });
    let down = |field: &str, at: Value| json!({ "phase": "stopped", field: at });
    let mut both = down("deleteAt", from_now(7 * DAY));
    both["expiresAt"] = from_now(2 * HOUR);
    let rows = [
        (json!({ "persistent": true }), json!({}), ""),
        (
            timers.clone(),
            idle(from_now(43 * MINUTE)),
            "stopped in 43m",
        ),
        (timers.clone(), idle(from_now(MINUTE + 5)), "stopped in 1m"),
        (timers.clone(), idle(from_now(-MINUTE)), "stopped soon"),
        // While somebody uses it.
        (timers.clone(), idle(Value::Null), ""),
        // It goes with its stop.
        (ephemeral(3_600, 0), idle(from_now(HOUR)), "deleted in 1h"),
        (
            timers.clone(),
            down("deleteAt", from_now(7 * DAY - MINUTE)),
            "deleted in 6d 23h",
        ),
        (
            timers.clone(),
            down("deleteAt", from_now(-1)),
            "deleted soon",
        ),
        (timers, both, "deleted in 2h"),
        (
            hard,
            json!({ "expiresAt": from_now(60 * DAY) }),
            "deleted in 60d",
        ),
        // As a node with an older version of Roost says it.
        (
            json!({ "ttlSeconds": 60, "onExpire": "delete" }),
            json!({ "expiresAt": from_now(2 * HOUR + MINUTE) }),
            "deleted in 2h 1m",
        ),
        (
            persistent.clone(),
            json!({ "expiresAt": from_now(HOUR) }),
            "stopped in 1h",
        ),
        (persistent, down("expiresAt", from_now(-DAY)), ""),
    ];
    let expected: Vec<_> = rows.iter().map(|row| row.2).collect();
    let vms: Vec<_> = rows
        .iter()
        .map(|(spec, status, _)| vm(spec, status))
        .collect();
    let node = Node::start(move |_| ok(&json!({ "kind": "list", "items": vms, "warnings": [] })));
    let list = node.ok(&["vm", "list"]).await;
    let mut lines = list.lines();
    let header = lines.next().unwrap();
    let (from, to) = (header.find("NEXT").unwrap(), header.find("ID").unwrap());
    let next: Vec<_> = lines.map(|line| line[from..to].trim()).collect();
    assert_eq!(next, expected, "{list}");
}

/// shows vm.idle on any
#[tokio::test(flavor = "multi_thread")]
async fn a_vm_says_when_it_ends_and_what_would_prevent_that() {
    let week = "for 7d, because somebody may still have needed it when it went down";
    let by_default = json!({
        "idleTimeoutSeconds": { "from": "project" }, "keepStoppedSeconds": { "from": "builtIn" },
    });
    let mut limited = ephemeral(3_600, 600);
    limited["deleteAfterSeconds"] = 60.into();
    for (spec, status, lines) in [
        (
            ephemeral(3_600, 604_800),
            json!({
                "origins": by_default,
                "idle": { "unusedSeconds": 1_020, "stopAt": from_now(43 * MINUTE) },
            }),
            &[
                ("persistent", "no"),
                ("idle timeout", "1h (default of project default)"),
                ("unused for", "17m"),
                ("is stopped at", "in 43m, unless somebody uses it"),
                ("kept stopped", "7d (default of Roost)"),
            ][..],
        ),
        (
            ephemeral(5_400, 0),
            json!({ "idle": { "unusedSeconds": 0, "standsStill": "the guest is paused" } }),
            &[
                ("persistent", "no"),
                ("idle timeout", "90m"),
                ("unused for", "0s (not counting now: the guest is paused)"),
                ("kept stopped", "not at all"),
            ],
        ),
        (
            limited.clone(),
            json!({
                "phase": "stopped", "deleteAt": from_now(7 * DAY), "keptLonger": week,
                "expiresAt": from_now(60 * DAY),
                "origins": { "deleteAfterSeconds": { "from": "limit", "cutBy": "fleet" } },
            }),
            &[
                ("persistent", "no"),
                ("idle timeout", "1h"),
                ("kept stopped", "10m"),
                ("kept longer", week),
                ("is deleted at", "in 7d, unless somebody starts it"),
                ("at the latest", "in 60d (the limit of the fleet)"),
            ],
        ),
        // Nothing but the hard end counts then.
        (
            limited,
            json!({
                "phase": "stopped", "deleteAt": from_now(7 * DAY), "keptLonger": week,
                "expiresAt": from_now(HOUR),
            }),
            &[
                ("persistent", "no"),
                ("idle timeout", "1h"),
                ("kept stopped", "10m"),
                ("is deleted at", "in 1h"),
            ],
        ),
    ] {
        let vm = vm(&spec, &status);
        let node = Node::start(move |_| ok(&vm));
        let shown = node.ok(&["vm", "show", "web"]).await;
        let known = [
            "persistent",
            "idle timeout",
            "unused for",
            "is stopped at",
            "kept stopped",
            "kept longer",
            "is deleted at",
            "at the latest",
        ];
        let said = shown.lines().filter_map(|line| {
            let name = known.into_iter().find(|name| line.starts_with(name))?;
            let value = line[name.len()..].trim();
            // The time itself is another one with each run of the test.
            let value = value.split_once("Z, ").map_or(value, |(_, rest)| rest);
            Some((name, value))
        });
        assert_eq!(said.collect::<Vec<_>>(), lines, "{shown}");
    }
}

const KEEPS: &str = "`roost vm set web --persistent` keeps it\n";
const GOES_ON: &str = "while roost cannot tell whether somebody uses web, it goes on running, and \
                       `roost vm show web` says why\n";

/// shows vm.idle on any
#[tokio::test(flavor = "multi_thread")]
async fn whoever_makes_a_vm_hears_once_how_it_ends() {
    let timers = "web is stopped once nobody has used it for 1h, and deleted";
    let mut hard = ephemeral(3_600, 604_800);
    hard["deleteAfterSeconds"] = 60.into();
    for (spec, ends_at, says) in [
        (json!({ "persistent": true }), Value::Null, String::new()),
        (
            json!({ "persistent": true, "ttlSeconds": 60, "onExpire": "stop" }),
            from_now(HOUR),
            String::new(),
        ),
        (
            ephemeral(3_600, 604_800),
            Value::Null,
            format!("{timers} once it has been stopped for 7d; {KEEPS}{GOES_ON}"),
        ),
        (
            ephemeral(3_600, 0),
            Value::Null,
            format!("{timers} with its next stop; {KEEPS}{GOES_ON}"),
        ),
        (
            json!({ "persistent": false, "deleteAfterSeconds": 60 }),
            1_700_000_000_000_u64.into(),
            format!("web is deleted at 2023-11-14T22:13:20Z, used or not; {KEEPS}"),
        ),
        (
            hard,
            1_700_000_000_000_u64.into(),
            format!(
                "{timers} once it has been stopped for 7d, and deleted at 2023-11-14T22:13:20Z, \
                 used or not; {KEEPS}{GOES_ON}"
            ),
        ),
    ] {
        let vm = vm(&spec, &json!({ "expiresAt": ends_at }));
        let node = Node::start(move |seen| match seen.op.id {
            "vm.create" | "vm.clone" => ok(&json!({ "vm": vm, "operation": operation("running") })),
            "operation.get" => ok(&operation("succeeded")),
            _ => ok(&vm),
        });
        let creating = format!("creating web ({VM})\n");
        for args in [&["vm", "create", "web"][..], &["vm", "clone", "db", "web"]] {
            let output = node.roost(args).await;
            assert_eq!(said(&output), format!("{creating}{says}"), "{args:?}");
            let output = node.roost(&[args, &["--no-wait"]].concat()).await;
            assert_eq!(said(&output), says, "{args:?}");
            // A script reads the fields, and whoever runs it still sees the sentence.
            let json = [&["-o", "json"], args].concat();
            for (more, creating) in [(&[][..], creating.as_str()), (&["--no-wait"], "")] {
                let output = node.roost(&[&json, more].concat()).await;
                assert_eq!(said(&output), format!("{creating}{says}"), "{json:?}");
                let vm: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(vm["status"]["expiresAt"], ends_at, "{json:?}");
                for (field, value) in spec.as_object().unwrap() {
                    assert_eq!(vm["spec"][field], *value, "{json:?}");
                }
            }
        }
    }
}

/// The answer of a node to somebody who may make VMs and not look at them.
fn unread(spec: &Value) -> Value {
    let mut vm = replies::vm();
    vm["metadata"]["resourceVersion"] = "".into();
    vm["status"]["phase"] = "unknown".into();
    vm["spec"] = spec.clone();
    vm
}

const STAYS: &str = "`--persistent` makes one that stays\n";
const OR_SOONER: &str = "or sooner, if a limit says so; `--persistent` makes one that stays\n";

fn cannot_tell(vm: &str) -> String {
    format!(
        "roost cannot tell how long {vm} lives; a new VM ends by itself unless a default says \
         otherwise, and {STAYS}"
    )
}

/// shows vm.idle on any
#[tokio::test(flavor = "multi_thread")]
async fn whoever_may_not_look_at_their_vm_hears_what_is_known_of_its_end() {
    for (spec, says) in [
        (json!({}), cannot_tell("web")),
        (
            json!({ "persistent": false }),
            format!("web ends by itself, and roost cannot tell when; {STAYS}"),
        ),
        (
            json!({ "idleTimeoutSeconds": 600 }),
            format!("web ends by itself, and roost cannot tell when; {STAYS}"),
        ),
        (
            ephemeral(3_600, 604_800),
            format!(
                "web is stopped once nobody has used it for 1h, and deleted once it has been \
                 stopped for 7d, {OR_SOONER}"
            ),
        ),
        (
            json!({ "deleteAfterSeconds": 3_600 }),
            format!("web is deleted 1h after its creation, used or not, {OR_SOONER}"),
        ),
        (json!({ "persistent": true }), String::new()),
        (json!({ "ttlSeconds": 60 }), String::new()),
    ] {
        let vm = unread(&spec);
        let is_followed = spec != json!({});
        let node = Node::start(move |seen| match seen.op.id {
            "vm.create" | "vm.clone" => ok(&json!({ "vm": vm, "operation": operation("running") })),
            "operation.get" if is_followed => ok(&operation("succeeded")),
            _ => problem(ProblemCode::Forbidden),
        });
        for args in [&["vm", "create", "web"][..], &["vm", "clone", "db", "web"]] {
            let output = node.roost(&[args, &["--no-wait"]].concat()).await;
            assert_eq!(said(&output), says, "{args:?}");
            let shown = str::from_utf8(&output.stdout).unwrap();
            let stays = spec.get("persistent").is_some_and(|stays| *stays == true);
            assert_eq!(shown.contains("persistent  yes"), stays, "{shown}");
            let output = node.roost(args).await;
            let told = str::from_utf8(&output.stderr).unwrap();
            assert!(
                told.starts_with(&format!("creating web ({VM})\n{says}")),
                "{told}"
            );
            assert_eq!(output.status.success(), is_followed, "{told}");
        }
    }
}

/// shows vm.idle on any
#[tokio::test(flavor = "multi_thread")]
async fn whoever_plans_a_vm_hears_how_long_it_would_live() {
    let timers = "stopped once nobody has used it for 2h, and deleted";
    let kept = "the VM would be kept until somebody deletes it\n";
    let unlimited = json!({ "idleTimeoutSeconds": 7_200, "keepStoppedSeconds": 604_800 });
    let limited = json!({
        "idleTimeoutSeconds": 7_200, "keepStoppedSeconds": 0, "deleteAfterSeconds": 86_400,
    });
    for (planned, options, says) in [
        (
            json!({ "ephemeral": unlimited }),
            &[][..],
            format!("the VM would be {timers} once it has been stopped for 7d; {STAYS}"),
        ),
        // What the node says counts, and not what the request alone would mean.
        (
            json!({ "ephemeral": limited }),
            &["--delete-after", "8d"],
            format!(
                "the VM would be {timers} with its next stop, and deleted 1d after its creation, \
                 used or not; {STAYS}"
            ),
        ),
        (json!({ "persistent": {} }), &[], kept.to_owned()),
        (
            json!({ "persistent": { "ttlSeconds": 28_800 } }),
            &[],
            "the VM would be stopped 8h after its creation, and kept until somebody deletes it\n"
                .to_owned(),
        ),
        // An older node does not say it, and no node says it to whoever may not look at the VM.
        (json!(null), &[], cannot_tell("the VM")),
        (json!(null), &["--persistent"], kept.to_owned()),
        (
            json!(null),
            &["--delete-after", "8h"],
            format!("the VM would be deleted 8h after its creation, used or not, {OR_SOONER}"),
        ),
        (
            json!(null),
            &["--idle-timeout", "2h", "--keep-stopped", "7d"],
            format!("the VM would be {timers} once it has been stopped for 7d, {OR_SOONER}"),
        ),
    ] {
        let node = Node::start(move |seen| match seen.op.id {
            "placement.plan" => {
                let mut plan = replies::plan();
                if !planned.is_null() {
                    plan["lifetime"] = planned.clone();
                }
                ok(&plan)
            }
            _ => problem(ProblemCode::NotFound),
        });
        for json in [&[][..], &["-o", "json"]] {
            let plan = ["vm", "create", "web", "--dry-run"];
            let output = node.roost(&[json, &plan, options].concat()).await;
            assert_eq!(said(&output), says, "{options:?}");
        }
        // They need not be allowed to read the settings, and a refusal would be in the audit log.
        let asked = node.seen().into_iter().map(|seen| seen.op.id);
        assert_eq!(
            BTreeSet::from_iter(asked),
            ["placement.plan", "vm.get"].into()
        );
    }
}

/// The request need not say the same as the spec that the VM has by now.
///
/// shows vm.idle on any
#[tokio::test(flavor = "multi_thread")]
async fn whoever_plans_a_vm_that_is_there_hears_how_long_that_one_lives() {
    let keeps = "`roost vm set web --persistent` keeps it\n";
    for (spec, says) in [
        (
            ephemeral(7_200, 0),
            format!(
                "web is stopped once nobody has used it for 2h, and deleted with its next stop; {keeps}"
            ),
        ),
        (
            json!({ "persistent": true }),
            "web is kept until somebody deletes it\n".to_owned(),
        ),
    ] {
        let vm = vm(&spec, &json!({}));
        let node = Node::start(move |seen| match seen.op.id {
            "vm.get" => ok(&vm),
            _ => replies::everything(seen),
        });
        let plan = ["vm", "create", "web", "--dry-run", "--delete-after", "8h"];
        let output = node.roost(&[&plan[..], &["--id", VM]].concat()).await;
        assert!(said(&output).starts_with(&says), "{output:?}");
    }
}

/// Another project can have a VM of the same name, and that one would be kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_that_helps_names_the_project_of_the_vm() {
    let mut vm = vm(&ephemeral(3_600, 0), &json!({}));
    vm["metadata"]["project"] = "lab".into();
    let node = Node::start(move |seen| match seen.op.id {
        "vm.create" => ok(&json!({ "vm": vm, "operation": operation("succeeded") })),
        "vm.stop" | "operation.get" => ok(&operation("succeeded")),
        _ => ok(&vm),
    });
    let created = (node.roost(&["vm", "create", "web", "--project", "lab"])).await;
    let stopped = (node.roost(&["vm", "stop", "web", "--project", "lab"])).await;
    for (output, helps) in [
        (&created, "`roost vm set web --project lab --persistent`"),
        (&created, "`roost vm show web --project lab`"),
        (&stopped, "`roost vm set web --project lab --persistent`"),
    ] {
        assert!(said(output).contains(helps), "{output:?}");
    }
}

const GOES: &str = "roost: web has `--keep-stopped 0`, so stopping it deletes it within seconds, also \
                    if it is down already; `roost vm set web --persistent` before that keeps it\n";

/// shows vm.idle on any
#[tokio::test(flavor = "multi_thread")]
async fn whoever_stops_a_vm_hears_what_becomes_of_it() {
    for (kept, before, after) in [(0, GOES, ""), (600, "", &*goes_then())] {
        let up = vm(&ephemeral(3_600, kept), &json!({}));
        // The date comes with the next look of the node.
        let down = |status| vm(&ephemeral(3_600, kept), &status);
        let undecided = down(json!({ "phase": "stopped" }));
        let decided = down(json!({ "phase": "stopped", "deleteAt": THEN }));
        let looks = AtomicUsize::new(0);
        let node = Node::start(move |seen| match seen.op.id {
            "vm.stop" | "vm.restart" => {
                let stops = seen.op.id == "vm.stop";
                looks.store(if stops { 2 } else { 0 }, Ordering::SeqCst);
                ok(&operation("running"))
            }
            "operation.get" => ok(&operation("succeeded")),
            _ => match looks.load(Ordering::SeqCst) {
                0 => ok(&up),
                left => {
                    looks.store(left - 1, Ordering::SeqCst);
                    match (kept, left) {
                        (_, 2) => ok(&undecided),
                        (0, _) => problem(ProblemCode::NotFound),
                        _ => ok(&decided),
                    }
                }
            },
        });
        for more in [&[][..], &["--force"], &["--grace", "1m"], &["--no-wait"]] {
            let output = node.roost(&[&["vm", "stop", "web"], more].concat()).await;
            let waits = more != ["--no-wait"];
            let after = if waits { after } else { "" };
            assert_eq!(said(&output), format!("{before}{after}"), "{more:?}");
            let shown = str::from_utf8(&output.stdout).unwrap();
            assert_eq!(shown.starts_with("id"), kept == 0 || !waits, "{shown}");
            // The stop comes after the look at the VM on which the warning rests.
            let seen = node.seen();
            let stop = seen.iter().rposition(|seen| seen.op.id == "vm.stop");
            assert_eq!(seen[stop.unwrap() - 1].op.id, "vm.get");
            node.ok(&["vm", "restart", "web", "--no-wait"]).await;
        }
        let output = node.roost(&["vm", "restart", "web"]).await;
        assert_eq!(said(&output), "");
        // Nothing about it depends on what the VM is.
        let before = node.seen().len();
        node.ok(&["vm", "restart", "web", "--no-wait"]).await;
        assert_eq!(node.seen().len(), before + 1);
    }
}

/// shows vm.idle on any
#[tokio::test(flavor = "multi_thread")]
async fn whoever_stops_a_vm_hears_of_its_end_only_if_that_is_known() {
    let down = |more: Value| {
        let mut status = json!({ "phase": "stopped" });
        let more = more.as_object().unwrap().clone();
        status.as_object_mut().unwrap().extend(more);
        status
    };
    let deleted = json!({ "operation": VM, "since": 0, "reason": "delete" });
    let sooner = format!("web is deleted at 2023-11-14T22:13:20Z, used or not; {KEEPS}");
    let mut all = JoinSet::new();
    for (kept, status, hangs, says) in [
        // It takes the node longer than anybody waits here.
        (
            0,
            down(json!({ "lock": deleted })),
            false,
            "web is being deleted\n".to_owned(),
        ),
        (0, down(json!({})), false, String::new()),
        (600, down(json!({})), true, String::new()),
        // Somebody else has started it.
        (600, json!({ "phase": "running" }), false, String::new()),
        (
            600,
            down(json!({ "deleteAt": THEN + 1, "expiresAt": THEN })),
            false,
            sooner,
        ),
    ] {
        let vm = vm(&ephemeral(3_600, kept), &status);
        let looks = AtomicUsize::new(0);
        let node = Node::start(move |seen| match seen.op.id {
            "vm.stop" | "operation.get" => ok(&operation("succeeded")),
            _ if looks.fetch_add(1, Ordering::SeqCst) > 1 && hangs => Answer::NoReply,
            _ => ok(&vm),
        });
        all.spawn(async move {
            let began = Instant::now();
            let output = node.roost(&["vm", "stop", "web"]).await;
            assert!(began.elapsed() < Duration::from_secs(10), "{status}");
            let before = if kept == 0 { GOES } else { "" };
            assert_eq!(said(&output), format!("{before}{says}"), "{status}");
            assert!(output.stdout.starts_with(b"name"), "{output:?}");
        });
    }
    all.join_all().await;
}

/// The stop would not reach it either.
#[test]
fn nobody_is_asked_about_a_stop_if_the_node_cannot_be_reached() {
    let fleet = Runtime::new().unwrap();
    let laptop = fleet.block_on(async {
        let (_home, node, _) = listening().await;
        node.ok(INIT).await;
        laptop(&node).await
    });
    // The node ends with it.
    fleet.shutdown_background();
    let args = ["--context", "home", "vm", "stop", "web"];
    let mut terminal = Terminal::start_with(&laptop, &args, b"", |_| {});
    assert_eq!(terminal.wait_within(Duration::from_secs(60)), Some(1));
    assert!(terminal.shows("cannot reach the node"));
    assert!(!terminal.shows("Type "));
}

/// Of a VM that goes then.
const THEN: u64 = 1_700_000_000_000;

fn goes_then() -> String {
    format!("web is deleted at 2023-11-14T22:13:20Z, unless somebody starts it; {KEEPS}")
}

const QUESTION: &str = "Type web to go on: ";

fn stops(node: &Node) -> bool {
    node.seen().iter().any(|seen| seen.op.id == "vm.stop")
}

/// shows vm.idle on any
#[tokio::test(flavor = "multi_thread")]
async fn whoever_can_answer_is_asked_before_a_stop_after_which_the_vm_goes_sooner() {
    let up = || json!({ "phase": "running" });
    // Here the times are in seconds from the moment that somebody asks.
    let down = || json!({ "phase": "stopped", "deleteAt": 7 * DAY });
    let stop = json!({
        "reason": "crashed", "detail": "it did", "at": 1, "incarnation": VM,
    });
    let longer = |last: Value| {
        let mut status = down();
        status["keptLonger"] = "for 7d, because it is so".into();
        status["lastStop"] = last;
        status
    };
    let mut unknown = longer(Value::Null);
    unknown["conditions"] = json!([{
        "kind": "lastStop", "ok": false, "message": "the host does not say", "since": 1,
    }]);
    let mut undated = longer(stop.clone());
    undated["deleteAt"] = Value::Null;
    undated["phase"] = "failed".into();
    let in_1h = ", in 1h, but goes 10m after this stop; ";
    let in_3h = ", in 3h, but goes 10m after this stop; ";
    let has_0 = "web has `--keep-stopped 0`, so stopping it deletes it within seconds";
    let soon = ", in 7d, but goes 10m after this stop; ";
    let at_once = ", in 7d, but goes within seconds of this stop; ";
    let undated_soon = "web is kept for now, but goes 10m after this stop; ";
    let with = |time: &str, seconds: i64| {
        let mut status = longer(stop.clone());
        status[time] = seconds.into();
        status
    };
    for (kept, status, more, asks, types, exits) in [
        (0, up(), None, has_0, "web\n", 0),
        // One that is down goes with a stop as well.
        (0, down(), None, has_0, "web\n", 0),
        (0, up(), Some("--force"), has_0, "web\n", 0),
        (0, up(), None, has_0, "yes\n", 2),
        (0, up(), Some("--no-wait"), has_0, "\n", 2),
        (0, up(), Some("--yes"), "", "", 0),
        (600, up(), None, "", "", 0),
        (600, down(), None, "", "", 0),
        (600, longer(stop.clone()), None, soon, "web\n", 0),
        (600, longer(stop.clone()), None, soon, "no\n", 2),
        (600, longer(stop.clone()), Some("--yes"), "", "", 0),
        (0, longer(stop.clone()), None, at_once, "no\n", 2),
        (600, undated, None, undated_soon, "no\n", 2),
        // Its hard end comes sooner than the week, and the stop ends it sooner still, or not.
        (600, with("expiresAt", 3 * HOUR), None, in_3h, "no\n", 2),
        (600, with("expiresAt", 5 * MINUTE), None, "", "", 0),
        (600, with("expiresAt", 8 * DAY), None, soon, "no\n", 2),
        // Little is left of the week, and the stop leaves the VM less than that, or more.
        (600, with("deleteAt", HOUR), None, in_1h, "no\n", 2),
        (7_200, with("deleteAt", HOUR), None, "", "", 0),
        // It has never run, so a stop ends nothing, or the node cannot tell.
        (600, longer(Value::Null), None, "", "", 0),
        (0, longer(Value::Null), None, "", "", 0),
        (600, unknown, None, soon, "no\n", 2),
    ] {
        let mut now = status.clone();
        for time in ["deleteAt", "expiresAt"] {
            if let Some(seconds) = status[time].as_i64() {
                now[time] = from_now(seconds);
            }
        }
        let vm = vm(&ephemeral(3_600, kept), &now);
        let node = Node::start(move |seen| match seen.op.id {
            "vm.stop" | "operation.get" => ok(&operation("succeeded")),
            _ => ok(&vm),
        });
        let args: Vec<_> = ["vm", "stop", "web"].into_iter().chain(more).collect();
        let mut terminal = Terminal::start(&node, &args);
        if !asks.is_empty() {
            terminal.expect(QUESTION);
            assert!(terminal.shows(asks), "{args:?} {status}");
            assert!(terminal.shows("`roost vm set web --persistent` before that keeps it"));
            assert!(!stops(&node), "{args:?}");
            terminal.type_in(types.as_bytes());
        }
        assert_eq!(terminal.wait(), Some(exits), "{args:?} {status}");
        assert_eq!(terminal.shows(QUESTION), !asks.is_empty(), "{args:?}");
        assert_eq!(stops(&node), exits == 0, "{args:?}");
    }
}

/// Nobody could know what to answer, and the program would seem to hang.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_is_asked_who_does_not_see_the_question() {
    let vm = vm(&ephemeral(3_600, 0), &json!({}));
    let node = Node::start(move |seen| match seen.op.id {
        "vm.stop" => ok(&operation("running")),
        _ => ok(&vm),
    });
    let args = ["vm", "stop", "web", "--no-wait"];
    let mut terminal = Terminal::start_with(&node, &args, b"", |command| {
        command.env("ROOST_INSTANCE", "roost-test");
        command.stderr(Stdio::null());
    });
    assert_eq!(terminal.wait(), Some(0));
    assert!(stops(&node));
}

/// People stop a VM because something hangs.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_cannot_hear_what_a_stop_does_is_asked_and_a_script_goes_on() {
    let could_not = "roost: could not check whether a stop deletes web: ";
    let args = ["vm", "stop", "web", "--force", "--no-wait"];
    for (look, says_who) in [
        (None, true),
        (Some(ProblemCode::Internal), true),
        // Whoever may stop a VM may perhaps not look at it.
        (Some(ProblemCode::Forbidden), true),
        (Some(ProblemCode::Forbidden), false),
    ] {
        let node = || {
            Node::start(move |seen| match seen.op.id {
                "vm.stop" => ok(&operation("running")),
                "whoami.get" if says_who => everything(seen),
                "whoami.get" => Answer::NoReply,
                _ => look.map_or(Answer::NoReply, problem),
            })
        };
        let script = node();
        let began = Instant::now();
        let output = script.roost(&args).await;
        assert!(began.elapsed() < Duration::from_secs(10));
        assert!(said(&output).starts_with(could_not), "{output:?}");
        assert!(stops(&script));
        for (more, types, exits) in [
            (None, Some("web\n"), 0),
            (None, Some("\n"), 2),
            (Some("--yes"), None, 0),
        ] {
            let node = node();
            let args: Vec<_> = args.into_iter().chain(more).collect();
            let mut terminal = Terminal::start(&node, &args);
            if let Some(types) = types {
                terminal.expect(QUESTION);
                assert!(!stops(&node));
                terminal.type_in(types.as_bytes());
            }
            assert_eq!(terminal.wait(), Some(exits));
            assert!(terminal.shows(could_not));
            assert_eq!(stops(&node), exits == 0);
        }
    }
    // There is nothing to ask about.
    let empty = Node::start(|_| problem(ProblemCode::NotFound));
    let mut terminal = Terminal::start(&empty, &args);
    assert_eq!(terminal.wait(), Some(4));
    assert!(!terminal.shows(could_not));
}

/// The node would refuse the stop as well.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_is_asked_whom_the_node_refuses_altogether() {
    let (forbidden, unknown) = (ProblemCode::Forbidden, ProblemCode::Unauthenticated);
    for (look, whoami, asks) in [
        (unknown, unknown, 0),
        (forbidden, forbidden, 1),
        (forbidden, unknown, 1),
    ] {
        let node = Node::start(move |seen| match seen.op.id {
            "whoami.get" => problem(whoami),
            _ => problem(look),
        });
        let mut terminal = Terminal::start(&node, &["vm", "stop", "web"]);
        assert_eq!(terminal.wait(), Some(3), "{look} {whoami}");
        assert!(terminal.shows("because the test says so"));
        assert!(!terminal.shows("could not check"), "{look} {whoami}");
        assert!(!terminal.shows("Type "), "{look} {whoami}");
        assert!(!stops(&node), "{look} {whoami}");
        let seen = node.seen();
        let whoami = seen.iter().filter(|seen| seen.op.id == "whoami.get");
        assert_eq!(whoami.count(), asks, "{look}");
    }
}

/// Only a stop deletes a VM. Whoever starts one that somebody else deletes meanwhile has to know.
#[tokio::test(flavor = "multi_thread")]
async fn a_vm_that_is_gone_after_its_start_is_a_failure() {
    let node = Node::start(move |seen| match seen.op.id {
        "vm.start" | "vm.restart" | "vm.reset" => ok(&operation("running")),
        "operation.get" => ok(&operation("succeeded")),
        _ => problem(ProblemCode::NotFound),
    });
    for verb in ["start", "restart", "reset"] {
        node.fails(&["vm", verb, "web"], 4).await;
    }
}

/// shows vm.idle on any
#[tokio::test(flavor = "multi_thread")]
async fn whoever_changes_how_long_a_vm_lives_hears_what_comes_of_it() {
    let stays = json!({ "persistent": true });
    let timers = "web is stopped once nobody has used it for 1h, and deleted";
    let week = format!("{timers} once it has been stopped for 7d; {KEEPS}");
    let at_once = format!("{timers} with its next stop; {KEEPS}");
    // For how long a VM that is down is kept does not follow from its spec alone.
    let dated = goes_then();
    let lets_go = dated.replace('\n', ", and `roost vm delete web` lets it go now\n");
    let (up, down) = (json!({ "phase": "running" }), json!({ "phase": "stopped" }));
    let (long, short) = (ephemeral(3_600, 604_800), ephemeral(3_600, 0));
    let (half, hour) = (ephemeral(3_600, 1_800), ephemeral(3_600, 3_600));
    let hard = json!({ "persistent": false, "deleteAfterSeconds": 60 });
    let ends = json!({ "phase": "stopped", "expiresAt": 1_700_000_000_000_u64 });
    let used_or_not = format!("web is deleted at 2023-11-14T22:13:20Z, used or not; {KEEPS}");
    for (before, after, status, option, says) in [
        (&stays, &long, &up, "--ephemeral", week.clone() + GOES_ON),
        (
            &stays,
            &short,
            &up,
            "--keep-stopped=0",
            at_once.clone() + GOES_ON,
        ),
        (&stays, &long, &down, "--ephemeral", dated.clone()),
        (&long, &short, &down, "--keep-stopped=0", lets_go.clone()),
        (&long, &half, &down, "--keep-stopped=30m", lets_go),
        (&long, &hour, &down, "--keep-stopped=1h", dated),
        (&long, &short, &down, "--dry-run", at_once),
        (&stays, &hard, &ends, "--delete-after=2h", used_or_not),
        (&long, &stays, &down, "--persistent", String::new()),
        (&long, &long, &up, "--memory=1G", String::new()),
    ] {
        let (before, after) = (vm(before, status), vm(after, status));
        let is_changed = AtomicBool::new(false);
        let node = Node::start(move |seen| match seen.op.id {
            "vm.patch" => {
                is_changed.store(true, Ordering::SeqCst);
                ok(&json!({ "changed": true, "object": after }))
            }
            _ if is_changed.load(Ordering::SeqCst) => {
                // The node has looked at the VM again.
                let mut after = after.clone();
                after["status"]["deleteAt"] = 1_700_000_000_000_u64.into();
                if after["spec"]["keepStoppedSeconds"].as_u64() < Some(3_600) {
                    after["status"]["keptLonger"] = "for 7d, because it is so".into();
                }
                ok(&after)
            }
            _ => ok(&before),
        });
        let output = node.roost(&["vm", "set", "web", "--cpus=2", option]).await;
        assert_eq!(said(&output), says, "{option}");
        // Nobody waits for a date that does not come.
        let looks = node
            .seen()
            .iter()
            .filter(|seen| seen.op.id == "vm.get")
            .count();
        let is_dated = says.contains("unless somebody starts it");
        assert_eq!(looks, if is_dated { 2 } else { 1 }, "{option}");
    }
}

/// It may hang because of the VM, and the change is done.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_changes_a_vm_does_not_wait_long_for_its_date() {
    for (look, says) in [
        (
            (|| Answer::NoReply) as fn() -> Answer,
            "web is stopped once nobody has used it for 1h, and deleted with its next stop; ",
        ),
        // It was not to be kept before that either.
        (|| problem(ProblemCode::NotFound), "web is deleted by now\n"),
    ] {
        let status = json!({ "phase": "stopped" });
        let before = vm(&ephemeral(3_600, 60), &status);
        let after = vm(&ephemeral(3_600, 0), &status);
        let is_changed = AtomicBool::new(false);
        let node = Node::start(move |seen| match seen.op.id {
            "vm.patch" => {
                is_changed.store(true, Ordering::SeqCst);
                ok(&json!({ "changed": true, "object": after }))
            }
            _ if is_changed.load(Ordering::SeqCst) => look(),
            _ => ok(&before),
        });
        let began = Instant::now();
        let output = node.roost(&["vm", "set", "web", "--keep-stopped=0"]).await;
        assert!(began.elapsed() < Duration::from_secs(10));
        assert!(said(&output).starts_with(says), "{output:?}");
    }
}
