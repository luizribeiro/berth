use std::{collections::BTreeMap, fmt, net::Ipv4Addr, str::FromStr};

use roost_auth::DelegateSpec;
use roost_types::{
    AgentInstall, Arch, GiB, MIN_IDLE_TIMEOUT_SECONDS, Mac, MiB, Name, NetworkName, OnExpire,
    Origins, ParseError, Protocol, Reach, Sha256,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{CpuModel, MAX_EPHEMERAL_SECONDS, PlacementSpec, lifetime::Words, write_out};

/// What somebody wants a VM to be. Every field may be left out, so `{}` is valid JSON for it.
/// [`crate::resolve`] makes a [`crate::CompleteSpec`] of it before anybody decides about it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct VmSpec {
    /// Taken from the root image, or else from the node, when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arch: Option<Arch>,
    pub cpu: CpuSpec,
    pub memory: MemorySpec,
    pub firmware: FirmwareSpec,
    pub disks: BTreeMap<Name, DiskSpec>,
    /// `{}` means no network. One interface named `lan` in the network `user` when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nics: Option<BTreeMap<Name, NicSpec>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cloud_init: Option<CloudInitSpec>,
    pub agent: AgentSpec,
    /// `rerunOnFailure` when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_strategy: Option<RunStrategy>,
    pub stop: StopSpec,
    pub autostart: AutostartSpec,
    /// The VM stays until somebody deletes it. When absent, a new VM is an ephemeral one, unless
    /// `ttlSeconds` or a default says otherwise: it is stopped when nobody uses it, and deleted
    /// later. A manifest makes a persistent one then. To keep a VM, change this to `true`. A whole
    /// new spec without a word about the lifetime leaves the VM the one that it has.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persistent: Option<bool>,
    /// Stop an ephemeral VM after nobody has used it for this long, 5 minutes to 90 days. An hour
    /// when absent, or never if there is `deleteAfterSeconds`. Its guest is asked to shut down and
    /// keeps its power if it does not. Only time in which the node can tell that nobody uses the
    /// VM counts, and for that it needs the roost agent in the guest.
    #[schemars(range(min = MIN_IDLE_TIMEOUT_SECONDS, max = MAX_EPHEMERAL_SECONDS))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_timeout_seconds: Option<u64>,
    /// Delete an ephemeral VM after it has been stopped for this long, at most 90 days. A week when
    /// absent, or never if there is `deleteAfterSeconds`. Less than a week counts only if the node
    /// saw that the end was wanted: somebody stopped the VM, its guest shut down by itself, or it
    /// did so because nobody used the VM. After any other end, such as a crash or a shutdown of the
    /// host, and when a start has failed since, the VM is kept for a week. So is one on the backend
    /// `vz` whose guest shut down by itself, because the node cannot see that there. With 0,
    /// stopping the VM deletes it. Less than an hour holds only if whoever ended the VM could know of
    /// it: a VM that was down already and was to be kept for longer is kept for a week, or until
    /// somebody stops it once more.
    #[schemars(range(max = MAX_EPHEMERAL_SECONDS))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_stopped_seconds: Option<u64>,
    /// Delete an ephemeral VM this long after its creation, whether somebody uses it or not. That
    /// may be at most 90 days away when somebody sets it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delete_after_seconds: Option<u64>,
    /// Stop a persistent VM this long after its creation. It keeps its disks. Never when absent.
    #[doc(alias = "vm.expiration")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_seconds: Option<u64>,
    /// The former way to say what happens to the VM after `ttlSeconds`. `stop` means the same as
    /// `persistent`, and an answer has it only beside `ttlSeconds`. `delete` is refused, because
    /// `deleteAfterSeconds` says that.
    #[schemars(schema_with = "taken_on_expire")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_expire: Option<OnExpire>,
    /// Refuse to delete the VM until this is false. True when absent, except for an ephemeral VM,
    /// which cannot be protected, and for one that a guest made.
    #[doc(alias = "vm.protection")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protected: Option<bool>,
    pub placement: PlacementSpec,
    /// What the new VM may create itself. Only a creator that holds as much may give it.
    #[doc(alias = "vm.delegation")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delegate: Option<DelegateSpec>,
}

impl VmSpec {
    /// `None` if a default has to say it.
    pub fn is_ephemeral(&self) -> Option<bool> {
        Words::of(self).is_ephemeral()
    }

    /// The spec for a copy of the VM, without what only one VM can have.
    #[must_use]
    pub fn for_clone(&self) -> Self {
        let mut spec = self.clone();
        write_out(&mut spec, &mut Origins::new());
        // The original may have it from before there was a limit. The copy is a new VM.
        let end = &mut spec.delete_after_seconds;
        *end = end.map(|end| end.min(MAX_EPHEMERAL_SECONDS));
        spec.delegate = None;
        // Two guests must not answer to one name. Without one here, cloud-init and the agent of the
        // guest take the name of the VM.
        if let Some(cloud_init) = &mut spec.cloud_init {
            cloud_init.hostname = None;
        } else if self.has_old_system() {
            // It was the same machine in this VM as before, and goes on with the settings that an
            // earlier VM had from cloud-init. In the copy they belong to another machine: its keys, its
            // name, and the address of its network card.
            spec.cloud_init = Some(CloudInitSpec::default());
        }
        for nic in spec.nics.iter_mut().flat_map(BTreeMap::values_mut) {
            nic.mac = None;
            for forward in nic.forwards.values_mut() {
                forward.host_port = None;
            }
        }
        spec
    }

    /// Whether both let the same people into the guest, by its user, the user's keys, and user data,
    /// which can add anybody.
    pub fn same_credentials(&self, other: &Self) -> bool {
        let credentials = |spec: &Self| {
            // Without `..`, so that somebody decides about a new field.
            let CloudInitSpec {
                hostname: _,
                user,
                ssh_authorized_keys,
                user_data,
            } = spec.cloud_init.clone().unwrap_or_default();
            (user, ssh_authorized_keys, user_data)
        };
        credentials(self) == credentials(other)
    }

    /// The keys that may log in to the guest, besides those that it has by itself.
    pub fn ssh_keys(&self) -> &[String] {
        let cloud_init = self.cloud_init.as_ref();
        cloud_init.map_or(&[], |given| &given.ssh_authorized_keys)
    }

    /// The names of the images that the disks start from. Images given by digest have none.
    pub fn image_names(&self) -> impl Iterator<Item = &Name> {
        self.disks.values().filter_map(|disk| match &disk.source {
            DiskSource::Image(ImageRef::Name(name)) => Some(name),
            _ => None,
        })
    }

    /// Whether the VM boots from a system that is there, and not from an installer. Some installers
    /// begin by themselves when they find data for cloud-init, and nobody has said that yet.
    pub fn has_system(&self) -> bool {
        self.system().is_some()
    }

    /// Whether that system may have run before the VM was made.
    pub fn has_old_system(&self) -> bool {
        matches!(self.system(), Some(DiskSource::Volume(_)))
    }

    fn system(&self) -> Option<&DiskSource> {
        let has_order = self.disks.values().any(|disk| disk.boot_order.is_some());
        let mut boots: Vec<_> = (self.disks.iter())
            .filter(|(_, disk)| disk.boot_order.is_some() == has_order)
            .collect();
        boots.sort_by_key(|(name, disk)| (disk.boot_order, **name != Name::root_disk()));
        let ((_, first), rest) = boots.split_first()?;
        let mut others = rest.iter().map(|(_, disk)| &disk.source);
        let is_image = |source: &DiskSource| matches!(source, DiskSource::Image(_));
        let is_there = match first.source {
            _ if first.read_only => false,
            DiskSource::Blank => false,
            // Whoever wants to boot from another disk after that one is about to fill it.
            DiskSource::Image(_) => !has_order || others.all(is_image),
            // Nobody knows whether the volume is empty, and then the image is next.
            DiskSource::Volume(_) => !others.any(is_image),
        };
        is_there.then_some(&first.source)
    }

    /// Every port forward of every network interface.
    pub fn forwards(&self) -> impl Iterator<Item = (&Name, &Name, &PortForward)> {
        self.nics.iter().flatten().flat_map(|(nic, spec)| {
            spec.forwards
                .iter()
                .map(move |(name, forward)| (nic, name, forward))
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct AutostartSpec {
    /// Whether the host starts the VM when it boots, without roostd. When absent, roostd starts a
    /// VM that was running before, as `runStrategy` says.
    #[doc(alias = "vm.autostart")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Lower numbers start first.
    pub order: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct CpuSpec {
    /// 2 when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vcpus: Option<u16>,
    /// `host`, or a model of QEMU with its version, such as `EPYC-v4`. All that the CPU of the
    /// host has when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<CpuModel>,
    /// Whether the guest may run VMs of its own. It may not when absent, because one that may can
    /// reach much more of the host's kernel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nested: Option<bool>,
    /// How much of the CPUs the VM gets beside the others on its node when they are all busy. One with
    /// 200 gets twice as much as one with 100, which is what a VM has when absent. An idle CPU is for
    /// whoever wants it, whatever its weight is. A change counts at once.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 10_000))]
    pub weight: Option<u16>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct MemorySpec {
    /// 2048 when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mib: Option<MiB>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct FirmwareSpec {
    pub kind: FirmwareKind,
    pub secure_boot: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum FirmwareKind {
    #[default]
    Uefi,
    /// Boot the node's Linux kernel and initramfs directly.
    Linux,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiskSpec {
    pub source: DiskSource,
    /// In GiB. A disk from an image is at least as large as that, and one from a volume as large as
    /// the volume. It can only grow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<GiB>,
    #[serde(default)]
    pub read_only: bool,
    /// Lower numbers are tried first. Then come the disks without one: `root`, and the others in the
    /// order in which the guest finds them.
    #[doc(alias = "boot.default-order")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_order: Option<u8>,
    /// The storage pool that holds the disk.
    #[serde(default = "Name::default_storage")]
    pub storage: Name,
}

impl DiskSpec {
    /// A disk with the defaults for everything but its source.
    pub fn new(source: DiskSource) -> Self {
        Self {
            source,
            size: None,
            read_only: false,
            boot_order: None,
            storage: Name::default_storage(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum DiskSource {
    Image(ImageRef),
    Blank,
    Volume(Name),
}

/// A named image, or exact content.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ImageRef {
    Name(Name),
    Digest(Sha256),
}

impl fmt::Display for ImageRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Name(name) => name.fmt(f),
            Self::Digest(digest) => write!(f, "sha256:{digest}"),
        }
    }
}

impl FromStr for ImageRef {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, ParseError> {
        match text.strip_prefix("sha256:") {
            Some(digest) => digest.parse().map(Self::Digest),
            None => text.parse().map(Self::Name),
        }
    }
}

roost_types::text_serde!(
    ImageRef,
    "ImageRef",
    "^(sha256:[0-9a-f]{64}|[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?)$"
);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct NicSpec {
    pub network: NetworkName,
    /// Generated once and then kept when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mac: Option<Mac>,
    /// Where the guest gets. `internet` for a VM with a hard end or `keepStoppedSeconds: 0`, else
    /// `lan`. `all` includes the host itself and takes the right `network.expose`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reach: Option<Reach>,
    pub forwards: BTreeMap<Name, PortForward>,
}

impl NicSpec {
    /// No more than somebody decided.
    pub fn reach(&self) -> Reach {
        self.reach.unwrap_or(Reach::Internet)
    }
}

impl Default for NicSpec {
    fn default() -> Self {
        Self {
            network: NetworkName::user(),
            mac: None,
            reach: None,
            forwards: BTreeMap::new(),
        }
    }
}

/// [`OnExpire::Delete`] is only there for what an older version has stored.
fn taken_on_expire(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "anyOf": [{ "type": "string", "enum": [OnExpire::Stop] }, { "type": "null" }]
    })
}

fn loopback() -> Ipv4Addr {
    Ipv4Addr::LOCALHOST
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PortForward {
    #[serde(default)]
    pub protocol: Protocol,
    #[serde(default = "loopback")]
    #[schemars(with = "String")]
    pub host_address: Ipv4Addr,
    /// A free port is chosen when absent.
    #[doc(alias = "net.port-auto")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_port: Option<u16>,
    pub guest_port: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct CloudInitSpec {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<Name>,
    #[doc(alias = "net.ssh")]
    pub ssh_authorized_keys: Vec<String>,
    /// Passed through as is. Cannot be combined with `user` or `sshAuthorizedKeys`. Everybody on
    /// the machine can read what is declared in Nix, so no password or token goes in there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_data: Option<String>,
}

/// The program that runs commands in the guest for the host, and shuts it down in order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct AgentSpec {
    /// Whether Roost installs it when the guest boots first. A guest that cannot take it works
    /// without. Counts only for a new VM. `on` when absent, except for a VM that boots from a volume
    /// and has no `cloudInit`: that system may have run before, and is set up as a new one only if
    /// this says `on`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<AgentInstall>,
}

#[doc(alias = "vm.run-strategy")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum RunStrategy {
    /// Started again whenever it stops.
    Always,
    /// Started again only when it fails, and left off when its user shuts it down.
    RerunOnFailure,
    /// Started and stopped only on request.
    Manual,
    /// Kept stopped.
    Halted,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct StopSpec {
    /// How long the guest may take to shut down before it is powered off. 90 when absent.
    #[doc(alias = "vm.stop.timeout")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graceful_timeout_seconds: Option<u32>,
}

roost_types::keyed_enum!(
    VmPhase {
    Pending => "pending",
    Starting => "starting",
    Running => "running",
    Paused => "paused",
    Stopping => "stopping",
    Stopped => "stopped",
    Failed => "failed",
    Unknown => "unknown",
} else Unknown);

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn what_nobody_said_is_not_sent() {
        let spec: VmSpec = serde_json::from_value(json!({})).unwrap();
        assert_eq!(spec, VmSpec::default());
        let disk = json!({ "source": "blank" });
        let spec = json!({
            "disks": { "a": disk }, "nics": { "lan": { "forwards": { "x": { "guestPort": 1 } } } },
            "cloudInit": {}, "autostart": {},
        });
        let spec: VmSpec = serde_json::from_value(spec).unwrap();
        let text = serde_json::to_string(&spec).unwrap();
        assert!(!text.contains("null"), "{text}");
    }

    #[test]
    fn a_realistic_spec_round_trips() {
        let input = json!({
            "cpu": { "vcpus": 4 },
            "memory": { "mib": 4096 },
            "disks": {
                "root": { "source": { "image": "debian-13" }, "size": 20, "bootOrder": 1 },
                "scratch": { "source": "blank", "size": 5 },
            },
            "nics": { "lan": { "forwards": { "ssh": { "guestPort": 22 } } } },
            "ttlSeconds": 600,
            "placement": { "target": { "pool": "rack-1" } },
        });
        let spec: VmSpec = serde_json::from_value(input).unwrap();
        assert_eq!(
            spec.disks[&"root".parse().unwrap()].storage.as_str(),
            "default"
        );
        let (_, _, ssh) = spec.forwards().next().unwrap();
        assert_eq!(ssh.host_address, Ipv4Addr::LOCALHOST);
        assert_eq!(ssh.protocol, Protocol::Tcp);
        let again = serde_json::from_str(&serde_json::to_string(&spec).unwrap()).unwrap();
        assert_eq!(spec, again);
    }

    #[test]
    fn a_clone_shares_no_address_and_gets_no_rights() {
        let spec: VmSpec = serde_json::from_value(json!({
            "nics": { "lan": {
                "mac": "52:54:00:12:34:56",
                "forwards": { "ssh": { "hostPort": 2222, "guestPort": 22 } },
            } },
            "delegate": { "privileges": ["vm.create"] },
            "cloudInit": { "hostname": "db.example.net", "user": "ops" },
        }))
        .unwrap();
        let clone = spec.for_clone();
        let (_, _, ssh) = clone.forwards().next().unwrap();
        assert_eq!((ssh.host_port, ssh.guest_port), (None, 22));
        assert_eq!(clone.nics.unwrap()[&"lan".parse().unwrap()].mac, None);
        assert_eq!(clone.delegate, None);
        assert_eq!(clone.cpu, spec.cpu);
        let cloud_init = clone.cloud_init.unwrap();
        assert_eq!(cloud_init.hostname, None);
        assert_eq!(cloud_init.user, spec.cloud_init.unwrap().user);
    }

    #[test]
    fn the_copy_of_an_old_system_is_set_up_as_a_new_machine() {
        let copied = |spec| {
            let spec: VmSpec = serde_json::from_value(spec).unwrap();
            spec.for_clone().cloud_init
        };
        let old = json!({ "root": { "source": { "volume": "old" } } });
        let set_up = Some(CloudInitSpec::default());
        assert_eq!(copied(json!({ "disks": old })), set_up);
        let user = json!({ "user": "ops" });
        let named = copied(json!({ "disks": old, "cloudInit": user }));
        assert_eq!(named, serde_json::from_value(user).unwrap());
        // It could answer the questions of an installer.
        let blank = json!({ "root": { "source": "blank" }, "old": old["root"] });
        assert_eq!(copied(json!({ "disks": blank })), None);
    }

    #[test]
    fn an_installer_is_told_from_a_system() {
        let blank = json!({ "source": "blank" });
        let image = json!({ "source": { "image": "debian13" } });
        let volume = json!({ "source": { "volume": "old" } });
        let cd = json!({ "source": { "image": "installer" }, "readOnly": true });
        let order = |disk: &serde_json::Value, order: u8| {
            let mut disk = disk.clone();
            disk["bootOrder"] = order.into();
            disk
        };
        for (disks, expected) in [
            (json!({}), false),
            (json!({ "root": blank }), false),
            (json!({ "root": blank, "cd": cd }), false),
            (json!({ "root": blank, "cd": image }), false),
            (json!({ "root": volume, "cd": image }), false),
            (
                json!({ "root": order(&blank, 2), "cd": order(&image, 1) }),
                false,
            ),
            (
                json!({ "root": order(&blank, 1), "cd": order(&image, 2) }),
                false,
            ),
            (
                json!({ "root": order(&volume, 2), "cd": order(&image, 1) }),
                false,
            ),
            (json!({ "root": blank, "cd": order(&cd, 1) }), false),
            (json!({ "root": image }), true),
            (json!({ "root": volume }), true),
            (json!({ "a": image, "root": image, "z": blank }), true),
            (json!({ "root": volume, "data": volume }), true),
            (json!({ "root": blank, "system": order(&volume, 1) }), true),
            (json!({ "root": order(&image, 1), "data": blank }), true),
            (
                json!({ "root": order(&image, 1), "old": order(&image, 2) }),
                true,
            ),
        ] {
            let spec = json!({ "disks": disks });
            let spec: VmSpec = serde_json::from_value(spec.clone()).unwrap();
            assert_eq!(spec.has_system(), expected, "{disks}");
            let is_volume = ["root", "system"]
                .iter()
                .any(|name| disks[name]["source"].get("volume").is_some());
            assert_eq!(spec.has_old_system(), expected && is_volume, "{disks}");
        }
    }

    #[test]
    fn credentials_are_what_lets_somebody_in() {
        let spec = |cloud_init| VmSpec {
            cloud_init: serde_json::from_value(cloud_init).unwrap(),
            ..VmSpec::default()
        };
        let none = spec(json!(null));
        assert!(none.same_credentials(&spec(json!({}))));
        assert!(none.same_credentials(&spec(json!({ "hostname": "web" }))));
        let mut bigger = none.clone();
        bigger.cpu.vcpus = Some(8);
        assert!(none.same_credentials(&bigger));

        for given in [
            json!({ "user": "ops" }),
            json!({ "sshAuthorizedKeys": ["ssh-ed25519 AAAA"] }),
            json!({ "userData": "#cloud-config" }),
        ] {
            let given = spec(given);
            assert!(given.same_credentials(&given));
            assert!(!none.same_credentials(&given) && !given.same_credentials(&none));
        }
    }

    #[test]
    fn unknown_fields_are_refused_at_every_level() {
        for bad in [
            json!({ "devices": [] }),
            json!({ "cpu": { "cores": 2 } }),
            json!({ "disks": { "root": { "source": { "path": "/etc/shadow" } } } }),
            json!({ "nics": { "lan": { "bridge": "br0" } } }),
        ] {
            assert!(
                serde_json::from_value::<VmSpec>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_profile_is_an_unknown_field_of_the_placement() {
        let spec = json!({ "placement": { "profile": "arm64-linux-v1" } });
        let error = serde_json::from_value::<VmSpec>(spec).unwrap_err();
        assert!(
            error.to_string().starts_with("unknown field `profile`"),
            "{error}"
        );
    }

    #[test]
    fn image_references_are_names_or_digests() {
        let digest = format!("sha256:{}", Sha256::of(b"image"));
        assert!(matches!(digest.parse(), Ok(ImageRef::Digest(_))));
        assert!(matches!("debian-13".parse(), Ok(ImageRef::Name(_))));
        assert!("sha256:abc".parse::<ImageRef>().is_err());
        assert!("https://example.com/x".parse::<ImageRef>().is_err());
    }
}
