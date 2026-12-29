//! `roost apply` against a node that keeps what it is given. What the converger decides is tested
//! where the converger is.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use roost_api::{COLLECTIONS, Method, ProblemCode};
use roost_types::FleetId;
use serde_json::{Value, json};

use crate::{
    replies::NODE,
    server::{Answer, Node, Seen, ok, problem},
};

/// Keeps objects by their path, and takes no project named `full`.
#[derive(Clone, Default)]
struct Store(Arc<Mutex<BTreeMap<String, Value>>>);

impl Store {
    fn answer(&self, seen: &Seen) -> Answer {
        let mut objects = self.0.lock().unwrap();
        let dry_run = seen.query("dryRun") == Some("true");
        match seen.op.id.rsplit_once('.').unwrap() {
            ("fleet", "get") => {
                let head = roost_types::Blake3::of(b"");
                ok(&json!({
                    "id": FLEET, "node": NODE, "home": NODE, "claimed": true, "authorities": [],
                    "epoch": 0, "seq": 1, "head": head,
                }))
            }
            (kind @ ("fleet.settings" | "node.settings"), "get") => {
                let nobody_wrote_any = json!({
                    "kind": kind,
                    "metadata": {
                        "id": "fleet", "name": "fleet", "project": null, "labels": {},
                        "generation": 0, "resourceVersion": "0-0", "createdAt": 0, "owner": null,
                        "managedBy": null,
                    },
                    "spec": {},
                    "status": {},
                });
                ok(objects.get(&seen.path).unwrap_or(&nobody_wrote_any))
            }
            (_, "list") => {
                let below = format!("{}/", seen.path);
                let items: Vec<_> = (objects.iter())
                    .filter_map(|(path, object)| path.starts_with(&below).then_some(object))
                    .collect();
                ok(&json!({ "items": items }))
            }
            (kind, "put") => {
                let name = seen.path.rsplit('/').next().unwrap();
                if name == "full" {
                    return problem(ProblemCode::NoCapacity);
                }
                let body = seen.json();
                let manager = seen.headers["roost-manager"].to_str().unwrap();
                let is_kept = seen.query("release") != Some("true");
                let status = objects.get(&seen.path).map(|object| &object["status"]);
                let object = json!({
                    "kind": kind,
                    "metadata": {
                        "id": name, "name": name, "project": null, "labels": body["labels"],
                        "generation": 1, "resourceVersion": "v1", "createdAt": 0, "owner": null,
                        "managedBy": is_kept.then_some(manager),
                    },
                    "spec": body["spec"],
                    "status": status.unwrap_or(&json!({})),
                });
                let changed = objects.get(&seen.path) != Some(&object);
                if !dry_run {
                    objects.insert(seen.path.clone(), object.clone());
                }
                ok(&json!({ "changed": changed, "object": object }))
            }
            (_, "delete") => {
                if !dry_run {
                    objects.remove(&seen.path);
                }
                Answer::Reply(204, bytes::Bytes::new())
            }
            _ => panic!("nobody should ask for {}", seen.op.id),
        }
    }

    fn start() -> (Self, Node) {
        let store = Self::default();
        let answering = store.clone();
        (store, Node::start(move |seen| answering.answer(seen)))
    }

    fn paths(&self) -> Vec<String> {
        self.0.lock().unwrap().keys().cloned().collect()
    }
}

const FLEET: FleetId = FleetId::new([9; 16]);
const LAB: &str = "/v1/access/projects/lab";

fn projects(names: &[&str]) -> String {
    let entry = |name: &&str| {
        (
            (*name).to_owned(),
            json!({ "spec": { "description": "x" } }),
        )
    };
    let projects: serde_json::Map<_, _> = names.iter().map(entry).collect();
    json!({ "projects": projects }).to_string()
}

fn outcomes(report: &Value) -> Vec<(&str, &Value)> {
    let objects = report["objects"].as_array().unwrap().iter();
    objects
        .map(|object| (object["entry"].as_str().unwrap(), &object["outcome"]))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_managed_apply_waits_for_its_manifest_before_writing_the_ledger() {
    let store = Store::default();
    let answering = store.clone();
    let configured = Arc::new(Mutex::new(None::<String>));
    let active = configured.clone();
    let node = Node::start(move |seen| {
        if seen.op.id == "node.get" {
            let mut reply = crate::replies::node();
            reply["status"]["hostConfig"] = json!({
                "storageRoots": [], "localAdmins": [], "fleetAdmins": [], "hostHints": {},
                "manifest": active.lock().unwrap().clone(),
            });
            return ok(&reply);
        }
        answering.answer(seen)
    });
    let file = node.write("fleet.json", &projects(&["lab"]));
    let args = [
        "apply",
        "--file",
        &file,
        "--require-node-manifest",
        "--manager",
        "nix",
        "--prune",
    ];
    for current in [None, Some("/previous/manifest.json".to_string())] {
        *configured.lock().unwrap() = current;
        let output = node.roost(&args).await;
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("has not loaded this manifest"));
        assert!(store.paths().is_empty());
        assert!(
            !node
                .path(&format!("state/roost/apply/{FLEET}/nix.json"))
                .exists()
        );
    }
    *configured.lock().unwrap() = Some(file.clone());
    node.ok(&args).await;
    assert_eq!(store.paths(), [LAB]);
}

#[tokio::test(flavor = "multi_thread")]
async fn applying_a_file_twice_changes_nothing_the_second_time() {
    let (store, node) = Store::start();
    let file = node.write("fleet.json", &projects(&["lab"]));
    let done = node.json(&["apply", "--file", &file]).await;
    assert_eq!(outcomes(&done), [("projects.lab", &json!("created"))]);
    assert_eq!(store.paths(), [LAB]);
    assert_eq!(node.last("project.put").headers["roost-manager"], "cli");
    // What it remembers about names is about those of this fleet.
    let ledger = format!("state/roost/apply/{FLEET}/cli.json");
    assert!(node.path(&ledger).exists());

    let table = node.ok(&["apply", "--file", &file]).await;
    let lines: Vec<Vec<_>> = table
        .lines()
        .map(|line| line.split_whitespace().collect())
        .collect();
    let row = ["projects.lab", "unchanged"].to_vec();
    assert_eq!(lines, [["ENTRY", "PROJECT", "OUTCOME"].to_vec(), row]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_preview_writes_nothing() {
    let (store, node) = Store::start();
    let file = node.write("fleet.json", &projects(&["lab"]));
    let previews = [
        &["apply", "--file", &file, "--dry-run"][..],
        &["apply", "diff", "--file", &file],
    ];
    for args in previews {
        let output = node.roost(args).await;
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{args:?}: {stderr}");
        assert!(stderr.contains("nothing was changed"), "{stderr}");
        let table = String::from_utf8(output.stdout).unwrap();
        assert!(table.contains("created"), "{table}");
        let report = node.json(args).await;
        assert_eq!(report["dryRun"], true);
    }
    assert_eq!(store.paths(), Vec::<String>::new());
    let puts = node.seen().into_iter();
    let mut puts = puts.filter(|seen| seen.op.id == "project.put");
    assert!(puts.all(|put| put.query("dryRun") == Some("true")));
    assert!(!node.path("state/roost").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn one_object_that_fails_fails_the_command_and_not_the_others() {
    let (store, node) = Store::start();
    let file = node.write("fleet.json", &projects(&["full", "lab"]));
    let args = ["--output", "json", "apply", "--file", &file];
    let output = node.roost(&args).await;
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("1 of 2 objects failed"), "{stderr}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let failed = &outcomes(&report)[0];
    assert_eq!(failed.0, "projects.full");
    assert_eq!(failed.1["failed"]["code"], "no_capacity");
    assert_eq!(store.paths(), [LAB]);

    let output = node.roost(&["apply", "--file", &file]).await;
    assert_eq!(output.status.code(), Some(1));
    let table = String::from_utf8(output.stdout).unwrap();
    assert!(table.contains("because the test says so"), "{table}");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_prune_deletes_and_only_what_has_the_same_manager() {
    let (store, node) = Store::start();
    let both = node.write("both.json", &projects(&["lab", "old"]));
    node.ok(&["apply", "--file", &both]).await;
    let other = node.write("other.json", &projects(&["theirs"]));
    node.ok(&["apply", "--file", &other, "--manager", "nix"])
        .await;
    assert_eq!(node.last("project.put").headers["roost-manager"], "nix");

    let one = node.write("one.json", &projects(&["lab"]));
    node.ok(&["apply", "--file", &one]).await;
    assert_eq!(store.paths().len(), 3);
    let preview = node
        .json(&["apply", "diff", "--file", &one, "--prune"])
        .await;
    assert_eq!(store.paths().len(), 3);
    let done = node.json(&["apply", "--file", &one, "--prune"]).await;
    for report in [&preview, &done] {
        let outcomes = outcomes(report);
        assert_eq!(outcomes[1], ("projects.old", &json!("deleted")));
        assert_eq!(outcomes.len(), 2);
    }
    assert_eq!(store.paths(), [LAB, "/v1/access/projects/theirs"]);
}

/// shows apply apply.diff on any
#[tokio::test(flavor = "multi_thread")]
async fn prune_releases_what_was_enrolled_and_deletes_the_rest() {
    let (store, node) = Store::start();
    let mut expected = BTreeMap::new();
    // Data stays unless its last entry said otherwise, and here it had none.
    for found in COLLECTIONS.iter().filter(|found| !found.has_data) {
        let (kind, _) = found.get.id.rsplit_once('.').unwrap();
        let mut object = crate::replies::object(kind).unwrap();
        object["metadata"]["managedBy"] = "cli".into();
        let name = object["metadata"]["name"].as_str().unwrap().to_owned();
        let outcome = match found.enrolled {
            true => json!("released"),
            false => json!("deleted"),
        };
        expected.insert(format!("{}.{name}", found.property), outcome);
        let path = format!("{}/{name}", found.list.path);
        store.0.lock().unwrap().insert(path, object);
    }
    let all = store.paths();
    let file = node.write("none.json", "{}");

    let preview = node
        .json(&["apply", "diff", "--file", &file, "--prune"])
        .await;
    assert_eq!(store.paths(), all);
    let done = node.json(&["apply", "--file", &file, "--prune"]).await;
    for report in [&preview, &done] {
        let outcomes = outcomes(report).into_iter();
        let outcomes: BTreeMap<_, _> = outcomes
            .map(|(entry, outcome)| (entry.to_owned(), outcome.clone()))
            .collect();
        assert_eq!(outcomes, expected);
    }
    let enrolled = ["/v1/access/devices/laptop", "/v1/nodes/attic"];
    assert_eq!(store.paths(), enrolled);
    let objects = store.0.lock().unwrap();
    let mut managers = objects
        .values()
        .map(|object| &object["metadata"]["managedBy"]);
    assert!(managers.all(Value::is_null));
    for seen in node.seen() {
        if enrolled.contains(&seen.path.as_str()) {
            assert_eq!(seen.op.method, Method::Put, "{:?}", seen.op);
            assert_eq!(seen.query("release"), Some("true"), "{:?}", seen.op);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_of_everything_has_its_own_exit_code() {
    let node = Node::start(|_| problem(ProblemCode::Forbidden));
    let file = node.write("fleet.json", &projects(&["lab"]));
    node.fails(&["apply", "--file", &file], 3).await;
    let broken = node.write("broken.json", r#"{ "projcts": {} }"#);
    let error = node.fails(&["apply", "--file", &broken], 1).await;
    assert!(error.contains("projcts"), "{error}");
}
