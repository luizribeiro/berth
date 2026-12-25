//! What each command asks the API for, and what it prints.

use berth_api::ProblemCode;
use serde_json::json;

use crate::{
    replies::{NODE, OPERATION, VM, everything, vm},
    server::{Node, ok, problem},
};

/// Every command that calls the API and ends by itself, and the operation that it is for.
fn commands(node: &Node) -> Vec<(Vec<String>, &'static str)> {
    let image = node.write("debian.qcow2", "not really an image");
    let digest = "a".repeat(64);
    let lines = [
        ("vm create web --image debian-13", "vm.create"),
        ("vm create --image debian-13 --dry-run", "placement.plan"),
        ("vm list --project default", "vm.list"),
        ("vm show web", "vm.get"),
        ("vm set web --cpus 4 --label a=b", "vm.patch"),
        ("vm set web --memory 1G --dry-run", "vm.patch"),
        ("vm start web", "vm.start"),
        ("vm stop web --grace 10s", "vm.stop"),
        ("vm restart web --force", "vm.restart"),
        ("vm reset web --no-wait", "vm.reset"),
        ("vm delete web --keep-volumes", "vm.delete"),
        ("vm clone web copy", "vm.clone"),
        ("vm unlock web", "vm.unlock"),
        ("sandbox run debian-13 --ttl 5m", "sandbox.run"),
        ("sandbox run debian-13 --dry-run", "placement.plan"),
        ("image list", "image.list"),
        ("image show debian-13", "image.get"),
        (&format!("image import debian-13 {image}"), "image.import"),
        (
            &format!("image pull debian-13 https://example.org/a.raw --sha256 {digest}"),
            "image.put",
        ),
        ("image delete debian-13", "image.delete"),
        ("volume list", "volume.list"),
        ("volume show data", "volume.get"),
        ("volume set data --size 20G", "volume.put"),
        ("volume delete data --dry-run", "volume.delete"),
        ("storage list", "storage.list"),
        ("storage show default", "storage.get"),
        ("storage set fast --path /srv/fast", "storage.put"),
        ("storage delete fast", "storage.delete"),
        ("node list", "node.list"),
        ("node show attic", "node.get"),
        ("node set attic --pool slow --no-pool fast", "node.put"),
        ("node settings attic", "node.settings.get"),
        ("node settings attic --vcpus 4", "node.settings.put"),
        ("node remove cellar", "node.delete"),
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
    for (args, op) in commands(&node) {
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
async fn a_new_vm_is_planned_and_gets_what_the_options_say() {
    let node = Node::start(everything);
    let key = node.write("id.pub", "ssh-ed25519 AAAA ana\n");
    let args = [
        "vm",
        "create",
        "--name",
        "web",
        "--image",
        "debian-13",
        "--cpus",
        "4",
        "--memory",
        "4G",
        "--disk",
        "20G",
        "--ssh-key",
        &key,
        "--user",
        "ana",
        "--project",
        "lab",
        "--ttl",
        "2h",
        "--require",
        "disk=nvme",
        "--pool",
        "fast",
        "--label",
        "tier=front",
    ];
    let created = node.json(&args).await;
    assert_eq!(created["metadata"]["id"], VM);
    let sent = node.last("vm.create").json();
    assert_eq!(sent["name"], "web");
    assert_eq!(sent["project"], "lab");
    assert_eq!(sent["labels"], json!({ "tier": "front" }));
    assert_eq!(sent["pins"].as_object().unwrap().len(), 1);
    let spec = &sent["spec"];
    assert_eq!(spec["cpu"]["vcpus"], 4);
    assert_eq!(spec["memory"]["mib"], 4096);
    assert_eq!(spec["ttlSeconds"], 7200);
    assert_eq!(spec["disks"]["root"]["size"], 20);
    assert_eq!(spec["placement"]["target"], json!({ "pool": "fast" }));
    let labels = &spec["placement"]["require"]["nodeLabels"];
    assert_eq!(labels, &json!({ "disk": "nvme" }));
    let keys = &spec["cloudInit"]["sshAuthorizedKeys"];
    assert_eq!(keys, &json!(["ssh-ed25519 AAAA ana"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_shows_the_decision_and_creates_nothing() {
    let node = Node::start(everything);
    let args = ["vm", "create", "web", "--image", "debian-13", "--dry-run"];
    let table = node.ok(&args).await;
    for shown in [
        "NODE",
        "SCORE",
        "attic",
        "900",
        "cellar",
        "wrong pool",
        "would run on attic",
    ] {
        assert!(table.contains(shown), "{shown}: {table}");
    }
    assert!(node.seen().iter().all(|seen| seen.op.id != "vm.create"));

    let node =
        Node::start(|_| ok(&json!({ "decision": { "chosen": [], "rejected": [] }, "pins": {} })));
    let error = node.fails(&args, 1).await;
    assert!(error.contains("no node can take this VM"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_is_adopted_even_when_nothing_else_changes() {
    let node = Node::start(everything);
    let puts = || {
        let seen = node.seen().into_iter();
        seen.filter(|seen| seen.op.id == "node.settings.put")
            .count()
    };
    node.ok(&["node", "settings", "attic"]).await;
    assert_eq!(puts(), 0);
    node.ok(&["node", "settings", "attic", "--adopt"]).await;
    assert_eq!(puts(), 1);
    assert_eq!(node.last("node.settings.put").query("adopt"), Some("true"));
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
