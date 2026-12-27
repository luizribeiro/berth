//! Images on their way to a node.

use std::sync::atomic::{AtomicUsize, Ordering};

use berth_api::ProblemCode;
use berth_types::Sha256;
use serde_json::{Value, json};

use crate::{
    replies::everything,
    server::{Answer, Node, Seen, ok, problem},
};

const URL: &str = "https://example.org/debian.raw";

fn exporting(bytes: &'static [u8], race: Option<std::path::PathBuf>) -> Node {
    let digest = Sha256::of(b"content");
    Node::start(move |seen| match seen.op.id {
        "image.get" => {
            let mut image = crate::replies::object("image").unwrap();
            image["spec"]["sha256"] = json!(digest);
            image["status"]["size"] = json!(7);
            ok(&image)
        }
        "image.export" => {
            if let Some(path) = &race {
                std::fs::write(path, b"preserve").unwrap();
            }
            let facts = json!({
                "format": "qcow2", "digest": digest, "arch": null,
                "size": 7, "virtualSize": 1 << 30,
            });
            Answer::Image(facts, bytes.into())
        }
        _ => everything(seen),
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn conversion_pins_the_source_and_addresses_a_new_destination() {
    let node = exporting(b"content", None);
    let args = [
        "image",
        "convert",
        "debian-13",
        "--as",
        "flat",
        "--format",
        "raw",
        "--storage",
        "fast",
    ];
    node.json(&args).await;
    let request = node.last("image.convert");
    assert_eq!(request.path, "/v1/images/flat/convert");
    assert_eq!(
        request.json(),
        json!({
            "source": "debian-13", "sha256": Sha256::of(b"content"), "format": "raw", "storage": "fast"
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn export_pins_the_name_and_never_overwrites_a_file() {
    let node = exporting(b"content", None);
    let path = node.path("copy.qcow2");
    let args = ["image", "export", "debian-13", path.to_str().unwrap()];
    let report = node.json(&args).await;
    let digest = Sha256::of(b"content").to_string();
    assert_eq!(report["spec"]["sha256"], digest);
    let request = node.last("image.export");
    assert_eq!(request.path, "/v1/images/debian-13/content");
    assert_eq!(request.query("sha256"), Some(digest.as_str()));
    assert_eq!(std::fs::read(&path).unwrap(), b"content");
    std::fs::write(&path, b"preserve").unwrap();
    assert!(node.fails(&args, 1).await.contains("already exists"));
    assert_eq!(std::fs::read(&path).unwrap(), b"preserve");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_created_during_export_wins() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("copy.qcow2");
    let node = exporting(b"content", Some(path.clone()));
    let args = ["image", "export", "debian-13", path.to_str().unwrap()];
    node.fails(&args, 1).await;
    assert_eq!(std::fs::read(path).unwrap(), b"preserve");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn export_leaves_no_file_on_a_wrong_size_or_digest() {
    for bytes in [b"short".as_slice(), b"too long", b"changed"] {
        let node = exporting(bytes, None);
        let dir = node.path("out");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("copy.qcow2");
        let args = ["image", "export", "debian-13", path.to_str().unwrap()];
        let error = node.fails(&args, 1).await;
        let why = if bytes.len() == 7 {
            "digest"
        } else {
            "headers"
        };
        assert!(error.contains(why), "{error}");
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);
    }
}

fn pull(more: &[&'static str]) -> Vec<&'static str> {
    let digest = crate::replies::DIGEST;
    let args = ["image", "pull", "debian-13", URL, "--sha256", digest];
    [&args[..], more].concat()
}

fn with_state(seen: &Seen, state: Value) -> Answer {
    let Answer::Reply(200, body) = everything(seen) else {
        panic!("{} has no object", seen.op.id);
    };
    let mut reply: Value = serde_json::from_slice(&body).unwrap();
    let image = if seen.op.id == "image.put" {
        &mut reply["object"]
    } else {
        &mut reply
    };
    image["status"]["state"] = state;
    ok(&reply)
}

/// The image does not exist at first. Each later question gets the next state, and the last one
/// stays.
fn node(states: &'static [&'static str]) -> Node {
    let asked = AtomicUsize::new(0);
    Node::start(move |seen| match seen.op.id {
        "image.put" => with_state(seen, json!("pending")),
        "image.get" => {
            let asked = asked.fetch_add(1, Ordering::Relaxed);
            let Some(next) = asked.checked_sub(1) else {
                return problem(ProblemCode::NotFound);
            };
            let state = states[next.min(states.len() - 1)];
            with_state(seen, serde_json::from_str(state).unwrap())
        }
        _ => everything(seen),
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn pulling_waits_until_the_image_was_checked() {
    let node = node(&[
        r#"{ "downloading": { "received": 4096 } }"#,
        r#""verifying""#,
        r#""ready""#,
    ]);
    let image = node.json(&pull(&[])).await;
    assert_eq!(image["status"]["state"], "ready");
    let asked = node.seen();
    let asked = asked.iter().filter(|seen| seen.op.id == "image.get");
    assert_eq!(asked.count(), 4);
    let spec = &node.last("image.put").json()["spec"];
    assert_eq!(
        (&spec["url"], &spec["format"]),
        (&json!(URL), &json!("raw"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_that_fails_says_why() {
    let node = node(&[r#"{ "failed": { "reason": "the digest is another one" } }"#]);
    let error = node.fails(&pull(&[]), 1).await;
    assert!(error.contains("the digest is another one"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_that_takes_too_long_goes_on() {
    let node = node(&[r#"{ "downloading": { "received": 1 } }"#]);
    let error = node.fails(&pull(&["--timeout", "1s"]), 5).await;
    assert!(error.contains("berth image show debian-13"), "{error}");
    let left = node.json(&pull(&["--no-wait"])).await;
    assert_eq!(left["status"]["state"], "pending");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_with_another_digest_is_not_sent() {
    let node = Node::start(everything);
    let file = node.write("debian.raw", "content");
    let expected = Sha256::of(b"content").to_string();
    let other = Sha256::of(b"something else").to_string();
    let args = ["image", "import", "debian-13", &file, "--sha256"];
    let error = node.fails(&[&args[..], &[&other]].concat(), 1).await;
    assert!(
        error.contains(&other) && error.contains(&expected),
        "{error}"
    );
    assert!(node.seen().is_empty());
    node.ok(&[&args[..], &[&expected]].concat()).await;
    let sent = node.last("image.import");
    assert_eq!(&*sent.body, b"content");
    assert_eq!(sent.query("sha256"), Some(expected.as_str()));
}
