//! Settings that count for more than one VM, and where the value of a VM came from.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{GiB, MiB};

/// The least memory that a VM can have.
pub const MIN_MEMORY: MiB = MiB(128);

/// The guest reports every 30 seconds, and a connection that is open and quiet may show a sign of life
/// only every 90. So a shorter timeout could stop a VM that somebody uses.
pub const MIN_IDLE_TIMEOUT_SECONDS: u64 = 5 * 60;

/// The longest that a guest may take to shut down, whoever asks for it and in whatever way.
pub const MAX_GRACEFUL_SECONDS: u32 = 60 * 60;

/// How long the VMs may take to shut down when their host does, unless the host says otherwise.
pub const SHUTDOWN_SECONDS: u32 = 10 * 60;
/// systemd turns a machine off half an hour after somebody asked for it, whatever still runs. Until
/// then the VMs that take longer have to be off, and the disks of the host unmounted.
pub const MAX_SHUTDOWN_SECONDS: u32 = 25 * 60;

crate::keyed_enum!(
    /// What somebody said for more VMs than one fills in what nobody said for this one. The first
    /// that has a value decides, in the order of the variants.
    SettingOrigin {
        Project => "project",
        Node => "node",
        Fleet => "fleet",
        BuiltIn => "builtIn",
        /// Nothing says a value, and there has to be one: it is as much as whoever is in `cutBy`
        /// allows.
        Limit => "limit",
        Unknown => "unknown",
    } else Unknown
);

crate::keyed_enum!(
    /// What made a default smaller than it is for others.
    CutBy {
        /// The grant of the guest that asked.
        Grant => "grant",
        /// The limits that the fleet has for the project.
        Project => "project",
        /// The file of the node, which only its root can change.
        Node => "node",
        Fleet => "fleet",
        Unknown => "unknown",
    } else Unknown
);

impl From<SettingOrigin> for CutBy {
    fn from(level: SettingOrigin) -> Self {
        match level {
            SettingOrigin::Project => Self::Project,
            SettingOrigin::Node => Self::Node,
            SettingOrigin::Fleet => Self::Fleet,
            SettingOrigin::BuiltIn | SettingOrigin::Limit | SettingOrigin::Unknown => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct FieldOrigin {
    pub from: SettingOrigin,
    /// Who allows no more than the value that is there now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut_by: Option<CutBy>,
}

impl From<SettingOrigin> for FieldOrigin {
    fn from(from: SettingOrigin) -> Self {
        Self { from, cut_by: None }
    }
}

/// By the path of a field in the spec of a VM. What the VM itself said is not listed.
pub type Origins = BTreeMap<String, FieldOrigin>;

/// What new VMs get when they do not say it themselves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct VmDefaults {
    #[serde(skip_serializing_if = "AgentDefaults::is_empty")]
    pub agent: AgentDefaults,
    #[serde(skip_serializing_if = "StopDefaults::is_empty")]
    pub stop: StopDefaults,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct AgentDefaults {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<AgentInstall>,
}

impl AgentDefaults {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct StopDefaults {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graceful_timeout_seconds: Option<u32>,
}

impl StopDefaults {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

impl VmDefaults {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

crate::keyed_enum!(
    /// How sure one can be of what a backup holds. Part of every backup.
    HowTaken {
        /// The guest had shut down.
        Stopped => "stopped",
        /// The guest was cut off, so its disks are as after a power failure.
        PowerCut => "powerCut",
        /// A later version of roost has another way.
        Unknown => "unknown",
    } else Unknown
);

/// A directory of a node in which it keeps backups. Whoever owns the machine says how much of it they
/// may take, and for how long nobody deletes one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BackupRoot {
    pub path: String,
    /// How much all backups in it may take together. When it is full, there are no new ones, and
    /// nothing is deleted for them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_gib: Option<GiB>,
    /// How much the backups of one VM may take: this many times the size of its disks. So no guest
    /// takes the room of the others.
    #[serde(default = "BackupRoot::per_vm")]
    pub per_vm: u32,
    /// Nobody can delete a younger backup over the API.
    #[serde(default = "BackupRoot::min_age_days")]
    pub min_age_days: u32,
}

impl BackupRoot {
    pub fn new(path: String) -> Self {
        Self {
            path,
            size_gib: None,
            per_vm: Self::per_vm(),
            min_age_days: Self::min_age_days(),
        }
    }

    const fn per_vm() -> u32 {
        3
    }

    const fn min_age_days() -> u32 {
        14
    }
}

/// What nobody may go beyond, administrators included. What is absent has no limit.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct SettingLimits {
    #[serde(skip_serializing_if = "AgentLimits::is_empty")]
    pub agent: AgentLimits,
    #[serde(skip_serializing_if = "VmLimits::is_empty")]
    pub vm: VmLimits,
    /// The most that all VMs of one project may have together on each node.
    #[serde(skip_serializing_if = "PerNodeLimits::is_empty")]
    pub per_node: PerNodeLimits,
}

/// What new VMs may have about the guest agent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct AgentLimits {
    /// The values of `agent.install` that are allowed. A VM that exists keeps its agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(length(min = 1)))]
    pub install: Option<BTreeSet<AgentInstall>>,
}

impl AgentLimits {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// The most that one VM may have.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct VmLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(range(min = 1)))]
    pub vcpus: Option<u16>,
    /// A VM that says nothing has 100, and less if this is less.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(range(min = 1)))]
    pub cpu_weight: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(range(min = MIN_MEMORY.0)))]
    pub memory_mib: Option<MiB>,
    /// For all disks of the VM together, volumes included.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(range(min = 1)))]
    pub disk_gib: Option<GiB>,
    /// Counted from when the VM is made. With this, every new VM needs an end.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(range(min = 1)))]
    pub ttl_seconds: Option<u64>,
    /// With `false`, no new VM stays, and one that says nothing about it is ephemeral. Nothing else
    /// is allowed here, because `true` would limit nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(extend("enum" = [false, null])))]
    pub persistent: Option<bool>,
    /// How long nobody may use an ephemeral VM before it is stopped. A new one that would lack this
    /// timer gets it from here, and so it is with the two others.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(range(min = MIN_IDLE_TIMEOUT_SECONDS)))]
    pub idle_timeout_seconds: Option<u64>,
    /// How long an ephemeral VM is kept after it has been stopped. With 0, stopping it deletes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_stopped_seconds: Option<u64>,
    /// When an ephemeral VM is deleted, used or not, counted from when it is made.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(range(min = 1)))]
    pub delete_after_seconds: Option<u64>,
}

/// The most that all VMs of one project may have together on one node. Every VM that exists there
/// counts, also one that is off. A node counts only its own VMs, so on two nodes a project can have
/// twice as much.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct PerNodeLimits {
    /// How many VMs.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(range(min = 1)))]
    pub vms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(range(min = 1)))]
    pub vcpus: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(range(min = MIN_MEMORY.0)))]
    pub memory_mib: Option<MiB>,
    /// For all disks of these VMs, volumes included. A volume that no VM uses does not count.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(range(min = 1)))]
    pub disk_gib: Option<GiB>,
}

impl SettingLimits {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

impl VmLimits {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

impl PerNodeLimits {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// What a VM gets beside others of busy CPUs unless somebody says otherwise. It has more or less only
/// if another VM has another weight.
pub const USUAL_CPU_WEIGHT: u16 = 100;

crate::keyed_enum!(
    /// Whether roost puts its agent into a new guest.
    AgentInstall {
        /// It does nothing about it. An image may have the agent all the same.
        Off => "off",
        /// When the guest boots first, if the guest can take it.
        On => "on",
    }
);

crate::keyed_enum!(
    /// The least that a message has to be about to be written to a log.
    LogLevel {
        Error => "error",
        Warn => "warn",
        Info => "info",
        Debug => "debug",
        Trace => "trace",
    }
);

crate::keyed_enum!(
    /// What happens to a VM when its lifetime is over.
    OnExpire {
        /// It stops and keeps its disks.
        Stop => "stop",
        /// It is deleted, with the disks that were made for it.
        Delete => "delete",
    }
);

crate::keyed_enum!(
    /// What a guest reaches over a network of its host. Each value includes the ones before it.
    Reach {
        /// Public addresses, and the resolver of the host.
        Internet => "internet",
        /// The network that the host is in, and private ones behind its router.
        Lan => "lan",
        /// Whatever the host reaches, and its own services unless they only listen on loopback.
        All => "all",
    }
);

/// The least, so that nobody gets further because something was left out.
impl Default for Reach {
    fn default() -> Self {
        Self::Internet
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_origin_from_a_newer_version_is_unknown() {
        let read = |text: &str| serde_json::from_str::<FieldOrigin>(text).unwrap();
        assert_eq!(
            read(r#"{"from":"pool","cutBy":"region","since":3}"#),
            FieldOrigin {
                from: SettingOrigin::Unknown,
                cut_by: Some(CutBy::Unknown),
            }
        );
        let known = FieldOrigin::from(SettingOrigin::BuiltIn);
        let text = serde_json::to_string(&known).unwrap();
        assert_eq!(text, r#"{"from":"builtIn"}"#);
        assert_eq!(read(&text), known);
    }

    #[test]
    fn a_setting_that_nobody_made_is_not_sent() {
        assert_eq!(serde_json::to_string(&VmDefaults::default()).unwrap(), "{}");
        let text = r#"{"agent":{"install":"off"},"stop":{"gracefulTimeoutSeconds":600}}"#;
        let set: VmDefaults = serde_json::from_str(text).unwrap();
        assert_eq!(set.stop.graceful_timeout_seconds, Some(600));
        assert_eq!(set.agent.install, Some(AgentInstall::Off));
        assert_eq!(serde_json::to_string(&set).unwrap(), text);

        assert_eq!(
            serde_json::to_string(&SettingLimits::default()).unwrap(),
            "{}"
        );
        let text = r#"{"vm":{"vcpus":4,"cpuWeight":200,"memoryMib":8192,"diskGib":100,"ttlSeconds":86400},"perNode":{"vms":9,"vcpus":16,"memoryMib":32768,"diskGib":500}}"#;
        let set: SettingLimits = serde_json::from_str(text).unwrap();
        assert_eq!(serde_json::to_string(&set).unwrap(), text);
    }

    #[test]
    fn a_caller_cannot_invent_a_setting() {
        assert!(serde_json::from_str::<VmDefaults>(r#"{"stop":{"cause":"x"}}"#).is_err());
        assert!(serde_json::from_str::<VmDefaults>(r#"{"agent":{"user":"x"}}"#).is_err());
        assert!(serde_json::from_str::<VmDefaults>(r#"{"screen":{}}"#).is_err());
        assert!(serde_json::from_str::<OnExpire>(r#""archive""#).is_err());
        assert!(serde_json::from_str::<SettingLimits>(r#"{"vm":{"gpus":1}}"#).is_err());
    }
}
