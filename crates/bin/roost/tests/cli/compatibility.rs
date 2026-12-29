use roost_api::{Problem, ProblemCode};
use serde_json::{Value, json};

use crate::{
    replies::{self, DIGEST, NODE, VM},
    server::{Answer, Node, Seen, ok, problem, status},
};

const OTHER: &str = "n_aaaaaaaaaaaaaaaaaaaaaaaaae";
const ARGS: &[&str] = &["vm", "compatibility", "web", "--project", "lab"];

fn vm(backend: &str) -> Value {
    let mut object = replies::vm();
    object["status"]["phase"] = json!("stopped");
    object["status"]["desiredPower"] = json!("stopped");
    object["status"]["abi"] = json!({
        "backend": backend, "machine": "virt-11.1", "platformRev": 1, "digest": DIGEST,
    });
    object
}

fn host(name: &str, id: &str, arch: &str) -> Value {
    let mut node = replies::node();
    let mut qemu = node["status"]["offers"][0].clone();
    qemu["arch"] = json!(arch);
    let mut vz = qemu.clone();
    vz["backend"] = json!("vz");
    node["metadata"]["name"] = json!(name);
    node["status"]["id"] = json!(id);
    node["status"]["arch"] = json!(arch);
    node["status"]["offers"] = json!([qemu, vz]);
    node
}

fn nodes_on(local: &str, remote: &str) -> Value {
    json!({
        "items":[host("attic", NODE, local), host("studio", OTHER, remote)],
        "unreachable":[],
    })
}

fn nodes() -> Value {
    nodes_on("aarch64", "aarch64")
}

fn moves(node: &Node) -> Vec<Value> {
    let seen = node.seen();
    let moves = seen.iter().filter(|request| request.op.id == "vm.move");
    moves
        .map(|request| request.json()["switchBackend"]["to"].clone())
        .collect()
}

fn reply(seen: &Seen) -> Answer {
    match seen.op.id {
        "vm.get" => ok(&vm("qemu")),
        "node.list" => ok(&nodes()),
        "vm.patch" => ok(&json!({"changed":true,"object":vm("vz")})),
        "vm.move" => {
            let mut blockers = Vec::new();
            if seen.json()["switchBackend"].is_null() {
                blockers.push("different hardware");
            }
            ok(&json!({
                "vm":VM, "from":NODE, "to":OTHER, "complete":false, "blockers":blockers,
            }))
        }
        other => panic!("unexpected operation {other}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn probes_by_id_never_authorize_a_reset_or_a_write() {
    let node = Node::start(reply);
    let report = node.json(ARGS).await;
    assert_eq!(report["vm"], VM);
    assert_eq!(report["currentBackend"], "qemu");
    assert_eq!(report["resourceVersion"], "v7");
    let checks = report["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 4);
    for (check, (action, backend, state)) in checks.iter().zip([
        ("switch", "vz", "ready"),
        ("move", "qemu", "blocked"),
        ("portableMove", "qemu", "ready"),
        ("portableMove", "vz", "ready"),
    ]) {
        assert_eq!(check["action"], action);
        assert_eq!(check["backend"], backend);
        assert_eq!(check["state"], state);
        assert_eq!(check["requiresEfiReset"], action != "move");
    }
    assert_eq!(checks[1]["reasons"], json!(["different hardware"]));
    let seen = node.seen();
    assert_eq!(seen.len(), 7);
    assert_eq!(seen[0].path, "/v1/vms/web");
    let path = format!("/v1/vms/{VM}");
    assert_eq!(seen[6].path, path);
    let patch = &seen[2];
    assert_eq!(patch.path, path);
    assert_eq!(patch.query("dryRun"), Some("true"));
    assert_eq!(
        patch.json()["switchBackend"],
        json!({"to":"vz", "resetEfi":false})
    );
    assert_eq!(patch.headers["if-match"], "\"v7\"");
    for request in &seen[2..6] {
        assert_eq!(
            request.headers.contains_key("if-match"),
            request.op.takes_version()
        );
        assert_eq!(request.query("project"), Some("lab"));
    }
    for (request, backend) in seen[3..6].iter().zip([None, Some("qemu"), Some("vz")]) {
        assert_eq!(request.path, format!("{path}/move"));
        let mut expected = json!({"to":OTHER, "dryRun":true, "cancel":false});
        if let Some(backend) = backend {
            expected["switchBackend"] = json!({"to":backend, "resetEfi":false});
        }
        assert_eq!(request.json(), expected);
    }
    let result = node.roost(ARGS).await;
    assert!(result.status.success());
    let output = String::from_utf8(result.stdout).unwrap();
    assert!(output.contains("different hardware"), "{output}");
    assert!(
        output.contains("studio/vz  portable move  ready"),
        "{output}"
    );
    assert!(
        String::from_utf8(result.stderr)
            .unwrap()
            .contains("BOOTAA64.EFI")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn incomplete_reports_preserve_denials_and_unreachable_nodes() {
    let node = Node::start(|seen| match seen.op.id {
        "node.list" => {
            let mut list = nodes();
            list["unreachable"] = json!([{"id":OTHER,"name":"studio","reason":"timed out"}]);
            ok(&list)
        }
        "vm.patch" => problem(ProblemCode::Forbidden),
        _ => reply(seen),
    });
    let result = node.roost(&[&["-o", "json"], ARGS].concat()).await;
    assert_eq!(result.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["unreachable"][0]["reason"], "timed out");
    let checks = report["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0]["state"], "unknown");
    assert_eq!(checks[0]["problem"]["code"], "forbidden");
    assert!(node.seen().iter().all(|s| s.op.id != "vm.move"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_that_was_granted_an_agent_channel_shows_why_the_daemon_refuses_a_switch() {
    const HINT: &str = "qemu has no channel for the agent of this VM";
    let node = Node::start(|seen| match seen.op.id {
        "vm.get" => ok(&vm("vz")),
        "vm.patch" => {
            let mut error = Problem::new(ProblemCode::Unprocessable, "cannot switch");
            error.hint = Some(HINT.into());
            status(error.status, &error)
        }
        _ => reply(seen),
    });
    let report = node.json(ARGS).await;
    let switch = &report["checks"][0];
    assert_eq!(switch["action"], "switch");
    assert_eq!(switch["backend"], "qemu");
    assert_eq!(switch["state"], "blocked");
    assert_eq!(switch["problem"]["hint"], HINT);
    assert_eq!(node.ok(ARGS).await.matches(HINT).count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_possible_exact_move_is_the_only_check_of_the_same_backend() {
    let node = Node::start(|seen| match seen.op.id {
        "vm.move" => ok(&json!({
            "vm":VM, "from":NODE, "to":OTHER, "complete":false, "blockers":[],
        })),
        _ => reply(seen),
    });
    let report = node.json(ARGS).await;
    let checks = report["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 3);
    for (check, (action, backend)) in
        checks
            .iter()
            .zip([("switch", "vz"), ("move", "qemu"), ("portableMove", "vz")])
    {
        assert_eq!(check["action"], action);
        assert_eq!(check["backend"], backend);
        assert_eq!(check["state"], "ready");
    }
    assert_eq!(moves(&node), [Value::Null, json!("vz")]);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_arm64_peers_get_efi_reset_probes() {
    for (from, to) in [
        ("x86_64", "x86_64"),
        ("x86_64", "aarch64"),
        ("aarch64", "x86_64"),
    ] {
        let node = Node::start(move |seen| match seen.op.id {
            "node.list" => ok(&nodes_on(from, to)),
            _ => reply(seen),
        });
        let report = node.json(ARGS).await;
        let checks = report["checks"].as_array().unwrap();
        let remote: Vec<_> = checks.iter().filter(|c| c["node"] == OTHER).collect();
        assert_eq!(remote.len(), 1);
        assert_eq!(remote[0]["action"], "move");
        assert_eq!(remote[0]["reasons"], json!(["different hardware"]));
        assert_eq!(moves(&node), [Value::Null]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_offline_host_stays_unknown_without_sending_a_move() {
    let node = Node::start(|seen| match seen.op.id {
        "node.list" => {
            let mut list = nodes_on("aarch64", "x86_64");
            list["items"][1]["status"]["online"] = json!(false);
            ok(&list)
        }
        _ => reply(seen),
    });
    let result = node.roost(&[&["-o", "json"], ARGS].concat()).await;
    assert_eq!(result.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    let checks = report["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[1]["state"], "unknown");
    assert_eq!(checks[1]["reasons"], json!(["the node is offline"]));
    assert!(moves(&node).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_vm_invalidates_all_results() {
    let node = Node::start(|seen| {
        if seen.op.id == "vm.get" && seen.path.ends_with(VM) {
            let mut object = vm("qemu");
            object["metadata"]["resourceVersion"] = json!("v8");
            return ok(&object);
        }
        reply(seen)
    });
    let error = node.fails(ARGS, 1).await;
    assert!(error.contains("VM changed"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_cannot_be_contacted_has_unknown_compatibility() {
    let node = Node::start(|seen| match seen.op.id {
        "vm.move" => ok(&json!({
            "vm":VM, "from":NODE, "to":OTHER, "complete":false,
            "unavailable":true, "blockers":["no route to studio"],
        })),
        _ => reply(seen),
    });
    let result = node.roost(&[&["-o", "json"], ARGS].concat()).await;
    assert_eq!(result.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    let checks = report["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 3);
    assert_eq!(checks[0]["state"], "ready");
    for check in &checks[1..] {
        assert_eq!(check["state"], "unknown");
        assert_eq!(check["reasons"], json!(["no route to studio"]));
    }
}
