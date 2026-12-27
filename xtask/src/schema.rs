use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, bail};
use roost_api::{
    BackupKeySpec, ImageSpec, Kind, Manifest, NodeSettings, NodeSpec, RelaySpec, StoragePoolSpec,
    VolumeSpec,
};
use roost_auth::{
    AclSpec, DeviceSpec, FleetSettings, GrantSpec, GroupSpec, ProjectSpec, RoleSpec, TokenSpec,
    UserSpec,
};
use roost_spec::VmSpec;
use schemars::{JsonSchema, Schema, schema_for};
use serde::Serialize;
use serde_json::Value;

use crate::{declared, options};

/// Holds nothing but generated files, so others in it are deleted.
const SCHEMA_DIR: &str = "crates/portable/api/schema";
const OPENAPI: &str = "crates/portable/api/openapi.json";
const OPTIONS: &str = "nix/generated/options.nix";

/// Contents by path, relative to the repository.
pub type Files = BTreeMap<PathBuf, String>;

/// `None` for kinds that nobody can declare.
fn spec_schema(kind: Kind) -> Option<Schema> {
    fn of<T: JsonSchema>() -> Option<Schema> {
        Some(schema_for!(T))
    }
    match kind {
        Kind::Vm => of::<VmSpec>(),
        Kind::Image => of::<ImageSpec>(),
        Kind::Volume => of::<VolumeSpec>(),
        Kind::StoragePool => of::<StoragePoolSpec>(),
        Kind::Project => of::<ProjectSpec>(),
        Kind::User => of::<UserSpec>(),
        Kind::Group => of::<GroupSpec>(),
        Kind::Role => of::<RoleSpec>(),
        Kind::AclEntry => of::<AclSpec>(),
        Kind::Grant => of::<GrantSpec>(),
        Kind::Token => of::<TokenSpec>(),
        Kind::Device => of::<DeviceSpec>(),
        Kind::Relay => of::<RelaySpec>(),
        Kind::BackupKey => of::<BackupKeySpec>(),
        Kind::Node => of::<NodeSpec>(),
        Kind::NodeSettings => of::<NodeSettings>(),
        Kind::FleetSettings => of::<FleetSettings>(),
        Kind::Invite | Kind::Unknown => None,
    }
}

pub fn generated() -> anyhow::Result<Files> {
    fn json(value: &impl Serialize) -> anyhow::Result<String> {
        Ok(serde_json::to_string_pretty(value)? + "\n")
    }
    let schema = |name: &str| Path::new(SCHEMA_DIR).join(format!("{name}.json"));

    let mut files = Files::new();
    for kind in Kind::ALL {
        if let Some(spec) = spec_schema(*kind) {
            files.insert(schema(kind.key()), json(&spec)?);
        }
    }
    let manifest = schema_for!(Manifest);
    files.insert(schema("manifest"), json(&manifest)?);
    let properties = manifest.get("properties").and_then(Value::as_object);
    let properties = properties.into_iter().flatten();
    let fleet_wide = declared::fleet_wide(&properties.map(|(name, _)| name.clone()).collect())?;
    let options = options::options(manifest.as_value(), &fleet_wide)?;
    files.insert(OPTIONS.into(), options);
    files.insert(OPENAPI.into(), json(roost_api::openapi())?);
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
        std::fs::write(&path, content).with_context(|| format!("writing {}", path.display()))?;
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
    fn every_kind_of_a_manifest_has_a_schema() {
        let files = generated().unwrap();
        for name in ["vm", "nodeSettings", "manifest"] {
            let path = Path::new(SCHEMA_DIR).join(format!("{name}.json"));
            assert!(files.contains_key(&path), "{name}");
        }
        assert!(files.contains_key(Path::new(OPENAPI)));
        assert!(!files.keys().any(|path| path.ends_with("unknown.json")));
    }

    #[test]
    fn check_finds_changed_missing_and_extra_files() {
        let root = tempfile::tempdir().unwrap();
        let files = generated().unwrap();
        assert!(check(root.path(), &files).is_err());

        write(root.path(), &files).unwrap();
        check(root.path(), &files).unwrap();

        let vm = root.path().join(SCHEMA_DIR).join("vm.json");
        std::fs::write(&vm, "{}").unwrap();
        let extra = root.path().join(SCHEMA_DIR).join("gone.json");
        std::fs::write(&extra, "{}").unwrap();
        let error = check(root.path(), &files).unwrap_err().to_string();
        assert!(
            error.contains("vm.json") && error.contains("gone.json"),
            "{error}"
        );

        write(root.path(), &files).unwrap();
        check(root.path(), &files).unwrap();
        assert!(!extra.exists());
    }
}
