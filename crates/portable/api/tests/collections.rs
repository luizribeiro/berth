//! Every kind of object that a manifest can have by name, through what is derived from its
//! declaration.
#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;

use roost_api::{COLLECTIONS, Declaration, Kind, Manifest, ManifestVersion, Validate, collection};
use roost_types::Name;
use serde_json::{Value, json};

fn name(text: &str) -> Name {
    text.parse().unwrap()
}

#[test]
fn an_omitted_manifest_version_means_the_current_version() {
    let current: ManifestVersion = Manifest::VERSION;
    let empty: Manifest = serde_json::from_str("{}").unwrap();
    assert_eq!(empty.version, current);
    assert_eq!(json!(empty)["version"], json!(1));
}

/// An entry under a property of a manifest, from the examples that the tests of the converger and of
/// roostd use as well.
fn entry(property: &str) -> Value {
    let everything: Value = serde_json::from_str(include_str!("everything.json")).unwrap();
    let entries = everything[property].as_object();
    let entries = entries.unwrap_or_else(|| panic!("everything.json has no {property}"));
    entries.values().next().unwrap().clone()
}

/// What a PUT of that entry sends as its spec.
fn spec(property: &str) -> Value {
    let entry = entry(property);
    match property {
        "images" => json!({
            "url": entry["source"]["url"], "sha256": entry["sha256"], "format": entry["format"],
        }),
        _ => entry["spec"].clone(),
    }
}

/// A manifest with one object of the kind, which has `extra` besides its spec.
fn manifest(property: &str, extra: Value) -> Manifest {
    let mut entry = entry(property);
    if let (Value::Object(entry), Value::Object(extra)) = (&mut entry, extra) {
        entry.extend(extra);
    }
    serde_json::from_value(json!({ "version": 1, property: { "x": entry } })).unwrap()
}

#[test]
fn a_manifest_knows_its_objects_by_the_kind_of_their_collection() {
    for found in COLLECTIONS.iter() {
        let property = found.property;
        let project = found.in_project.then(|| name("default"));
        let project = project.as_ref();
        let entry = manifest(property, json!({}));
        for other in COLLECTIONS.iter() {
            let names = entry.names(other.kind, project, &name("x"));
            assert_eq!(names, other.kind == found.kind, "{property} {}", other.kind);
        }
        assert!(!entry.names(found.kind, project, &name("y")), "{property}");

        assert!(!entry.adopts(found.kind, &name("x")), "{property}");
        let adopts = manifest(property, json!({ "adopt": true }));
        assert!(adopts.adopts(found.kind, &name("x")), "{property}");
    }
}

/// Whoever leaves out a fact loses the data of the objects, or cannot write them.
#[test]
fn an_entry_says_what_it_has_a_field_for() {
    for found in COLLECTIONS.iter() {
        let entry = serde_json::to_value(manifest(found.property, json!({}))).unwrap();
        let has = |field: &str| entry[found.property]["x"].get(field).is_some();
        let said = (found.in_project, found.has_data);
        assert_eq!((has("project"), has("onRemove")), said, "{}", found.kind);
    }
}

/// `ManifestEntry` says it of every kind that uses it, and nothing else knows whether it is true.
#[test]
fn a_kind_has_no_data_only_if_somebody_said_so() {
    let without = BTreeSet::from([
        Kind::Project,
        Kind::User,
        Kind::Group,
        Kind::Role,
        Kind::AclEntry,
        Kind::Token,
        Kind::Device,
        Kind::Relay,
        Kind::BackupKey,
        Kind::Node,
        Kind::Grant,
        Kind::StoragePool,
        Kind::Image,
    ]);
    let collections = COLLECTIONS.iter().filter(|found| !found.has_data);
    assert_eq!(
        collections.map(|found| found.kind).collect::<BTreeSet<_>>(),
        without,
        "a kind without `onRemove` loses its data with its entry: if it has none, add it to the \
         list, otherwise give it an entry like `VolumeEntry`"
    );
}

#[test]
fn a_put_is_compared_with_the_entry_of_its_kind() {
    for found in COLLECTIONS.iter() {
        let property = found.property;
        let project = found.in_project.then(|| name("default"));
        let entry = manifest(property, json!({ "labels": { "team": "ops" } }));
        let declares = |which: &str, body: Value| {
            let body = serde_json::to_vec(&body).unwrap();
            entry.declares_put(found.kind, project.as_ref(), &name(which), &body)
        };
        let mut body = json!({ "labels": { "team": "ops" }, "spec": spec(property) });
        assert_eq!(declares("x", body.clone()).unwrap(), Declaration::Yes);
        assert_eq!(declares("y", body.clone()).unwrap(), Declaration::No);
        body["labels"]["team"] = json!("dev");
        assert_eq!(declares("x", body.clone()).unwrap(), Declaration::No);
        body["extra"] = json!(true);
        assert!(declares("x", body).is_err(), "{property}");
    }
}

#[test]
fn a_mistake_in_an_entry_of_any_kind_is_found() {
    let labels: Value = (0..65).map(|n| (format!("l{n}"), json!(""))).collect();
    let mut unseen = Vec::new();
    for found in COLLECTIONS.iter() {
        let entry = manifest(found.property, json!({ "labels": labels }));
        let path = format!("{}.x.labels", found.property);
        let issues = entry.validate().err().unwrap_or_default();
        if !issues.iter().any(|issue| issue.path == path) {
            unseen.push(found.kind);
        }
    }
    // The node that gets the image refuses it.
    assert_eq!(unseen, [Kind::Image]);
}

#[test]
fn a_vm_is_not_written_like_the_others() {
    assert!(collection(Kind::Vm).is_none() && collection(Kind::Unknown).is_none());
    assert_eq!(collection(Kind::User).unwrap().put.id, "user.put");
}
