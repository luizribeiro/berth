use roost_api::ProblemCode;
use serde_json::json;

use crate::{
    replies::{OPERATION, VM, everything, operation},
    server::{Node, ok, problem, status},
};

#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_change_targets_the_listed_vm_at_its_version() {
    let node = Node::start(everything);
    for (verb, suffix) in [
        ("create", ""),
        ("restore", "/restore"),
        ("delete", "/delete"),
    ] {
        let mut args = vec!["vm", "snapshot", verb, "web", "before", "--project", "lab"];
        if verb != "create" {
            args.push("--yes");
        }
        let reply = node.json(&args).await;
        assert_eq!(reply["kind"], format!("snapshot-{verb}"));
        let list = node.last("vm.snapshot.list");
        assert_eq!(list.path, "/v1/vms/web/snapshots");
        assert_eq!(list.query("project"), Some("lab"));
        let sent = node.last(&format!("vm.snapshot.{verb}"));
        assert_eq!(sent.path, format!("/v1/vms/{VM}/snapshots{suffix}"));
        assert_eq!(sent.query("project"), Some("lab"));
        assert_eq!(sent.headers["if-match"], "\"v9\"");
        assert_eq!(sent.json(), json!({"name":"before"}));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn losing_the_current_disks_or_a_saved_copy_requires_confirmation() {
    let node = Node::start(everything);
    for verb in ["restore", "delete"] {
        let error = node
            .fails(&["vm", "snapshot", verb, "web", "before"], 2)
            .await;
        assert!(error.contains("--yes"), "{error}");
    }
    assert!(node.seen().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restore_never_retries_with_a_new_version_or_reports_another_operation() {
    for stale in [true, false] {
        let node = Node::start(move |seen| match seen.op.id {
            "vm.snapshot.restore" if stale => problem(ProblemCode::PreconditionFailed),
            "vm.snapshot.restore" => status(202, &operation("succeeded")),
            _ => everything(seen),
        });
        node.fails(&["vm", "snapshot", "restore", "web", "before", "--yes"], 1)
            .await;
        assert_eq!(node.seen().len(), 2);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mismatched_list_cannot_retarget_a_delete() {
    let node = Node::start(everything);
    let args = ["vm", "snapshot", "delete", OPERATION, "before", "--yes"];
    let error = node.fails(&args, 1).await;
    assert!(error.contains("different VM"), "{error}");
    assert_eq!(node.seen().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_list_distinguishes_incomplete_snapshots_after_a_power_cut() {
    let node = Node::start(|_| {
        ok(&json!({
            "vm":VM,"resourceVersion":"v9","snapshots":[{
                "name":"cut","ready":false,"backend":"vz",
                "createdAt":1_700_000_000_000_u64,"how":"powerCut","size":13,
            }],
        }))
    });
    let args = ["vm", "snapshot", "list", "web"];
    let output = node.ok(&args).await;
    for word in ["incomplete", "vz", "power cut", "13"] {
        assert!(output.contains(word), "{output}");
    }
    let reply = node.json(&args).await;
    assert_eq!(reply["snapshots"][0]["ready"], false);
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_requires_the_same_operation_and_no_wait_returns_its_id() {
    for same in [true, false] {
        let node = Node::start(move |seen| {
            let mut running = operation("running");
            running["kind"] = "snapshot-create".into();
            match seen.op.id {
                "vm.snapshot.create" => status(202, &running),
                "operation.get" => {
                    running["state"] = "succeeded".into();
                    if !same {
                        running["id"] = VM.into();
                    }
                    ok(&running)
                }
                _ => everything(seen),
            }
        });
        let args = ["vm", "snapshot", "create", "web", "before"];
        let immediate = node.json(&[&args[..], &["--no-wait"]].concat()).await;
        assert_eq!(immediate["id"], OPERATION);
        assert_eq!(immediate["state"], "running");
        assert_eq!(node.seen().len(), 2);
        if same {
            assert_eq!(node.json(&args).await["state"], "succeeded");
        } else {
            node.fails(&args, 1).await;
        }
    }
}
