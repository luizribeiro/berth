//! What each call that changes something is in a manifest. A call that says nothing about it and is in
//! neither table breaks the build of the schema, so an object cannot become part of the API and be left
//! out of Nix.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, bail, ensure};
use roost_api::{AuthKind, InManifest, Method, OpScope, OpSpec, ops::OPS};

/// The calls behind each property of a manifest.
const DECLARED: &[(&str, &[&str])] = &[
    ("fleetSettings", &["fleet.settings.put"]),
    ("projects", &["project.put", "project.delete"]),
    ("users", &["user.put", "user.delete"]),
    ("groups", &["group.put", "group.delete"]),
    ("roles", &["role.put", "role.delete"]),
    ("acl", &["acl.put", "acl.delete"]),
    ("tokens", &["token.put", "token.delete"]),
    ("devices", &["device.put", "device.delete"]),
    ("relays", &["relay.put", "relay.delete"]),
    ("backupKeys", &["backup.key.put", "backup.key.delete"]),
    ("nodes", &["node.put"]),
    ("grants", &["grant.put", "grant.delete"]),
    ("nodeSettings", &["node.settings.put"]),
    ("storagePools", &["storage.put", "storage.delete"]),
    ("images", &["image.put", "image.import", "image.delete"]),
    ("volumes", &["volume.put", "volume.delete"]),
    ("vms", &["vm.create", "vm.put", "vm.patch", "vm.delete"]),
    ("revokedKeys", &["key.revoke"]),
    ("signedChanges", &["roster.append"]),
];

/// Calls that no manifest makes, by what keeps them out.
const NOT_DECLARED: &[(&str, &[&str])] = &[
    (
        "The power of a VM is not part of its spec, and an operation or a copy is not a state.",
        &[
            "vm.start",
            "vm.stop",
            "vm.restart",
            "vm.reset",
            "vm.pause",
            "vm.resume",
            "vm.unlock",
            "vm.clone",
            "vm.move",
            "image.convert",
        ],
    ),
    (
        "A manifest knows a VM by its name, so another name in it is another VM.",
        &["vm.rename"],
    ),
    (
        "A backup is of a moment that is over, and only a person with the recovery key restores one.",
        &[
            "vm.backup",
            "vm.restore",
            "backup.open",
            "backup.restore",
            "backup.delete",
        ],
    ),
    ("It changes nothing.", &["placement.plan"]),
    (
        "A node leaves the fleet for good, so a line missing from a file must not do it.",
        &["node.delete"],
    ),
    (
        "A person signs each system of a node, and says when the node restarts.",
        &["node.system"],
    ),
    (
        "It happens once, from fleet.admins or fleet.joinTokenFile in the node's own settings.",
        &["fleet.claim", "fleet.join"],
    ),
    (
        "An invite is a secret, and a manifest is not.",
        &["invite.create", "invite.delete", "invite.accept"],
    ),
    (
        "Only a guest calls it, about itself.",
        &["self.ready", "self.delete"],
    ),
];

/// The calls that people make to change something.
fn writes() -> impl Iterator<Item = &'static OpSpec> {
    let writes = |op: &&OpSpec| op.auth != AuthKind::Node && op.method != Method::Get;
    OPS.iter().copied().filter(writes)
}

/// The calls behind each property of a manifest. Fails when the API and the tables above do not say
/// exactly once what each call is in it.
fn declared() -> anyhow::Result<BTreeMap<&'static str, Vec<&'static OpSpec>>> {
    let under = DECLARED
        .iter()
        .flat_map(|(property, ids)| ids.iter().map(move |id| (*id, Some(*property))));
    let never = NOT_DECLARED.iter().flat_map(|(_, ids)| *ids);
    let mut listed = BTreeMap::new();
    for (id, property) in under.chain(never.map(|id| (*id, None))) {
        ensure!(
            listed.insert(id, property).is_none(),
            "{id} is in the tables twice"
        );
    }
    let mut calls = BTreeMap::<_, Vec<_>>::new();
    for op in writes() {
        let listed = listed.remove(op.id);
        let property = match (op.manifest, listed) {
            (InManifest::Under(property), None) => Some(property),
            (InManifest::Never(_), None) => None,
            (InManifest::Unrelated, Some(property)) => property,
            (InManifest::Unrelated, None) => bail!("nothing says what {} is in a manifest", op.id),
            (_, Some(_)) => bail!("{} says it itself and is in a table as well", op.id),
        };
        if let Some(property) = property {
            calls.entry(property).or_default().push(op);
        }
    }
    let stale: Vec<_> = listed.keys().collect();
    ensure!(stale.is_empty(), "the API has no {stale:?}");
    Ok(calls)
}

/// The properties that only the home node of a fleet can change. Fails when the API does not say
/// everything about the manifest.
pub fn fleet_wide(properties: &BTreeSet<String>) -> anyhow::Result<Vec<&'static str>> {
    let calls = declared()?;
    let mut known: BTreeSet<_> = calls
        .keys()
        .map(|property| (*property).to_owned())
        .collect();
    known.insert("version".into());
    let wrong: Vec<_> = properties.symmetric_difference(&known).collect();
    ensure!(
        wrong.is_empty(),
        "the API and the manifest differ about {wrong:?}"
    );

    let mut found = Vec::new();
    for (property, ops) in calls {
        let mut scopes = ops.iter().map(|op| op.scope == OpScope::Home);
        let home = scopes.next().context(property)?;
        ensure!(
            scopes.all(|other| other == home),
            "only some calls of {property} are for the home node"
        );
        if home {
            found.push(property);
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use roost_api::Manifest;
    use schemars::{SchemaGenerator, schema_for};
    use serde_json::Value;

    use super::*;

    fn properties(schema: &Value) -> BTreeSet<String> {
        let properties = schema["properties"].as_object().unwrap();
        properties.keys().cloned().collect()
    }

    fn resolve<'a>(schema: &'a Value, defs: &'a Value) -> &'a Value {
        match schema["$ref"].as_str() {
            Some(target) => &defs[target.rsplit('/').next().unwrap()],
            None => schema,
        }
    }

    #[test]
    fn a_kind_that_nobody_thought_of_is_an_error() {
        let manifest = schema_for!(Manifest);
        let mut names = properties(manifest.as_value());
        let fleet = fleet_wide(&names).unwrap();
        assert!(fleet.contains(&"acl") && fleet.contains(&"revokedKeys"));
        assert!(!fleet.contains(&"vms") && !fleet.contains(&"images"));

        names.insert("firewalls".into());
        let error = fleet_wide(&names).unwrap_err().to_string();
        assert!(error.contains("firewalls"), "{error}");
    }

    /// What each operation was in a manifest before the declarations moved to their resources.
    #[test]
    fn nothing_moved_in_or_out_of_the_manifest() {
        let frozen = include_str!("../../crates/portable/api/tests/baseline/operations.jsonl");
        let frozen: BTreeMap<_, _> = (frozen.lines())
            .map(|row| {
                let row: Value = serde_json::from_str(row).unwrap();
                let text = |field: &str| row[field].as_str().map(str::to_owned);
                (text("id").unwrap(), text("declaredUnder"))
            })
            .collect();
        let mut now: BTreeMap<_, _> = OPS.iter().map(|op| (op.id.to_owned(), None)).collect();
        now.extend(writes().map(|op| (op.id.to_owned(), Some("never".to_owned()))));
        for (property, ops) in declared().unwrap() {
            let under = |op: &OpSpec| (op.id.to_owned(), Some(property.to_owned()));
            now.extend(ops.into_iter().map(under));
        }
        assert_eq!(now, frozen);
    }

    /// Whatever a caller can put in a request, a manifest can say too.
    #[test]
    fn an_entry_has_every_field_of_the_request() {
        let manifest = schema_for!(Manifest);
        let manifest = manifest.as_value();
        for (property, ops) in declared().unwrap() {
            for op in ops.into_iter().filter(|op| op.method == Method::Put) {
                let mut generator = SchemaGenerator::default();
                let request = (op.request_schema)(&mut generator).unwrap();
                let defs = Value::Object(generator.take_definitions(true));
                let request = resolve(request.as_value(), &defs);

                let kind = &manifest["properties"][property];
                let entry = match kind["patternProperties"].as_object() {
                    Some(entries) => entries.values().next().unwrap(),
                    // The settings of a fleet or a node are one object, without labels.
                    None => {
                        let settings = &request["properties"]["spec"]["$ref"];
                        assert_eq!(kind["anyOf"][0]["$ref"], *settings, "{property}");
                        continue;
                    }
                };
                let entry = resolve(entry, &manifest["$defs"]);
                let mut fields = properties(request);
                if property == "images" {
                    // Its spec is not known before the image is.
                    fields.remove("spec");
                    fields.extend(properties(resolve(&request["properties"]["spec"], &defs)));
                    assert!(fields.remove("url"));
                    fields.insert("source".into());
                } else {
                    let spec = |object: &Value| object["properties"]["spec"]["$ref"].clone();
                    assert!(spec(request).is_string(), "{property}");
                    assert_eq!(spec(entry), spec(request), "{property}");
                }
                let missing: Vec<_> = fields.difference(&properties(entry)).cloned().collect();
                assert!(missing.is_empty(), "{property} lacks {missing:?}");
            }
        }
    }
}
