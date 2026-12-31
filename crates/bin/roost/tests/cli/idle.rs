//! A VM that was stopped because nobody used it comes back for whoever wants something of its guest.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::{Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
};

use roost_api::ProblemCode;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
};

use crate::{
    copy, replies,
    replies::{NODE, OPERATION, VM, everything, operation},
    server::{Answer, Node, Seen, ok, problem},
    streams::{half_close, shout},
};

/// How far the VM is. Its guest was asked to shut down, has done so, or runs.
const ASKED: u8 = 0;
const DOWN: u8 = 1;
const UP: u8 = 2;
/// Deleted together with its stop, because nobody wanted anything of it meanwhile.
const GONE: u8 = 3;

fn vm(state: u8) -> Value {
    let mut vm = replies::vm();
    let status = &mut vm["status"];
    if state == ASKED {
        status["lock"] = json!({ "operation": OPERATION, "since": 0, "reason": "idle" });
    }
    // One that is up keeps the reason why it was down before.
    if state != ASKED {
        status["lastStop"] = stop("idle");
    }
    if state == DOWN {
        status["phase"] = "stopped".into();
        status["desiredPower"] = "stopped".into();
        status["agent"] = json!({ "state": "absent", "version": null, "addresses": [] });
    }
    vm
}

fn stop(reason: &str) -> Value {
    json!({ "incarnation": VM, "reason": reason, "detail": "nobody used it", "at": 0 })
}

/// Whoever waits for the end of the idle stop finds the VM in the state `then`.
fn node(from: u8, then: u8, guest: impl Fn(&Seen) -> Answer + Send + Sync + 'static) -> Node {
    let state = AtomicU8::new(from);
    let is_wanted = AtomicBool::new(false);
    Node::start(move |seen| {
        let now = state.load(Ordering::SeqCst);
        if ["vm.exec", "vm.connect", "vm.start"].contains(&seen.op.id) {
            is_wanted.store(true, Ordering::SeqCst);
        }
        match seen.op.id {
            _ if now == GONE => problem(ProblemCode::NotFound),
            "vm.get" => ok(&vm(now)),
            "operation.get" => {
                assert_eq!(seen.query("node"), Some(NODE));
                let is_wanted = is_wanted.load(Ordering::SeqCst);
                if now == ASKED {
                    state.store(if is_wanted { then } else { GONE }, Ordering::SeqCst);
                }
                // An idle stop fails if the guest stays up.
                let failed = now == ASKED && then == UP;
                ok(&operation(if failed { "failed" } else { "succeeded" }))
            }
            "vm.start" if now == DOWN => {
                state.store(UP, Ordering::SeqCst);
                ok(&operation("running"))
            }
            "vm.exec" | "vm.connect" if now == UP => guest(seen),
            "vm.exec" | "vm.connect" if now == DOWN => problem(ProblemCode::Conflict),
            "vm.exec" | "vm.connect" | "vm.start" => problem(ProblemCode::Locked),
            _ => everything(seen),
        }
    })
}

fn starts(node: &Node) -> usize {
    let seen = node.seen();
    let starts = seen.iter().filter(|seen| seen.op.id == "vm.start");
    // The name can be that of another VM by then.
    starts
        .inspect(|seen| assert_eq!(seen.path, format!("/v1/vms/{VM}/start")))
        .count()
}

fn said(output: &Output) -> &str {
    str::from_utf8(&output.stderr).unwrap()
}

const SHUTS_DOWN: &str =
    "roost: web is shutting down, because nobody used it; it starts again after that\n";
const STARTS: &str = "roost: web was stopped, because nobody used it; starting it\n";
const OTHERS_START: &str =
    "roost: web was stopped, because nobody used it; somebody is starting it already\n";

/// shows vm.idle on any
#[tokio::test(flavor = "multi_thread")]
async fn a_command_starts_a_vm_that_nobody_used_and_says_so_beside_the_output() {
    // During the stop the node only hears that somebody wants a start, and refuses it.
    for (from, asks, told) in [
        (DOWN, 1, STARTS.to_owned()),
        (ASKED, 2, format!("{SHUTS_DOWN}{STARTS}")),
    ] {
        let idle = node(from, DOWN, |_| shout(42));
        let output = (idle.roost_with(&["vm", "exec", "web", "--", "cat"], b"hello")).await;
        assert_eq!(output.status.code(), Some(42), "{}", said(&output));
        assert_eq!(output.stdout, b"HELLO");
        assert_eq!(said(&output), format!("{told}hello"));
        assert_eq!(starts(&idle), asks);

        let idle = node(from, DOWN, |_| half_close());
        let args = ["vm", "connect", "--stdio", "web", "80"];
        let output = idle.roost_with(&args, b"abc").await;
        assert!(output.status.success(), "{}", said(&output));
        assert_eq!(output.stdout, b"cba");
        assert_eq!(said(&output), told);
        assert_eq!(starts(&idle), asks);

        let idle = node(from, DOWN, copy::guest);
        let file = idle.write("file", "hello");
        let copied = idle.path("copied");
        let output = idle
            .roost(&["vm", "cp", &file, &format!("web:{}", copied.display())])
            .await;
        assert!(output.status.success(), "{}", said(&output));
        assert_eq!(fs::read(&copied).unwrap(), b"hello");
        assert!(output.stdout.is_empty());
        assert!(said(&output).starts_with(&told), "{}", said(&output));
        assert_eq!(starts(&idle), asks);
    }
}

/// Whoever says who logs in is the guest, so it has to be up before ssh begins.
#[tokio::test(flavor = "multi_thread")]
async fn ssh_begins_once_the_vm_is_up() {
    for (from, asks) in [(ASKED, 2), (DOWN, 1)] {
        let idle = node(from, DOWN, |_| panic!("ssh does nothing here"));
        fs::create_dir(idle.path("bin")).unwrap();
        let ssh = idle.write("bin/ssh", "#!/bin/sh\necho ssh \"$@\"\n");
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
        let output = idle.roost(&["vm", "ssh", "web", "uptime"]).await;
        assert!(output.status.success(), "{}", said(&output));
        let text = str::from_utf8(&output.stdout).unwrap();
        assert!(text.starts_with("ssh -o ProxyCommand="), "{text}");
        assert!(said(&output).contains(STARTS), "{}", said(&output));
        assert_eq!(starts(&idle), asks);
        assert_eq!(idle.seen().last().unwrap().op.id, "vm.get");
    }
}

/// Whoever listens gets a VM that is up, also for a connection that comes after a long time.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_brings_the_vm_back_as_well() {
    let is_idle_again = Arc::new(AtomicBool::new(false));
    let idles = is_idle_again.clone();
    let idle = Node::start(move |seen| match seen.op.id {
        "vm.get" if idles.load(Ordering::SeqCst) => ok(&vm(DOWN)),
        "vm.connect" if idles.load(Ordering::SeqCst) => problem(ProblemCode::Conflict),
        "vm.start" => {
            idles.store(false, Ordering::SeqCst);
            ok(&operation("succeeded"))
        }
        "vm.get" => ok(&vm(UP)),
        "vm.connect" => half_close(),
        _ => everything(seen),
    });
    is_idle_again.store(true, Ordering::SeqCst);
    let mut child = (idle.command(&["vm", "connect", "web", "80"]))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = lines.next_line().await.unwrap().unwrap();
    let address = first.split(' ').next().unwrap().to_owned();
    assert_eq!(starts(&idle), 1);

    is_idle_again.store(true, Ordering::SeqCst);
    let mut connection = TcpStream::connect(&address).await.unwrap();
    connection.write_all(b"one").await.unwrap();
    connection.shutdown().await.unwrap();
    let mut reply = String::new();
    connection.read_to_string(&mut reply).await.unwrap();
    assert_eq!(reply, "eno");
    assert_eq!(starts(&idle), 2);
    child.kill().await.unwrap();
}

/// Without a connection there is nothing yet by which the node could tell that somebody waits.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_listens_keeps_a_vm_that_would_go_with_its_stop() {
    let idle = node(ASKED, DOWN, |_| half_close());
    let mut child = (idle.command(&["vm", "connect", "web", "80"]))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = lines.next_line().await.unwrap();
    assert!(first.is_some_and(|line| line.contains(" -> web port 80")));
    assert_eq!(starts(&idle), 2);
    child.kill().await.unwrap();
}

/// Its guest said no, or somebody else was sooner.
#[tokio::test(flavor = "multi_thread")]
async fn a_vm_that_is_up_after_all_is_not_started() {
    let exec = ["vm", "exec", "web", "--", "cat"];
    let stays = node(ASKED, UP, |_| shout(0));
    let output = stays.roost_with(&exec, b"hello").await;
    assert_eq!(output.stdout, b"HELLO", "{}", said(&output));
    // The one with which it kept the VM while that was shutting down.
    assert_eq!(starts(&stays), 1);

    // Somebody else has begun to start it, and this person might not be allowed to.
    let looks = AtomicU8::new(0);
    let begun = Node::start(move |seen| match seen.op.id {
        "vm.get" => {
            let looks = looks.fetch_add(1, Ordering::SeqCst);
            let mut vm = vm(if looks < 2 { DOWN } else { UP });
            let status = &mut vm["status"];
            match looks {
                0 => {
                    let lock = json!({ "operation": OPERATION, "since": 0, "reason": "start" });
                    status["lock"] = lock;
                }
                1 => status["phase"] = "starting".into(),
                _ => {}
            }
            ok(&vm)
        }
        _ if looks.load(Ordering::SeqCst) > 2 => shout(0),
        _ => problem(ProblemCode::Locked),
    });
    let output = begun.roost_with(&exec, b"hello").await;
    assert_eq!(output.stdout, b"HELLO", "{}", said(&output));
    assert_eq!(said(&output), format!("{OTHERS_START}hello"));
    assert_eq!(starts(&begun), 0);

    let is_refused = AtomicBool::new(false);
    let back = Node::start(move |seen| match seen.op.id {
        "vm.get" => ok(&vm(UP)),
        _ if is_refused.swap(true, Ordering::SeqCst) => shout(0),
        _ => problem(ProblemCode::Conflict),
    });
    let output = back.roost_with(&exec, b"hello").await;
    assert_eq!(output.stdout, b"HELLO", "{}", said(&output));
    assert_eq!(starts(&back), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_that_is_down_for_another_reason_stays_down() {
    let reasons = [
        "requested",
        "guest",
        "guestPanic",
        "expired",
        "forced",
        "crashed",
        "hostShutdown",
        "something new",
    ];
    let reasons = reasons.map(stop).into_iter().chain([Value::Null]);
    for last_stop in reasons {
        let down = {
            let last_stop = last_stop.clone();
            Node::start(move |seen| match seen.op.id {
                "vm.get" => {
                    let mut vm = vm(DOWN);
                    vm["status"]["lastStop"] = last_stop.clone();
                    ok(&vm)
                }
                _ => problem(ProblemCode::Conflict),
            })
        };
        for args in [
            &["vm", "exec", "web", "true"][..],
            &["vm", "connect", "--stdio", "web", "80"],
            &["vm", "connect", "web", "80"],
            &["vm", "cp", "web:/a", "."],
        ] {
            let told = down.fails(args, 1).await;
            assert!(!told.contains("nobody used it"), "{last_stop}: {told}");
        }
        assert_eq!(starts(&down), 0, "{last_stop}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_cannot_start_the_vm_hears_why_and_what_helps() {
    for (state, project, code, exits, helps) in [
        (
            DOWN,
            "default",
            ProblemCode::Forbidden,
            3,
            "whoever has vm.power on web can start it with `roost vm start web`\n",
        ),
        (
            DOWN,
            "lab",
            ProblemCode::Forbidden,
            3,
            "`roost vm start web --project lab`",
        ),
        // Waiting for the end of the stop would not help them.
        (
            ASKED,
            "default",
            ProblemCode::Forbidden,
            3,
            "whoever has vm.power on web",
        ),
        (
            DOWN,
            "lab",
            ProblemCode::NoCapacity,
            1,
            "stop another VM on attic, or give this one less with `roost vm set web --project lab \
             --memory`",
        ),
    ] {
        let idle = Node::start(move |seen| match seen.op.id {
            "vm.get" => {
                let mut vm = vm(state);
                vm["metadata"]["project"] = project.into();
                ok(&vm)
            }
            "vm.start" => problem(code),
            _ => problem(ProblemCode::Conflict),
        });
        for args in [
            &["vm", "exec", "web", "true"][..],
            &["vm", "ssh", "web"],
            &["vm", "connect", "web", "80"],
        ] {
            let output = idle.roost(args).await;
            let told = said(&output);
            assert_eq!(output.status.code(), Some(exits), "{args:?}: {told}");
            assert!(output.stdout.is_empty());
            let is_down = if state == ASKED {
                "is shutting down"
            } else {
                "was stopped"
            };
            let why = format!(
                "web {is_down}, because nobody used it, and cannot start again: because the \
                 test says so\n"
            );
            assert!(told.contains(&why), "{told}");
            assert!(told.contains(helps), "{told}");
        }
        assert!(idle.seen().iter().all(|seen| seen.op.id != "operation.get"));
    }
    // The operation can find out later that it cannot be.
    let idle = Node::start(move |seen| match seen.op.id {
        "vm.get" => ok(&vm(DOWN)),
        "vm.start" => {
            let mut failed = operation("failed");
            failed["error"] = json!({
                "type": "about:blank", "title": "Conflicts", "status": 409, "code": "conflict",
                "detail": "the image is gone", "fields": [],
            });
            ok(&failed)
        }
        _ => problem(ProblemCode::Conflict),
    });
    let told = idle.fails(&["vm", "exec", "web", "true"], 1).await;
    assert!(
        told.contains("cannot start again: the image is gone"),
        "{told}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_waits_too_long_learns_how_to_wait_on() {
    for state in [ASKED, DOWN] {
        let idle = Node::start(move |seen| match seen.op.id {
            "vm.get" => ok(&vm(state)),
            "vm.start" if state == DOWN => ok(&operation("running")),
            "operation.get" => ok(&operation("running")),
            _ => problem(ProblemCode::Locked),
        });
        let args = ["vm", "exec", "web", "--timeout", "1s", "true"];
        let told = idle.fails(&args, 5).await;
        let goes_on = format!("`roost op wait {OPERATION} --node {NODE}`");
        assert!(told.contains(&goes_on), "{told}");
    }
}

/// What the person may do without looking at the VM is all that they hear about.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_may_not_look_at_the_vm_hears_the_first_refusal() {
    let node = Node::start(|seen| match seen.op.id {
        "vm.get" => problem(ProblemCode::Forbidden),
        _ => problem(ProblemCode::Conflict),
    });
    let told = node.fails(&["vm", "exec", "web", "true"], 1).await;
    assert!(told.contains("Conflicts with the current state"), "{told}");
}

/// A script that does not want to wait does not want to start anything either.
#[tokio::test(flavor = "multi_thread")]
async fn without_waiting_nothing_is_started() {
    for from in [ASKED, DOWN] {
        let idle = node(from, DOWN, |_| shout(0));
        for args in [
            &["vm", "exec", "--no-wait", "web", "true"][..],
            &["vm", "connect", "--no-wait", "--stdio", "web", "80"],
        ] {
            let told = idle.fails(args, 1).await;
            assert!(told.contains("without --no-wait"), "{told}");
        }
        assert_eq!(starts(&idle), 0);
    }
}

/// A VM that goes down again and again is not brought up again and again.
#[tokio::test(flavor = "multi_thread")]
async fn a_vm_is_started_once() {
    let idle = Node::start(move |seen| match seen.op.id {
        "vm.get" => ok(&vm(DOWN)),
        "vm.start" => ok(&operation("succeeded")),
        _ => problem(ProblemCode::Conflict),
    });
    idle.fails(&["vm", "exec", "web", "true"], 1).await;
    assert_eq!(starts(&idle), 1);
}
