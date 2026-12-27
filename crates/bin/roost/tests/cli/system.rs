//! Updates of an appliance, against a node that says what became of them.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use bytes::Bytes;
use roost_api::ProblemCode;
use roost_auth::Signed;
use roost_fleet_core::{SystemBuild, SystemRelease};
use roost_types::{Arch, Sha256, UnixMillis};
use serde_json::{Value, json};

use crate::{
    fleet::{Home, INIT},
    replies::everything,
    server::{Answer, Node, ok, problem},
};

/// A home node that changes its system as soon as it is asked, with this result.
fn start(home: &Arc<Home>, succeeded: bool) -> Node {
    let home = home.clone();
    let changed = AtomicBool::new(false);
    Node::start(move |seen| match seen.op.id {
        "node.system" => {
            changed.store(true, Ordering::SeqCst);
            Answer::Reply(204, Bytes::new())
        }
        "node.list" if changed.load(Ordering::SeqCst) => {
            let Answer::Reply(200, list) = everything(seen) else {
                panic!("no list of nodes");
            };
            let mut list: Value = serde_json::from_slice(&list).unwrap();
            let os = &mut list["items"][0]["status"]["os"];
            os["bootId"] = json!("second");
            os["lastChange"] = json!({
                "at": 1, "succeeded": succeeded, "message": "0.2.0 did not get well",
            });
            ok(&list)
        }
        "image.get" => problem(ProblemCode::NotFound),
        _ => home.answer(seen),
    })
}

fn build() -> SystemBuild {
    SystemBuild {
        version: "0.2.0".into(),
        arch: Arch::X86_64,
        kernel_sha256: Sha256::of(b"kernel"),
        kernel_size: 1,
        tree_size: 4096,
        store_size: 4096,
        root_hash: Sha256::of(b"root"),
        sources: [("roost".to_owned(), UnixMillis(1))].into(),
    }
}

/// Writes what the build makes, and returns where.
fn system(node: &Node, build: &SystemBuild) -> String {
    node.write("system.raw", "the system");
    node.write("system.json", &serde_json::to_string(build).unwrap());
    node.dir().to_str().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_update_is_signed_uploaded_and_waited_for() {
    let home = Home::new(None);
    let node = start(&home, true);
    node.ok(INIT).await;
    let directory = system(&node, &build());
    let said = node.ok(&["node", "update", "attic", &directory]).await;
    assert_eq!(said, "attic runs 0.2.0\n");

    let upload = node.last("image.import");
    assert_eq!(upload.body, "the system");
    let release = sent_release(&node);
    assert_eq!(release.build, build());
    assert_eq!(release.older_on, None);
    let update = &node.last("node.system").json()["update"];
    let digest = Sha256::of(b"the system").to_string();
    assert_eq!(update["sha256"], digest);
    let image = update["image"].as_str().unwrap();
    assert!(upload.path.contains(image), "{}", upload.path);
    let release: Signed<SystemRelease> = update["release"].as_str().unwrap().parse().unwrap();
    release.verify(&home.fleet().authorities[0].key).unwrap();
}

fn sent_release(node: &Node) -> SystemRelease {
    let sent = node.last("node.system").json();
    let token = sent["update"]["release"].as_str().unwrap();
    let release: Signed<SystemRelease> = token.parse().unwrap();
    let release = release.verify(release.claimed_key()).unwrap();
    release.into_inner()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_older_system_is_signed_for_one_node_only() {
    let home = Home::new(None);
    let node = start(&home, true);
    node.ok(INIT).await;
    let directory = system(&node, &build());
    let args = ["node", "update", "attic", &directory, "--older"];
    node.ok(&args).await;
    let shown = node.json(&["node", "show", "attic"]).await;
    let attic = shown["status"]["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(sent_release(&node).older_on, Some(attic));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_went_back_says_why() {
    let home = Home::new(None);
    let node = start(&home, false);
    node.ok(INIT).await;
    let directory = system(&node, &build());
    let error = node
        .fails(&["node", "update", "attic", &directory], 1)
        .await;
    assert!(error.contains("attic: 0.2.0 did not get well"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_names_the_version_that_comes_back() {
    let node = start(&Home::new(None), true);
    let said = node.ok(&["node", "rollback", "attic"]).await;
    assert_eq!(said, "attic runs 0.0.9\n");
    let sent = node.last("node.system").json();
    assert_eq!(sent, json!({ "rollback": {} }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_system_that_does_not_fit_the_node_is_not_uploaded() {
    let home = Home::new(None);
    let node = start(&home, true);
    node.ok(INIT).await;
    let foreign = SystemBuild {
        arch: Arch::Aarch64,
        ..build()
    };
    let directory = system(&node, &foreign);
    let error = node
        .fails(&["node", "update", "attic", &directory], 2)
        .await;
    assert!(error.contains("aarch64"), "{error}");
    assert!(node.seen().iter().all(|seen| seen.op.id != "image.import"));
}
