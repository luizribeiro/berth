//! What the operations say about the manifest. A change that people can make says what it is in one, or
//! it does not compile. A property that only the operations or only the manifest has breaks the build of
//! the schema. So an object cannot become part of the API and be left out of Nix.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, ensure};
use roost_api::{InManifest, OpScope, OpSpec, ops::OPS};

/// The calls behind each property of a manifest.
fn declared() -> BTreeMap<&'static str, Vec<&'static OpSpec>> {
    let mut calls = BTreeMap::<_, Vec<_>>::new();
    for op in OPS {
        if let InManifest::Under(property) = op.manifest {
            calls.entry(property).or_default().push(*op);
        }
    }
    calls
}

/// The properties that only the home node of a fleet can change. Fails when the API does not say
/// everything about the manifest.
pub fn fleet_wide(properties: &BTreeSet<String>) -> anyhow::Result<Vec<&'static str>> {
    let calls = declared();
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
    use roost_api::{Manifest, Method};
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
        let now = OPS.iter().map(|op| {
            let under = match op.manifest {
                InManifest::Unrelated => None,
                InManifest::Under(property) => Some(property.to_owned()),
                InManifest::Never(_) => Some("never".to_owned()),
            };
            (op.id.to_owned(), under)
        });
        assert_eq!(now.collect::<BTreeMap<_, _>>(), frozen);
    }

    /// Whatever a caller can put in a request, a manifest can say too.
    #[test]
    fn an_entry_has_every_field_of_the_request() {
        let manifest = schema_for!(Manifest);
        let manifest = manifest.as_value();
        for (property, ops) in declared() {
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
