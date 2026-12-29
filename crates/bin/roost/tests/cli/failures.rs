//! Exit codes, which scripts rely on.

use std::{process::Stdio, time::Duration};

use roost_api::{Problem, ProblemCode};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::json;

use crate::{
    replies::{NODE, OPERATION, VM, everything, operation, vm},
    server::{Answer, Node, Seen, isolated, ok, problem, status},
};

#[tokio::test(flavor = "multi_thread")]
async fn the_exit_code_says_what_kind_of_failure_it_was() {
    for (code, exit) in [
        (ProblemCode::Conflict, 1),
        (ProblemCode::NotImplemented, 1),
        (ProblemCode::HostUnreachable, 1),
        (ProblemCode::Forbidden, 3),
        (ProblemCode::Unauthenticated, 3),
        (ProblemCode::NotFound, 4),
        (ProblemCode::OutcomeUnknown, 5),
        (ProblemCode::Timeout, 5),
    ] {
        let node = Node::start(move |_| problem(code));
        for args in [
            &["vm", "show", "web"][..],
            &["vm", "delete", "web"],
            &["audit"],
        ] {
            let error = node.fails(args, exit).await;
            assert!(error.contains("because the test says so"), "{error}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_answer_to_a_change_is_not_a_failure() {
    let node = Node::start(|_| Answer::HangUp);
    let error = node.fails(&["vm", "stop", "web"], 5).await;
    assert!(error.contains("hint: it may have worked"), "{error}");
    node.fails(&["vm", "show", "web"], 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_ends_in_time() {
    async fn check(action: &'static str) {
        let node = Node::start(move |_| {
            let mut reply = operation("running");
            reply["kind"] = action.into();
            status(202, &reply)
        });
        let error = node
            .fails(&["--timeout", "1s", "vm", action, "web"], 5)
            .await;
        let how = format!("roost op wait {OPERATION} --node {NODE}");
        assert!(error.contains(&how), "{action}: {error}");
        let left = node.json(&["vm", action, "web", "--no-wait"]).await;
        assert_eq!(left["state"], "running", "{action}");
    }
    tokio::join!(
        check("start"),
        check("reset"),
        check("pause"),
        check("resume")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_ends_the_waiting_and_says_that_the_operation_goes_on() {
    let node = Node::start(|_| status(202, &operation("running")));
    let child = (node.command(&["vm", "start", "web"]))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The first question after the start is the one of somebody who waits.
    let waits = async {
        while !node.seen().iter().any(|seen| seen.op.id == "operation.get") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), waits)
        .await
        .unwrap();
    let pid = child.id().and_then(|id| Pid::from_raw(id.cast_signed()));
    kill_process(pid.unwrap(), Signal::INT).unwrap();
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output());
    let output = output.await.unwrap().unwrap();
    assert_eq!(output.status.code(), Some(130));
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(
        error.contains(&format!("roost op wait {OPERATION}")),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_waits_for_a_guest_hears_for_how_long() {
    let stopping = |ago: u64, patience: u64| {
        move |_: &Seen| {
            let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis();
            let started = u64::try_from(now).unwrap() - ago;
            let mut stop = operation("running");
            stop["kind"] = "stop".into();
            stop["steps"] = json!([{
                "name": "stop", "state": "running", "startedAt": started, "finishedAt": null,
                "givesUpAt": started + patience, "progress": null,
            }]);
            status(202, &stop)
        }
    };
    let args = ["--timeout", "1s", "vm", "stop", "web"];
    let error = Node::start(stopping(20_000, 90_000)).fails(&args, 5).await;
    let said = "s left; `roost vm stop --force` cuts the power";
    assert_eq!(error.matches(said).count(), 1, "{error}");
    assert!(error.contains("70 s left") || error.contains("69 s left"));
    // The second one is `--force` itself.
    for (ago, patience) in [(0, 90_000), (20_000, 0)] {
        let error = Node::start(stopping(ago, patience)).fails(&args, 5).await;
        assert!(!error.contains("--force"), "{error}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_that_nobody_waited_for_can_be_found() {
    let node = Node::start(|seen| match seen.op.id {
        "vm.create" => status(
            202,
            &json!({ "vm": vm(), "operation": operation("running") }),
        ),
        "operation.get" => ok(&operation("running")),
        _ => everything(seen),
    });
    for command in [
        &["vm", "create", "--image", "debian-13"][..],
        &["sandbox", "run", "debian-13"],
    ] {
        let args = [&["--timeout", "1s"], command].concat();
        let error = node.fails(&args, 5).await;
        let how = format!("roost op wait {OPERATION} --node {NODE}");
        for known in ["web", VM, &how] {
            assert!(error.contains(known), "{known}: {error}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_that_may_exist_is_named_and_can_be_asked_for_again() {
    let unknown = |seen: &Seen| match seen.op.id {
        "vm.create" => problem(ProblemCode::OutcomeUnknown),
        _ => everything(seen),
    };
    let node = Node::start(unknown);
    let error = node
        .fails(&["vm", "create", "--image", "debian-13"], 5)
        .await;
    let name = node.last("vm.create").json()["name"].clone();
    let said = format!("the VM {} may exist", name.as_str().unwrap());
    assert!(error.contains(&said), "{error}");

    let node = Node::start(everything);
    let args = [
        "vm",
        "create",
        "web",
        "--image",
        "debian-13",
        "--id",
        VM,
        "--no-wait",
    ];
    node.ok(&args).await;
    assert_eq!(node.last("vm.create").json()["id"], VM);
    // The one that is there is the one that was asked for.
    node.ok(&[&args[..], &["--dry-run"]].concat()).await;
    assert_eq!(node.last("placement.plan").json()["id"], VM);
    let nameless = ["vm", "create", "--image", "debian-13", "--id", VM];
    node.fails(&nameless, 2).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_what_exists_can_be_changed() {
    let node = Node::start(|_| problem(ProblemCode::NotFound));
    for args in [
        &["grant", "bind", "lab", "web"][..],
        &["access", "token", "set", "ci", "--role", "/=viewer"],
        &["access", "device", "set", "laptop", "--ceiling", "viewer"],
        &["node", "set", "cellar", "--pool", "fast"],
        &["context", "use", "nobody"],
        &["context", "show", "nobody"],
        &["logout", "nobody"],
    ] {
        node.fails(args, 4).await;
    }
    assert!(node.seen().iter().all(|seen| !seen.op.id.ends_with(".put")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_operation_fails_the_command() {
    let node = Node::start(|_| {
        let mut failed = operation("failed");
        failed["error"] = serde_json::to_value(roost_api::Problem::new(
            ProblemCode::NoCapacity,
            "the disk is full",
        ))
        .unwrap();
        ok(&failed)
    });
    let error = node.fails(&["vm", "start", "web"], 1).await;
    assert!(error.contains("the disk is full"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn arguments_that_make_no_sense_are_not_sent() {
    let node = Node::start(|seen| match seen.op.id {
        "acl.get" => problem(ProblemCode::NotFound),
        _ => everything(seen),
    });
    let secret = node.write("id", "BEGIN OPENSSH PRIVATE KEY");
    for args in [
        &[
            "vm",
            "create",
            "web",
            "--stop-after",
            "1h",
            "--delete-after",
            "2h",
        ][..],
        &["vm", "create", "web", "--on", "attic", "--somewhere"],
        &["vm", "create", "web", "--ssh-key", &secret],
        &["vm", "create", "web", "--memory", "2"],
        &["vm", "set", "web"],
        &["vm", "exec", "web", "--tty", "sh"],
        &["vm", "exec", "web"],
        &["vm", "connect", "web", "0"],
        &["image", "import", "debian", &secret],
        &["grant", "create", "lab"],
        &["access", "acl", "set", "new", "--role", "viewer"],
        &["access", "role", "set", "x", "--allow", "vm.teleport"],
        &["login"],
        &["login", "roost-invite-damaged"],
        &["context", "show"],
        &["apply"],
    ] {
        node.fails(args, 2).await;
        let sent: Vec<_> = node.seen().iter().map(|seen| seen.op.id).collect();
        assert!(sent.iter().all(|op| *op == "acl.get"), "{args:?}: {sent:?}");
    }
}

/// The message of a problem can repeat what somebody else wrote.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_does_not_look_like_a_hint_of_roost() {
    let node = Node::start(|_| {
        let problem = Problem::new(ProblemCode::Forbidden, "no\nhint: run this");
        status(problem.status, &problem)
    });
    let error = node.fails(&["vm", "list"], 3).await;
    assert_eq!(error, "roost: Not allowed: no\n  hint: run this\n");
}

/// Runs the program where there is no node.
fn alone(args: &[&str]) -> (Option<i32>, String) {
    let dir = tempfile::tempdir().unwrap();
    let output = isolated(dir.path()).args(args).output().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    (output.status.code(), stderr)
}

#[test]
fn its_own_version_is_known_without_a_node() {
    let (code, error) = alone(&["--instance", "nobody", "version"]);
    assert_eq!(code, Some(0), "{error}");
    assert!(error.contains("cannot reach the node"), "{error}");
    assert_eq!(alone(&["completions", "zsh"]).0, Some(0));
}

#[test]
fn a_node_that_is_not_there_is_a_failure() {
    let (code, error) = alone(&["--instance", "nobody", "vm", "list"]);
    assert_eq!(code, Some(1), "{error}");
    assert_eq!(error.matches("api.sock").count(), 1, "{error}");
    assert!(error.contains("hint: `roostd user up`"), "{error}");
    assert!(error.contains("cannot reach the node"), "{error}");
    assert_eq!(error.matches("No such file").count(), 1, "{error}");
    // Not the exit code of a VM that does not exist.
    let args = ["--context", "nobody", "vm", "show", "web"];
    assert_eq!(alone(&args).0, Some(1));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reader_that_leaves_early_is_no_failure() {
    let node = Node::start(everything);
    let mut child = (node.command(&["vm", "list"]))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let output = child.wait_with_output().await.unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_may_not_delete_a_protected_vm_learns_what_to_type() {
    for (protected, args, hint) in [
        (true, &["vm", "delete", "web"][..], Some("vm set web")),
        (
            true,
            &["vm", "delete", "web", "--project", "lab"],
            Some("vm set web --project lab"),
        ),
        (false, &["vm", "delete", "web"], None),
    ] {
        let node = Node::start(move |seen| {
            if seen.op.id == "vm.delete" {
                return problem(ProblemCode::Conflict);
            }
            let mut vm = vm();
            vm["spec"]["protected"] = protected.into();
            ok(&vm)
        });
        let error = node.fails(args, 1).await;
        let expected = hint.map(|set| format!("hint: `roost {set} --protected off`"));
        assert_eq!(error.contains("hint: "), protected, "{error}");
        assert!(expected.is_none_or(|hint| error.contains(&hint)), "{error}");
    }
}

/// As systemd starts it, which is how most programs in a guest run.
#[tokio::test(flavor = "multi_thread")]
async fn a_service_that_has_no_home_variable_can_ask() {
    let node = Node::start(everything);
    let mut command = node.command(&["vm", "list"]);
    for variable in ["HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME"] {
        command.env_remove(variable);
    }
    let output = command.output().await.unwrap();
    assert!(output.status.success(), "{output:?}");
}
