use std::collections::{BTreeMap, BTreeSet};

use roost_auth::{
    AclSpec, DeviceSpec, FleetSettings, GrantSpec, GroupSpec, ProjectSpec, RoleSpec, Signed,
    SignerId, TokenSpec, UserSpec,
};
use roost_fleet_core::KeyBinding;
use roost_spec::{VmSpec, code};
use roost_types::{Arch, ImageFormat, Labels, Name, OnExpire, Sha256};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{
    AppendChange, BackupKeySpec, COLLECTIONS, ImageSpec, Kind, NodeSettings, NodeSpec, PutKey,
    PutRequest, PutVm, RelaySpec, StoragePoolSpec, VolumeSpec, collection,
    validate::{IMAGE, absolute, prefixed, url, validate},
};

/// A complete set of declared objects: what `roost apply` reads and the Nix module writes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Manifest {
    #[schemars(with = "u32")]
    pub version: ManifestVersion,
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

validate! {
    Manifest: |manifest, issues| {
        if manifest.version != Manifest::VERSION {
            issues.add(
                "version",
                code::UNSUPPORTED,
                format!("this release reads version {}", Manifest::VERSION.0),
            );
        }
        // The node that gets an image refuses its labels.
        for found in COLLECTIONS.iter().filter(|found| found.kind != Kind::Image) {
            (found.check)(manifest, issues);
        }
        for (name, vm) in &manifest.vms {
            let mut put = vm.put();
            let ends = take_ephemeral(&mut put.spec);
            prefixed(issues, &format!("vms.{name}"), put.validate());
            for field in ends {
                let message = "a declared VM is persistent, because the next look at the manifest \
                               would make it again, without its data";
                issues.add(format!("vms.{name}.spec.{field}"), code::CONFLICT, message);
            }
        }
        if let Some(settings) = &manifest.fleet_settings {
            prefixed(issues, "fleetSettings", settings.validate());
        }
        if let Some(settings) = &manifest.node_settings {
            prefixed(issues, "nodeSettings", settings.validate());
        }
        for (name, image) in &manifest.images {
            let path = |field: &str| format!("images.{name}.{field}");
            match &image.source {
                ManifestImageSource::Url(address) => {
                    url(issues, &path("source.url"), address, IMAGE);
                    if image.sha256.is_none() {
                        issues.add(path("sha256"), code::REQUIRED, "a download needs a digest");
                    }
                }
                ManifestImageSource::File(file) => absolute(issues, &path("source.file"), file),
            }
        }
    }
}

/// Takes out whatever makes the VM an ephemeral one, and says what that was. Beside the `persistent`
/// of the entry, the rules for a spec would only call it a contradiction.
fn take_ephemeral(spec: &mut VmSpec) -> Vec<&'static str> {
    let goes = spec.persistent.take_if(|persistent| !*persistent);
    let idle = spec.idle_timeout_seconds.take();
    let keep = spec.keep_stopped_seconds.take();
    let end = spec.delete_after_seconds.take();
    let is_deleted = spec.on_expire.take_if(|end| *end == OnExpire::Delete);
    let said = [
        goes.map(|_| "persistent"),
        idle.map(|_| "idleTimeoutSeconds"),
        keep.map(|_| "keepStoppedSeconds"),
        end.map(|_| "deleteAfterSeconds"),
        is_deleted.map(|_| "onExpire"),
    ];
    said.into_iter().flatten().collect()
}

/// A file that names none is for this release.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestVersion(pub u32);

impl Default for ManifestVersion {
    fn default() -> Self {
        Manifest::VERSION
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
    /// What the VM shall be. It is persistent, whatever the default of its project is. So it can have a
    /// time at which it is stopped, and none at which it is deleted.
    #[serde(deserialize_with = "persistent")]
    pub spec: VmSpec,
    #[serde(default)]
    pub on_remove: OnRemove,
    #[serde(default)]
    pub restart: RestartPolicy,
}

/// Says that a VM stays where the file leaves it out. Whoever applies the manifest sends that to a
/// node, which compares it with the same file.
fn persistent<'de, D: Deserializer<'de>>(deserializer: D) -> Result<VmSpec, D::Error> {
    let mut spec = VmSpec::deserialize(deserializer)?;
    spec.persistent.get_or_insert(true);
    Ok(spec)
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

/// An entry about an object of a [`crate::Collection`]. The kinds have entries of different shapes.
pub trait Entry<B>: Sized {
    /// Where it has the project of its object. `None` for a kind that is in none.
    const PROJECT: Option<fn(&Self) -> &Name>;
    /// Where it says what happens to the object's data. `None` for a kind that has none that anybody
    /// would miss: such an object is deleted as soon as its entry is gone.
    const ON_REMOVE: Option<fn(&Self) -> OnRemove>;

    /// What creates the object or makes it what the entry says.
    fn put(&self) -> B;
    /// Whether to take over an object that exists already and has no manager.
    fn adopt(&self) -> bool;

    fn project(&self) -> Option<&Name> {
        Self::PROJECT.map(|project| project(self))
    }

    fn on_remove(&self) -> Option<OnRemove> {
        Self::ON_REMOVE.map(|on_remove| on_remove(self))
    }
}

impl<S: Clone> Entry<PutRequest<S>> for ManifestEntry<S> {
    const PROJECT: Option<fn(&Self) -> &Name> = None;
    const ON_REMOVE: Option<fn(&Self) -> OnRemove> = None;

    fn put(&self) -> PutRequest<S> {
        PutRequest {
            labels: self.labels.clone(),
            spec: self.spec.clone(),
        }
    }

    fn adopt(&self) -> bool {
        self.adopt
    }
}

impl<S: Clone> Entry<PutKey<S>> for KeyEntry<S> {
    const PROJECT: Option<fn(&Self) -> &Name> = None;
    const ON_REMOVE: Option<fn(&Self) -> OnRemove> = None;

    fn put(&self) -> PutKey<S> {
        PutKey {
            labels: self.labels.clone(),
            spec: self.spec.clone(),
            binding: self.binding.clone(),
        }
    }

    fn adopt(&self) -> bool {
        self.adopt
    }
}

impl Entry<PutRequest<VolumeSpec>> for VolumeEntry {
    const PROJECT: Option<fn(&Self) -> &Name> = Some(|entry| &entry.project);
    const ON_REMOVE: Option<fn(&Self) -> OnRemove> = Some(|entry| entry.on_remove);

    fn put(&self) -> PutRequest<VolumeSpec> {
        PutRequest {
            labels: self.labels.clone(),
            spec: self.spec.clone(),
        }
    }

    fn adopt(&self) -> bool {
        self.adopt
    }
}

/// The digest of a local file has to be filled in first. Without one it is all zeros.
impl Entry<PutRequest<ImageSpec>> for ManifestImage {
    const PROJECT: Option<fn(&Self) -> &Name> = None;
    const ON_REMOVE: Option<fn(&Self) -> OnRemove> = None;

    fn put(&self) -> PutRequest<ImageSpec> {
        PutRequest {
            labels: self.labels.clone(),
            spec: ImageSpec {
                url: match &self.source {
                    ManifestImageSource::Url(url) => Some(url.clone()),
                    ManifestImageSource::File(_) => None,
                },
                sha256: self.sha256.unwrap_or(Sha256::new([0; 32])),
                format: self.format,
                arch: self.arch,
                storage: self.storage.clone(),
            },
        }
    }

    fn adopt(&self) -> bool {
        self.adopt
    }
}

impl VmEntry {
    pub fn put(&self) -> PutVm {
        PutRequest {
            labels: self.labels.clone(),
            spec: self.spec.clone(),
        }
    }
}

/// What should happen to data, by the kind, the project and the name of the object that has it.
pub(crate) type Data = BTreeMap<(Kind, Name, Name), OnRemove>;

/// Whether a manifest says the same as a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Declaration<'a> {
    No,
    Yes,
    /// Only if the digest in the request is that of this file. The manifest does not know it.
    IfFile(&'a str),
}

impl Manifest {
    pub const VERSION: ManifestVersion = ManifestVersion(1);
    /// In bytes. Larger files are refused before they are parsed.
    pub const MAX_LEN: usize = 16 << 20;

    /// Whether the entry of an object says the same as the body of its PUT. The project matters only
    /// for kinds that have one. Fails for a body that the handler of the PUT would refuse as well.
    pub fn declares_put(
        &self,
        kind: Kind,
        project: Option<&Name>,
        name: &Name,
        body: &[u8],
    ) -> Result<Declaration<'_>, serde_json::Error> {
        fn plain<S: DeserializeOwned + Serialize>(body: &[u8]) -> Result<Value, serde_json::Error> {
            serde_json::to_value(serde_json::from_slice::<PutRequest<S>>(body)?)
        }
        let mut asked = match kind {
            Kind::Vm => plain::<VmSpec>(body)?,
            Kind::NodeSettings => plain::<NodeSettings>(body)?,
            Kind::FleetSettings => plain::<FleetSettings>(body)?,
            kind => match collection(kind) {
                Some(collection) => (collection.asked)(body)?,
                None => return Ok(Declaration::No),
            },
        };
        let Some(declared) = self.entry(kind, project, name) else {
            return Ok(Declaration::No);
        };
        let mut yes = Declaration::Yes;
        if kind == Kind::Image
            && let Some(image) = self.images.get(name)
            && image.sha256.is_none()
            && let ManifestImageSource::File(path) = &image.source
        {
            asked["spec"]["sha256"] = declared["spec"]["sha256"].clone();
            yes = Declaration::IfFile(path);
        }
        Ok(if asked == declared {
            yes
        } else {
            Declaration::No
        })
    }

    /// Whether the manifest has an entry for the object, whatever it says.
    pub fn names(&self, kind: Kind, project: Option<&Name>, name: &Name) -> bool {
        self.entry(kind, project, name).is_some()
    }

    /// Whether an entry asks to take over the object if nobody manages it.
    pub fn adopts(&self, kind: Kind, name: &Name) -> bool {
        let entry = collection(kind).and_then(|collection| (collection.entry)(self, name));
        entry.is_some_and(|entry| entry.adopt)
    }

    /// What the entries say about data. Whoever deletes objects has to remember it, because the entry
    /// is gone by then.
    pub fn data(&self) -> Data {
        let vms = self.vms.iter().map(|(name, vm)| {
            let object = (Kind::Vm, vm.project.clone(), name.clone());
            (object, vm.on_remove)
        });
        let others = COLLECTIONS.iter().flat_map(|found| (found.data)(self));
        vms.chain(others).collect()
    }

    /// The declared [`PutRequest`] as JSON.
    fn entry(&self, kind: Kind, project: Option<&Name>, name: &Name) -> Option<Value> {
        fn settings<S: Clone + Serialize>(spec: &Option<S>) -> Option<Value> {
            let put = PutRequest {
                labels: Labels::default(),
                spec: spec.clone()?,
            };
            serde_json::to_value(put).ok()
        }
        let (own, put) = match kind {
            Kind::NodeSettings => return settings(&self.node_settings),
            Kind::FleetSettings => return settings(&self.fleet_settings),
            Kind::Vm => {
                let vm = self.vms.get(name)?;
                (
                    Some(vm.project.clone()),
                    serde_json::to_value(vm.put()).ok()?,
                )
            }
            kind => {
                let entry = (collection(kind)?.entry)(self, name)?;
                (entry.project, entry.put)
            }
        };
        let is_meant = own.is_none() || own.as_ref() == project;
        is_meant.then_some(put)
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
    fn a_declared_vm_is_persistent() {
        let read = |spec: Value| {
            let entry: VmEntry = serde_json::from_value(json!({ "spec": spec })).unwrap();
            entry.put().spec
        };
        for spec in [
            json!({}),
            json!({ "persistent": null }),
            json!({ "persistent": true }),
        ] {
            assert_eq!(read(spec).persistent, Some(true));
        }
        let stopped = read(json!({ "ttlSeconds": 60 }));
        assert_eq!(
            (stopped.persistent, stopped.ttl_seconds),
            (Some(true), Some(60))
        );
        // It is refused with a reason, and not changed into something that nobody wrote.
        assert_eq!(read(json!({ "persistent": false })).persistent, Some(false));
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
        let mut put = json!({
            "spec": { "memory": { "mib": 1024 }, "arch": null, "persistent": true },
        });
        let declares = |project: &Name, put: &Value| {
            let body = serde_json::to_vec(put).unwrap();
            manifest.declares_put(Kind::Vm, Some(project), &runner, &body)
        };
        assert_eq!(declares(&lab, &put).unwrap(), Declaration::Yes);
        assert_eq!(declares(&name("other"), &put).unwrap(), Declaration::No);
        let mut unsaid = put.clone();
        unsaid["spec"]["persistent"] = Value::Null;
        // A default would say what becomes of the VM, and that is not what the manifest says.
        assert_eq!(declares(&lab, &unsaid).unwrap(), Declaration::No);
        put["spec"]["cpu"] = json!({ "vcpus": 64 });
        assert_eq!(declares(&lab, &put).unwrap(), Declaration::No);
        put["extra"] = json!(true);
        assert!(declares(&lab, &put).is_err());

        let mut node = manifest.nodes[&name("attic")].put();
        let declares = |node: &PutRequest<NodeSpec>| {
            let body = serde_json::to_vec(node).unwrap();
            let declared = manifest.declares_put(Kind::Node, None, &name("attic"), &body);
            declared.unwrap()
        };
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
