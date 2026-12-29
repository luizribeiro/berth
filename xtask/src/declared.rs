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
    use roost_api::Manifest;
    use schemars::schema_for;
    use serde_json::Value;

    use super::*;

    fn properties(schema: &Value) -> BTreeSet<String> {
        let properties = schema["properties"].as_object().unwrap();
        properties.keys().cloned().collect()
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
}
