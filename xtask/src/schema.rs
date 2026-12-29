use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, bail, ensure};
use roost_api::{InManifest, Manifest, OPS, OpScope};
use schemars::schema_for;
use serde::Serialize;
use serde_json::Value;

use crate::{options, permissions};

/// Holds nothing but generated files, so others in it are deleted.
const SCHEMA_DIR: &str = "crates/portable/api/schema";
pub const OPENAPI: &str = "crates/portable/api/openapi.json";
pub const MANIFEST: &str = "crates/portable/api/schema/manifest.json";
const OPTIONS: &str = "nix/generated/options.nix";
const PERMISSIONS: &str = "docs/permissions.md";

/// Contents by path, relative to the repository.
pub type Files = BTreeMap<PathBuf, String>;

/// The properties of a manifest that only the home node of a fleet can change. Fails when only the
/// manifest or only the operations have one of them, so an object cannot become part of the API and be
/// left out of Nix.
fn fleet_wide(properties: &BTreeSet<&str>) -> anyhow::Result<Vec<&'static str>> {
    let mut scopes = BTreeMap::<_, BTreeSet<_>>::new();
    for op in OPS.iter() {
        if let InManifest::Under(property) = op.manifest {
            let scopes = scopes.entry(property).or_default();
            scopes.insert(op.scope == OpScope::Home);
        }
    }
    let known: BTreeSet<_> = scopes.keys().copied().chain(["version"]).collect();
    let wrong: Vec<_> = properties.symmetric_difference(&known).collect();
    ensure!(
        wrong.is_empty(),
        "the API and the manifest differ about {wrong:?}"
    );
    for (property, scopes) in &scopes {
        ensure!(
            scopes.len() == 1,
            "only some calls of {property} are for the home node"
        );
    }
    scopes.retain(|_, scopes| scopes.contains(&true));
    Ok(scopes.into_keys().collect())
}

pub fn generated() -> anyhow::Result<Files> {
    fn json(value: &impl Serialize) -> anyhow::Result<String> {
        Ok(serde_json::to_string_pretty(value)? + "\n")
    }
    let mut files = Files::new();
    let manifest = schema_for!(Manifest);
    files.insert(MANIFEST.into(), json(&manifest)?);
    let properties = manifest.get("properties").and_then(Value::as_object);
    let properties = properties.into_iter().flatten();
    let fleet_wide = fleet_wide(&properties.map(|(name, _)| name.as_str()).collect())?;
    let options = options::options(manifest.as_value(), &fleet_wide)?;
    files.insert(OPTIONS.into(), options);
    files.insert(OPENAPI.into(), json(roost_api::openapi())?);
    files.insert(PERMISSIONS.into(), permissions::page());
    Ok(files)
}

fn existing(root: &Path) -> anyhow::Result<BTreeSet<PathBuf>> {
    let dir = root.join(SCHEMA_DIR);
    if !dir.exists() {
        return Ok(BTreeSet::new());
    }
    std::fs::read_dir(&dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .map(|entry| Ok(Path::new(SCHEMA_DIR).join(entry?.file_name())))
        .collect()
}

pub fn write(root: &Path, files: &Files) -> anyhow::Result<()> {
    for path in existing(root)? {
        if !files.contains_key(&path) {
            std::fs::remove_file(root.join(path))?;
        }
    }
    for (path, content) in files {
        let path = root.join(path);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        roost_forms::write(&path, content)
            .with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(())
}

pub fn check(root: &Path, files: &Files) -> anyhow::Result<()> {
    let mut wrong: BTreeSet<_> = existing(root)?;
    wrong.retain(|path| !files.contains_key(path));
    for (path, content) in files {
        if std::fs::read_to_string(root.join(path)).ok().as_ref() != Some(content) {
            wrong.insert(path.clone());
        }
    }
    if wrong.is_empty() {
        return Ok(());
    }
    let list: Vec<_> = wrong
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    bail!("out of date; run `just schema`:\n  {}", list.join("\n  "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs_are_addressable_from_the_published_schemas() {
        let files = generated().unwrap();
        let document = |path| serde_json::from_str::<Value>(&files[Path::new(path)]).unwrap();
        let manifest = document(MANIFEST);
        let api = document(OPENAPI);
        for name in ["VmSpec", "NodeSettings", "ManifestImage"] {
            assert!(manifest["$defs"][name].is_object(), "{name}");
        }
        assert!(api["components"]["schemas"]["ImageSpec"].is_object());
    }

    #[test]
    fn a_kind_that_nobody_thought_of_is_an_error() {
        let manifest = schema_for!(Manifest);
        let properties = manifest.get("properties").and_then(Value::as_object);
        let mut names: BTreeSet<_> = properties.unwrap().keys().map(String::as_str).collect();
        let fleet = fleet_wide(&names).unwrap();
        assert!(fleet.contains(&"acl") && fleet.contains(&"revokedKeys"));
        assert!(!fleet.contains(&"vms") && !fleet.contains(&"images"));

        names.insert("firewalls");
        names.remove("acl");
        let error = fleet_wide(&names).unwrap_err().to_string();
        assert!(
            error.contains("firewalls") && error.contains("acl"),
            "{error}"
        );
    }

    #[test]
    fn check_finds_changed_missing_and_extra_files() {
        let root = tempfile::tempdir().unwrap();
        let files = generated().unwrap();
        assert!(check(root.path(), &files).is_err());

        write(root.path(), &files).unwrap();
        check(root.path(), &files).unwrap();

        std::fs::write(root.path().join(MANIFEST), "{}").unwrap();
        let extra = root.path().join(SCHEMA_DIR).join("gone.json");
        std::fs::write(&extra, "{}").unwrap();
        let error = check(root.path(), &files).unwrap_err().to_string();
        assert!(
            error.contains("manifest.json") && error.contains("gone.json"),
            "{error}"
        );

        write(root.path(), &files).unwrap();
        check(root.path(), &files).unwrap();
        assert!(!extra.exists());
    }
}
