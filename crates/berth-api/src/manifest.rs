use std::collections::BTreeMap;

use berth_auth::{
    AclSpec, DeviceSpec, GrantSpec, GroupSpec, ProjectSpec, RoleSpec, TokenSpec, UserSpec,
};
use berth_spec::VmSpec;
use berth_types::{Labels, Name};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    ImageSpec, NodeSettings, NodeSpec, PutRequest, RelaySpec, StoragePoolSpec, VolumeSpec,
};

pub type ManifestEntry<S> = PutRequest<S>;

/// A complete set of declared objects: what `berth apply` reads and the Nix module writes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Manifest {
    pub version: u32,
    pub projects: BTreeMap<Name, ManifestEntry<ProjectSpec>>,
    pub users: BTreeMap<Name, ManifestEntry<UserSpec>>,
    pub groups: BTreeMap<Name, ManifestEntry<GroupSpec>>,
    pub roles: BTreeMap<Name, ManifestEntry<RoleSpec>>,
    pub acl: BTreeMap<Name, ManifestEntry<AclSpec>>,
    pub tokens: BTreeMap<Name, ManifestEntry<TokenSpec>>,
    pub devices: BTreeMap<Name, ManifestEntry<DeviceSpec>>,
    pub relays: BTreeMap<Name, ManifestEntry<RelaySpec>>,
    pub nodes: BTreeMap<Name, ManifestEntry<NodeSpec>>,
    pub grants: BTreeMap<Name, ManifestEntry<GrantSpec>>,
    /// For the node that applies the manifest.
    pub node_settings: Option<NodeSettings>,
    pub storage_pools: BTreeMap<Name, ManifestEntry<StoragePoolSpec>>,
    pub images: BTreeMap<Name, ManifestEntry<ImageSpec>>,
    pub volumes: BTreeMap<Name, ProjectEntry<VolumeSpec>>,
    pub vms: BTreeMap<Name, ProjectEntry<VmSpec>>,
}

impl Manifest {
    pub const VERSION: u32 = 1;
}

impl Default for Manifest {
    fn default() -> Self {
        Self {
            version: Self::VERSION,
            projects: BTreeMap::new(),
            users: BTreeMap::new(),
            groups: BTreeMap::new(),
            roles: BTreeMap::new(),
            acl: BTreeMap::new(),
            tokens: BTreeMap::new(),
            devices: BTreeMap::new(),
            relays: BTreeMap::new(),
            nodes: BTreeMap::new(),
            grants: BTreeMap::new(),
            node_settings: None,
            storage_pools: BTreeMap::new(),
            images: BTreeMap::new(),
            volumes: BTreeMap::new(),
            vms: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectEntry<S> {
    #[serde(default = "Name::default_project")]
    pub project: Name,
    #[serde(default)]
    pub labels: Labels,
    pub spec: S,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_manifest_with_a_vm_a_role_and_a_grant_parses() {
        let manifest: Manifest = serde_json::from_value(json!({
            "version": 1,
            "roles": { "console-only": { "spec": { "privileges": ["vm.console"] } } },
            "acl": { "alice-console": { "spec": {
                "path": "/projects/lab", "subject": { "user": "alice" }, "role": "console-only",
            } } },
            "grants": { "agents": { "spec": {
                "project": "lab", "bind": ["runner"], "ceilings": { "maxVms": 3 },
            } } },
            "vms": { "runner": { "project": "lab", "spec": { "memory": { "mib": 1024 } } } },
        }))
        .unwrap();
        let acl = &manifest.acl[&"alice-console".parse().unwrap()].spec;
        assert!(acl.propagate);
        assert_eq!(
            manifest.vms[&"runner".parse().unwrap()].project.as_str(),
            "lab"
        );
        let text = serde_json::to_string(&manifest).unwrap();
        assert_eq!(serde_json::from_str::<Manifest>(&text).unwrap(), manifest);
    }

    #[test]
    fn unknown_kinds_are_refused() {
        assert!(serde_json::from_value::<Manifest>(json!({ "secrets": {} })).is_err());
    }
}
