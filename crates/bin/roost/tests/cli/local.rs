//! `roost local`, which only has roostd manage the node of this machine.

use std::fs;

use serde_json::json;

use crate::{
    machine::{
        current, fails, fake_roostd, has_system_service, in_a_guest, json as json_of, ok, run,
        runs, save_current,
    },
    replies::everything,
    server::Node,
};

fn device() -> Node {
    Node::start(|_| panic!("nothing leads to this instance"))
}

/// shows local.start on any
/// shows local.stop on any
/// shows local.status on any
#[tokio::test(flavor = "multi_thread")]
async fn roost_local_hands_its_arguments_to_roostd() {
    let node = device();
    fake_roostd(&node, "");
    save_current(&node, "home");
    let mut lines: Vec<(&[&str], &str)> = vec![
        (&["local", "start"], "user up --instance default"),
        (&["local", "stop"], "user down --instance default"),
        (
            &["local", "stop", "--stop-vms"],
            "user down --instance default --stop-vms",
        ),
        (&["local", "status"], "user status --instance default"),
        (
            &["--instance", "dev", "local", "start"],
            "user up --instance dev",
        ),
        (
            &["local", "status", "--instance", "dev"],
            "user status --instance dev",
        ),
    ];
    if cfg!(target_os = "macos") {
        let error = fails(&node, &["local", "stop", "--purge"], 2).await;
        assert!(error.contains("--purge"), "{error}");
    } else {
        lines.push((
            &["local", "stop", "--purge"],
            "user down --instance default --purge",
        ));
    }
    for (args, expected) in &lines {
        ok(&node, args).await;
        assert_eq!(runs(&node).last().unwrap(), expected, "{args:?}");
    }
    assert_eq!(runs(&node).len(), lines.len());

    // The context hides the instance from the other commands, and not from these.
    let both = [("ROOST_INSTANCE", "dev"), ("ROOST_CONTEXT", "home")];
    let output = run(&node, &["local", "stop"], &both, "").await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(runs(&node).last().unwrap(), "user down --instance dev");
    assert_eq!(current(&node).as_deref(), Some("home"));
}

#[tokio::test(flavor = "multi_thread")]
async fn roost_local_does_not_go_through_a_context_or_another_node() {
    let node = device();
    fake_roostd(&node, "");
    for args in [
        &["--context", "home", "local", "start"][..],
        &["local", "stop", "--context", "local"],
        &["--via", "attic", "local", "status"],
    ] {
        let error = fails(&node, args, 2).await;
        assert!(error.contains("manages this machine"), "{error}");
    }
    assert!(runs(&node).is_empty(), "{:?}", runs(&node));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_roostd_that_fails_or_is_missing_fails_the_command() {
    let node = device();
    for verb in ["start", "stop", "status"] {
        let error = fails(&node, &["local", verb], 1).await;
        for said in ["`roost-node`", "`roost login`"] {
            assert!(error.contains(said), "{verb}: {error}");
        }
    }
    fake_roostd(&node, "echo 'no room' >&2\nexit 1");
    for verb in ["start", "stop", "status"] {
        let error = fails(&node, &["local", verb], 1).await;
        assert!(error.contains("no room"), "{verb}: {error}");
    }
    assert_eq!(runs(&node).len(), 3);
    assert_eq!(current(&node), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn roost_local_says_in_json_whether_the_node_runs() {
    let node = device();
    // What roostd prints must not get into the JSON.
    fake_roostd(&node, "echo 'roostd says something'");
    save_current(&node, "home");
    let status = json_of(&node, &["local", "status"], &[]).await;
    assert_eq!(status, json!({ "instance": "default", "running": false }));
    node.listen("default", everything);
    for verb in ["start", "status"] {
        let done = json_of(&node, &["local", verb], &[]).await;
        assert_eq!(done, json!({ "instance": "default", "running": true }));
    }
    let stopped = json_of(&node, &["local", "stop", "--instance", "dev"], &[]).await;
    assert_eq!(stopped, json!({ "instance": "dev", "running": false }));
    assert_eq!(current(&node).as_deref(), Some("home"));
}

#[tokio::test(flavor = "multi_thread")]
async fn starting_a_node_keeps_a_selected_fleet_and_says_how_to_switch() {
    if in_a_guest() {
        return;
    }
    let node = device();
    fake_roostd(&node, "");
    save_current(&node, "home");
    let (stdout, _) = ok(&node, &["local", "start"]).await;
    let kept = "Commands still go to home (saved). Switch with `roost context use local`.";
    assert!(stdout.contains(kept), "{stdout}");
    assert_eq!(current(&node).as_deref(), Some("home"));

    // Selecting it would change nothing while the variable is set.
    let output = run(&node, &["local", "start"], &[("ROOST_CONTEXT", "home")], "").await;
    let stdout = String::from_utf8(output.stdout).unwrap();
    let kept = "Commands still go to home (ROOST_CONTEXT). Use `--context local` for this node.";
    assert!(stdout.contains(kept), "{stdout}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_selection_that_leads_nowhere_does_not_fail_roost_local() {
    let damaged = device();
    save_current(&damaged, "not a name");
    let leftover = device();
    save_current(&leftover, "home");
    fs::create_dir_all(leftover.path("config/roost/contexts")).unwrap();
    leftover.write("config/roost/contexts/local.toml", "");
    for (node, variables) in [
        (damaged, &[][..]),
        (leftover, &[("ROOST_CONTEXT", "local")][..]),
    ] {
        fake_roostd(&node, "");
        let output = run(&node, &["local", "start"], variables, "").await;
        assert!(output.status.success(), "{output:?}");
        assert!(!output.stderr.is_empty(), "{output:?}");
        let said = String::from_utf8(output.stdout).unwrap();
        assert!(said.contains("The local node is running."), "{said}");
        for verb in ["start", "status", "stop"] {
            let done = json_of(&node, &["local", verb], variables).await;
            assert_eq!(done, json!({ "instance": "default", "running": false }));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_first_start_of_the_default_instance_selects_it() {
    if has_system_service() || in_a_guest() {
        return;
    }
    let node = device();
    fake_roostd(&node, "");
    for args in [
        &["local", "status"][..],
        &["local", "stop"],
        &["local", "start", "--instance", "dev"],
    ] {
        ok(&node, args).await;
        assert_eq!(current(&node), None, "{args:?}");
    }
    let (stdout, _) = ok(&node, &["local", "start"]).await;
    assert!(stdout.contains("Commands now use it."), "{stdout}");
    assert_eq!(current(&node).as_deref(), Some("local"));
}
