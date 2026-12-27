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
    object["spec"]["placement"] = json!({"profile":"arm64-linux-v1"});
    object["status"]["phase"] = json!("stopped");
    object["status"]["desiredPower"] = json!("stopped");
    object["status"]["abi"] = json!({
        "backend": backend, "machine": "virt-11.1", "platformRev": 1, "digest": DIGEST,
    });
    object
}

fn nodes() -> Value {
    let mut local = replies::node();
    let mut vz = local["status"]["offers"][0].clone();
    vz["backend"] = json!("vz");
    local["status"]["offers"].as_array_mut().unwrap().push(vz);
    let mut remote = local.clone();
    remote["metadata"]["name"] = json!("studio");
    remote["status"]["id"] = json!(OTHER);
    json!({"items":[local, remote], "unreachable":[]})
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
async fn a_nonportable_vm_checks_only_an_exact_move_and_explains_a_refused_switch() {
    let node = Node::start(|seen| match seen.op.id {
        "vm.get" => {
            let mut object = vm("qemu");
            object["spec"]["placement"] = json!({});
            ok(&object)
        }
        "vm.patch" => {
            let mut error = Problem::new(ProblemCode::Unprocessable, "cannot switch");
            error.hint = Some("choose a portable profile".into());
            status(error.status, &error)
        }
        _ => reply(seen),
    });
    let report = node.json(ARGS).await;
    let checks = report["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0]["state"], "blocked");
    assert_eq!(checks[0]["problem"]["hint"], "choose a portable profile");
    assert_eq!(checks[1]["action"], "move");
    assert_eq!(
        node.ok(ARGS)
            .await
            .matches("choose a portable profile")
            .count(),
        1
    );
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
    assert_eq!(checks[0]["state"], "ready");
    for check in &checks[1..] {
        assert_eq!(check["state"], "unknown");
        assert_eq!(check["reasons"], json!(["no route to studio"]));
    }
}
