use std::collections::{BTreeMap, BTreeSet};

use roost_auth::{
    AclSpec, DeviceSpec, FleetSettings, GrantSpec, GroupSpec, ProjectSpec, RoleSpec, Signed,
    SignerId, TokenSpec, UserSpec,
};
use roost_fleet_core::KeyBinding;
use roost_spec::VmSpec;
use roost_types::{Arch, ImageFormat, Labels, Name, Sha256};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    AppendChange, BackupKeySpec, ImageSpec, Kind, NodeSettings, NodeSpec, PutKey, PutRequest,
    RelaySpec, StoragePoolSpec, VolumeSpec,
};

/// A complete set of declared objects: what `roost apply` reads and the Nix module writes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Manifest {
    pub version: u32,
    /// All defaults and limits that the fleet has for its VMs, also for those of single projects.
    /// They replace what somebody has set by hand, so a limit that is not in here is lifted.
    pub fleet_settings: Option<FleetSettings>,
    pub projects: BTreeMap<Name, ManifestEntry<ProjectSpec>>,
    pub users: BTreeMap<Name, ManifestEntry<UserSpec>>,
    pub groups: BTreeMap<Name, ManifestEntry<GroupSpec>>,
    pub roles: BTreeMap<Name, ManifestEntry<RoleSpec>>,
    pub acl: BTreeMap<Name, ManifestEntry<AclSpec>>,
    pub tokens: BTreeMap<Name, KeyEntry<TokenSpec>>,
    pub devices: BTreeMap<Name, KeyEntry<DeviceSpec>>,
    pub relays: BTreeMap<Name, ManifestEntry<RelaySpec>>,
    /// Who can open the backups that are made from now on. Only public halves.
    pub backup_keys: BTreeMap<Name, ManifestEntry<BackupKeySpec>>,
    /// Nodes join with an invite. This only sets what the fleet says about them.
    pub nodes: BTreeMap<Name, ManifestEntry<NodeSpec>>,
    pub grants: BTreeMap<Name, ManifestEntry<GrantSpec>>,
    /// For the node that applies the manifest.
    pub node_settings: Option<NodeSettings>,
    pub storage_pools: BTreeMap<Name, ManifestEntry<StoragePoolSpec>>,
    pub images: BTreeMap<Name, ManifestImage>,
    pub volumes: BTreeMap<Name, VolumeEntry>,
    pub vms: BTreeMap<Name, VmEntry>,
    /// Keys that must not work. Taking a key off the list does not bring it back.
    pub revoked_keys: BTreeSet<SignerId>,
    /// Changes and removals that an authority signed. Each has an effect once.
    pub signed_changes: Vec<AppendChange>,
}

impl Default for Manifest {
    fn default() -> Self {
        Self {
            version: Self::VERSION,
            fleet_settings: None,
            projects: BTreeMap::new(),
            users: BTreeMap::new(),
            groups: BTreeMap::new(),
            roles: BTreeMap::new(),
            acl: BTreeMap::new(),
            tokens: BTreeMap::new(),
            devices: BTreeMap::new(),
            relays: BTreeMap::new(),
            backup_keys: BTreeMap::new(),
            nodes: BTreeMap::new(),
            grants: BTreeMap::new(),
            node_settings: None,
            storage_pools: BTreeMap::new(),
            images: BTreeMap::new(),
            volumes: BTreeMap::new(),
            vms: BTreeMap::new(),
            revoked_keys: BTreeSet::new(),
            signed_changes: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(rename = "Declared{S}")]
pub struct ManifestEntry<S> {
    #[serde(default)]
    pub labels: Labels,
    pub spec: S,
    /// Take over an object that exists already and has no manager.
    #[serde(default)]
    pub adopt: bool,
}

/// A token or a device. The home node may add its key only with somebody's approval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(rename = "DeclaredKey{S}")]
pub struct KeyEntry<S> {
    #[serde(default)]
    pub labels: Labels,
    pub spec: S,
    #[serde(default)]
    pub adopt: bool,
    /// Signed by an authority, for the user who has the name now and not for a later one. Not needed
    /// while the home node's own key is an authority.
    #[serde(default)]
    pub binding: Option<Signed<KeyBinding>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VolumeEntry {
    #[serde(default = "Name::default_project")]
    pub project: Name,
    #[serde(default)]
    pub labels: Labels,
    pub spec: VolumeSpec,
    #[serde(default)]
    pub adopt: bool,
    #[serde(default)]
    pub on_remove: OnRemove,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManifestImage {
    #[serde(default)]
    pub labels: Labels,
    pub source: ManifestImageSource,
    /// Required for a URL.
    #[serde(default)]
    pub sha256: Option<Sha256>,
    /// Never guessed from the content.
    pub format: ImageFormat,
    #[serde(default)]
    pub arch: Option<Arch>,
    #[serde(default = "Name::default_storage")]
    pub storage: Name,
    #[serde(default)]
    pub adopt: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ManifestImageSource {
    /// Downloaded by the node.
    Url(String),
    /// Uploaded by whoever applies the manifest, from its own file system.
    File(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VmEntry {
    #[serde(default = "Name::default_project")]
    pub project: Name,
    #[serde(default)]
    pub labels: Labels,
    pub spec: VmSpec,
    #[serde(default)]
    pub on_remove: OnRemove,
    #[serde(default)]
    pub restart: RestartPolicy,
}

/// What happens to a VM or a volume when its entry disappears. That can be an accident, such as the
/// start of an older generation of the host, so data goes only with an entry that said so.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum OnRemove {
    /// Delete the VM and keep its disks as volumes. Keep a volume, and say so whenever the manifest
    /// is applied.
    #[default]
    KeepData,
    /// Delete the VM with its disks, or the volume.
    DeleteData,
    /// Leave the VM or the volume as it is, without a manager.
    Release,
}

/// What happens when a change needs a restart of the VM.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum RestartPolicy {
    #[default]
    Report,
    Apply,
}

impl<S: Clone> ManifestEntry<S> {
    pub fn put(&self) -> PutRequest<S> {
        PutRequest {
            labels: self.labels.clone(),
            spec: self.spec.clone(),
        }
    }
}

impl<S: Clone> KeyEntry<S> {
    pub fn put(&self) -> PutKey<S> {
        PutKey {
            labels: self.labels.clone(),
            spec: self.spec.clone(),
            binding: self.binding.clone(),
        }
    }
}

impl VolumeEntry {
    pub fn put(&self) -> PutRequest<VolumeSpec> {
        PutRequest {
            labels: self.labels.clone(),
            spec: self.spec.clone(),
        }
    }
}

impl VmEntry {
    pub fn put(&self) -> PutRequest<VmSpec> {
        PutRequest {
            labels: self.labels.clone(),
            spec: self.spec.clone(),
        }
    }
}

impl ManifestImage {
    /// The object that the image becomes once its digest is known.
    pub fn put(&self, sha256: Sha256) -> PutRequest<ImageSpec> {
        PutRequest {
            labels: self.labels.clone(),
            spec: ImageSpec {
                url: match &self.source {
                    ManifestImageSource::Url(url) => Some(url.clone()),
                    ManifestImageSource::File(_) => None,
                },
                sha256,
                format: self.format,
                arch: self.arch,
                storage: self.storage.clone(),
            },
        }
    }
}

/// Whether a manifest says the same as a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Declaration<'a> {
    No,
    Yes,
    /// Only if the digest in the request is that of this file. The manifest does not know it.
    IfFile(&'a str),
}

impl Manifest {
    pub const VERSION: u32 = 1;
    /// In bytes. Larger files are refused before they are parsed.
    pub const MAX_LEN: usize = 16 << 20;

    /// Compares a write with the manifest. The project matters only for kinds that have one.
    pub fn declares<S: Serialize>(
        &self,
        kind: Kind,
        project: Option<&Name>,
        name: &Name,
        put: &PutRequest<S>,
    ) -> Declaration<'_> {
        let Some(declared) = self.entry(kind, project, name) else {
            return Declaration::No;
        };
        let Ok(mut put) = serde_json::to_value(put) else {
            return Declaration::No;
        };
        let mut yes = Declaration::Yes;
        if kind == Kind::Image
            && let Some(image) = self.images.get(name)
            && image.sha256.is_none()
            && let ManifestImageSource::File(path) = &image.source
        {
            put["spec"]["sha256"] = declared["spec"]["sha256"].clone();
            yes = Declaration::IfFile(path);
        }
        if put == declared {
            yes
        } else {
            Declaration::No
        }
    }

    /// Whether the manifest has an entry for the object, whatever it says.
    pub fn names(&self, kind: Kind, project: Option<&Name>, name: &Name) -> bool {
        self.entry(kind, project, name).is_some()
    }

    /// The declared [`PutRequest`] as JSON, so every kind can be compared in the same way.
    fn entry(&self, kind: Kind, project: Option<&Name>, name: &Name) -> Option<Value> {
        fn json<S: Serialize>(put: PutRequest<S>) -> Option<Value> {
            serde_json::to_value(put).ok()
        }
        fn key<S: Clone + Serialize>(entry: &KeyEntry<S>) -> Option<Value> {
            json(PutRequest {
                labels: entry.labels.clone(),
                spec: entry.spec.clone(),
            })
        }
        match kind {
            Kind::Project => json(self.projects.get(name)?.put()),
            Kind::User => json(self.users.get(name)?.put()),
            Kind::Group => json(self.groups.get(name)?.put()),
            Kind::Role => json(self.roles.get(name)?.put()),
            Kind::AclEntry => json(self.acl.get(name)?.put()),
            Kind::Token => key(self.tokens.get(name)?),
            Kind::Device => key(self.devices.get(name)?),
            Kind::Relay => json(self.relays.get(name)?.put()),
            Kind::BackupKey => json(self.backup_keys.get(name)?.put()),
            Kind::Node => json(self.nodes.get(name)?.put()),
            Kind::Grant => json(self.grants.get(name)?.put()),
            Kind::StoragePool => json(self.storage_pools.get(name)?.put()),
            Kind::NodeSettings => json(PutRequest {
                labels: Labels::default(),
                spec: self.node_settings.clone()?,
            }),
            Kind::FleetSettings => json(PutRequest {
                labels: Labels::default(),
                spec: self.fleet_settings.clone()?,
            }),
            Kind::Image => {
                let image = self.images.get(name)?;
                json(image.put(image.sha256.unwrap_or(Sha256::new([0; 32]))))
            }
            Kind::Volume => {
                let volume = self.volumes.get(name)?;
                (Some(&volume.project) == project).then(|| json(volume.put()))?
            }
            Kind::Vm => {
                let vm = self.vms.get(name)?;
                (Some(&vm.project) == project).then(|| json(vm.put()))?
            }
            Kind::Invite | Kind::Unknown => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn name(text: &str) -> Name {
        text.parse().unwrap()
    }

    fn manifest() -> Manifest {
        serde_json::from_value(json!({
            "version": 1,
            "roles": { "console-only": { "spec": { "privileges": ["vm.console"] } } },
            "acl": { "alice-console": { "spec": {
                "path": "/projects/lab", "subject": { "user": "alice" }, "role": "console-only",
            } } },
            "nodes": { "attic": { "spec": { "pools": ["rack-1"] }, "labels": { "zone": "x" } } },
            "grants": { "agents": { "adopt": true, "spec": {
                "project": "lab", "bind": ["runner"], "privileges": ["vm.create"],
                "ceilings": { "maxVms": 3 },
            } } },
            "images": {
                "built": { "source": { "file": "/nix/store/x/disk.qcow2" }, "format": "qcow2" },
                "debian": {
                    "source": { "url": "https://example.net/debian.qcow2" },
                    "sha256": Sha256::of(b"debian"),
                    "format": "qcow2",
                },
            },
            "vms": { "runner": {
                "project": "lab", "spec": { "memory": { "mib": 1024 } }, "onRemove": "release",
            } },
            "revokedKeys": ["d_aaaaaaaaaaaaaaaaaaaaaaaaaa"],
        }))
        .unwrap()
    }

    #[test]
    fn a_manifest_with_every_shape_of_entry_round_trips() {
        let manifest = manifest();
        assert!(manifest.acl[&name("alice-console")].spec.propagate);
        let runner = &manifest.vms[&name("runner")];
        assert_eq!(runner.project.as_str(), "lab");
        assert_eq!(runner.on_remove, OnRemove::Release);
        assert_eq!(runner.restart, RestartPolicy::Report);
        assert!(manifest.grants[&name("agents")].adopt);
        let text = serde_json::to_string(&manifest).unwrap();
        assert_eq!(serde_json::from_str::<Manifest>(&text).unwrap(), manifest);
    }

    #[test]
    fn unknown_kinds_and_fields_are_refused() {
        for bad in [
            json!({ "secrets": {} }),
            json!({ "vms": { "x": { "spec": {}, "node": "attic" } } }),
            json!({ "revokedKeys": ["alice"] }),
            json!({ "images": { "x": { "source": "blank", "format": "raw" } } }),
        ] {
            assert!(
                serde_json::from_value::<Manifest>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_write_counts_as_declared_only_when_it_says_the_same() {
        let manifest = manifest();
        let lab = name("lab");
        let runner = name("runner");
        let mut put = json!({ "spec": { "memory": { "mib": 1024 }, "arch": null } });
        let declares = |project: &Name, put: &Value| {
            let body = serde_json::to_vec(put).unwrap();
            manifest.declares_put(Kind::Vm, Some(project), &runner, &body)
        };
        assert_eq!(declares(&lab, &put).unwrap(), Declaration::Yes);
        assert_eq!(declares(&name("other"), &put).unwrap(), Declaration::No);
        put["spec"]["cpu"] = json!({ "vcpus": 64 });
        assert_eq!(declares(&lab, &put).unwrap(), Declaration::No);
        put["extra"] = json!(true);
        assert!(declares(&lab, &put).is_err());

        let mut node = manifest.nodes[&name("attic")].put();
        let declares = |node: &_| manifest.declares(Kind::Node, None, &name("attic"), node);
        assert_eq!(declares(&node), Declaration::Yes);
        node.labels = Labels::default();
        assert_eq!(declares(&node), Declaration::No);
    }

    #[test]
    fn an_image_from_a_file_needs_a_look_at_the_file() {
        let manifest = manifest();
        let declares = |image: &str, spec: Value| {
            let body = serde_json::to_vec(&json!({ "spec": spec })).unwrap();
            manifest
                .declares_put(Kind::Image, None, &name(image), &body)
                .unwrap()
        };
        let built = json!({ "sha256": Sha256::of(b"any"), "format": "qcow2" });
        assert_eq!(
            declares("built", built),
            Declaration::IfFile("/nix/store/x/disk.qcow2")
        );
        let raw = json!({ "sha256": Sha256::of(b"any"), "format": "raw" });
        assert_eq!(declares("built", raw), Declaration::No);
        let url = "https://example.net/debian.qcow2";
        let debian = |content: &[u8]| json!({ "url": url, "sha256": Sha256::of(content), "format": "qcow2" });
        assert_eq!(declares("debian", debian(b"debian")), Declaration::Yes);
        assert_eq!(declares("debian", debian(b"other")), Declaration::No);
    }

    #[test]
    fn an_entry_is_found_by_kind_project_and_name() {
        let manifest = manifest();
        assert!(manifest.names(Kind::Role, None, &name("console-only")));
        assert!(!manifest.names(Kind::Group, None, &name("console-only")));
        assert!(manifest.names(Kind::Vm, Some(&name("lab")), &name("runner")));
        assert!(!manifest.names(Kind::Vm, Some(&name("default")), &name("runner")));
    }
}
