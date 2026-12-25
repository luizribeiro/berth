//! What each command asks the API for, and what it prints.

use berth_api::ProblemCode;
use serde_json::json;

use crate::{
    replies::{NODE, OPERATION, everything, vm},
    server::{Node, ok, problem},
};

/// Every command that calls the API and ends by itself, and the operation that it is for.
fn commands() -> Vec<(Vec<String>, &'static str)> {
    let lines = [
        ("vm list --project default", "vm.list"),
        ("vm show web", "vm.get"),
        ("vm start web", "vm.start"),
        ("vm stop web --grace 10s", "vm.stop"),
        ("vm restart web --force", "vm.restart"),
        ("vm reset web --no-wait", "vm.reset"),
        ("vm delete web --keep-volumes", "vm.delete"),
        ("vm unlock web", "vm.unlock"),
        ("op list", "operation.list"),
        (&format!("op show {OPERATION}"), "operation.get"),
        (
            &format!("op wait {OPERATION} --node {NODE}"),
            "operation.get",
        ),
        ("version", "version.get"),
    ];
    let words = |line: &str| line.split(' ').map(str::to_owned).collect();
    lines.map(|(line, op)| (words(line), op)).into()
}

#[tokio::test(flavor = "multi_thread")]
async fn every_command_works_and_its_json_parses() {
    let node = Node::start(everything);
    for (args, op) in commands() {
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let json = node.json(&args).await;
        assert!(json.is_object(), "{args:?}: {json}");
        node.last(op);
        let table = node.ok(&args).await;
        assert!(!table.is_empty(), "{args:?}");
        assert!(
            !table.contains('{') || op == "vm.patch" || op == "audit.list",
            "{table}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_operation_is_found_on_the_node_that_runs_it() {
    let node = Node::start(|seen| match seen.op.id {
        "operation.get" if seen.query("node").is_none() => problem(ProblemCode::NotFound),
        _ => everything(seen),
    });
    let shown = node.json(&["op", "show", OPERATION]).await;
    assert_eq!(shown["state"], "running");
    let unknown = "018bcfe5-6800-7000-8000-0000000000ff";
    node.fails(&["op", "show", unknown], 4).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_list_says_who_did_not_answer() {
    let node = Node::start(everything);
    let output = node.berth(&["vm", "list"]).await;
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("cellar did not answer: timed out"),
        "{stderr}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_newer_server_is_understood() {
    let node = Node::start(|_| {
        let mut vm = vm();
        vm["status"]["phase"] = "teleporting".into();
        vm["status"]["agent"]["state"] = "dreaming".into();
        vm["status"]["mood"] = json!({ "colour": "blue" });
        vm["metadata"]["zodiac"] = "aries".into();
        vm["spec"]["hologram"] = json!([1, 2]);
        ok(&vm)
    });
    let shown = node.json(&["vm", "show", "web"]).await;
    assert_eq!(shown["status"]["phase"], "unknown");
    assert_eq!(shown["metadata"]["name"], "web");
    assert!(node.ok(&["vm", "show", "web"]).await.contains("unknown"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_from_elsewhere_cannot_reach_the_terminal() {
    let node = Node::start(|_| {
        let mut vm = vm();
        vm["status"]["agent"]["addresses"] = json!(["\x1b]0;owned\x07\u{9b}2J"]);
        ok(&vm)
    });
    for format in ["table", "json"] {
        let shown = node.ok(&["-o", format, "vm", "show", "web"]).await;
        assert!(shown.contains("owned"));
        assert!(!shown.contains(['\x1b', '\x07', '\u{9b}']), "{shown:?}");
    }
}
