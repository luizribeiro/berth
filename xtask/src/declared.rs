//! What each call that changes something is in a manifest. A call that is in neither table breaks
//! the build of the schema, so an object cannot become part of the API and be left out of Nix.

use std::collections::BTreeSet;

use anyhow::{Context as _, ensure};
use roost_api::{AuthKind, Method, OpScope, OpSpec, ops::OPS};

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
        "Reapplying a manifest must never replace a VM's disks or discard a saved recovery point.",
        &[
            "vm.snapshot.create",
            "vm.snapshot.restore",
            "vm.snapshot.delete",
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

/// The properties that only the home node of a fleet can change. Fails when the tables above do
/// not say everything about the API or about the manifest.
pub fn fleet_wide(properties: &BTreeSet<String>) -> anyhow::Result<Vec<&'static str>> {
    let tables = DECLARED.iter().chain(NOT_DECLARED);
    let mut covered = BTreeSet::new();
    for id in tables.flat_map(|(_, ids)| *ids) {
        ensure!(covered.insert(*id), "{id} is in the tables twice");
    }
    let ids: BTreeSet<_> = writes().map(|op| op.id).collect();
    let wrong: Vec<_> = ids.symmetric_difference(&covered).collect();
    ensure!(
        wrong.is_empty(),
        "xtask/src/declared.rs and the API differ about {wrong:?}"
    );

    let declared = DECLARED.iter().map(|(property, _)| (*property).to_owned());
    let mut declared: BTreeSet<_> = declared.collect();
    declared.insert("version".into());
    let wrong: Vec<_> = properties.symmetric_difference(&declared).collect();
    ensure!(
        wrong.is_empty(),
        "xtask/src/declared.rs and the manifest differ about {wrong:?}"
    );

    let mut found = Vec::new();
    for (property, ids) in DECLARED {
        let mut scopes = writes()
            .filter(|op| ids.contains(&op.id))
            .map(|op| op.scope == OpScope::Home);
        let home = scopes.next().context(*property)?;
        ensure!(
            scopes.all(|other| other == home),
            "only some calls of {property} are for the home node"
        );
        if home {
            found.push(*property);
        }
    }
    found.sort_unstable();
    Ok(found)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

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
        let under = DECLARED
            .iter()
            .flat_map(|(property, ids)| ids.iter().map(|id| (*id, *property)));
        let never = NOT_DECLARED.iter().flat_map(|(_, ids)| *ids);
        let known: BTreeMap<_, _> = under.chain(never.map(|id| (*id, "never"))).collect();
        let now = OPS.iter().map(|op| {
            let declared = known.get(op.id).map(|under| (*under).to_owned());
            (op.id.to_owned(), declared)
        });
        assert_eq!(now.collect::<BTreeMap<_, _>>(), frozen);
    }

    /// Whatever a caller can put in a request, a manifest can say too.
    #[test]
    fn an_entry_has_every_field_of_the_request() {
        let manifest = schema_for!(Manifest);
        let manifest = manifest.as_value();
        for (property, ids) in DECLARED {
            let puts = writes().filter(|op| ids.contains(&op.id) && op.method == Method::Put);
            for op in puts {
                let mut generator = SchemaGenerator::default();
                let request = (op.request_schema)(&mut generator).unwrap();
                let defs = Value::Object(generator.take_definitions(true));
                let request = resolve(request.as_value(), &defs);

                let kind = &manifest["properties"][*property];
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
                if *property == "images" {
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
