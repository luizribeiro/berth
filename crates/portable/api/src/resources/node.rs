use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    str::FromStr,
};

use roost_auth::lenient;
use roost_caps::{CpuLabel, Offer};
use roost_fleet_core::{Capacity, Machine};
use roost_spec::{Issues, code, validate_defaults};
use roost_types::{
    AgentDefaults, Arch, BackupRoot, GiB, LogLevel, MAX_SHUTDOWN_SECONDS, MiB, Millis, Name,
    NoHardEnd, NodeId, Overcommit, Reach, SettingLimits, Sha256, StopDefaults, UnixMillis,
    VmDefaults,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    Applied, DeleteQuery, List, ListQuery, NoBody, NoPath, NoQuery, NoStatus, NodePath,
    ProjectQuery, PutQuery, PutRequest, Resource, Validate,
    declare::ops,
    payload::json_payload,
    validate::{RELAY, absolute, prefixed, url, validate},
};

pub type Node = Resource<NodeSpec, NodeStatus>;
pub type NodeSettingsObject = Resource<NodeSettings, NoStatus>;

ops! {
    collection: Node(NodeSpec, NodePath, ProjectQuery, PutRequest) in nodes
        [NODE_LIST, NODE_GET, NODE_PUT, NODE_DELETE],
    enrolled: true,
    target: Node, runs_on: Home, guests: Never;

    /// List nodes
    NODE_LIST: "node.list" Get "/v1/nodes"
        (NoPath, ListQuery, NoBody) -> List<Node>
        { requires: NodeRead, runs_on: Fanout }

    /// Show a node
    NODE_GET: "node.get" Get "/v1/nodes/{node}"
        (NodePath, ProjectQuery, NoBody) -> Node
        { requires: NodeRead, runs_on: Local }

    /// Change what the fleet says about a node
    NODE_PUT: "node.put" Put "/v1/nodes/{node}"
        (NodePath, PutQuery, PutRequest<NodeSpec>) -> Applied<Node>
        {
            requires: FleetModify,
            uses: [Outside(Handout)],
            shown_by: NODE_GET,
            manifest: "nodes",
        }

    /// Remove a node from the fleet
    NODE_DELETE: "node.delete" Delete "/v1/nodes/{node}"
        (NodePath, DeleteQuery, NoBody) -> NoBody
        { requires: FleetModify, success: 204, removes: Node }

    /// Show the settings of a node
    NODE_SETTINGS_GET: "node.settings.get" Get "/v1/nodes/{node}/settings"
        (NodePath, NoQuery, NoBody) -> NodeSettingsObject
        { requires: NodeRead, runs_on: Host }

    /// Replace the settings of a node
    NODE_SETTINGS_PUT: "node.settings.put" Put "/v1/nodes/{node}/settings"
        (NodePath, PutQuery, PutRequest<NodeSettings>) -> Applied<NodeSettingsObject>
        {
            requires: NodeModify,
            runs_on: Host,
            shown_by: NODE_SETTINGS_GET,
            manifest: "nodeSettings",
        }

    /// Begin to update or roll back a node running the Roost appliance
    NODE_SYSTEM: "node.system" Post "/v1/nodes/{node}/system"
        (NodePath, NoQuery, SystemAction) -> NoBody
        {
            requires: NodeModify,
            runs_on: Host,
            success: 204,
            not_in_manifest: "A person signs each system of a node, and says when the node restarts.",
        }
}

impl Validate for NodeSpec {}

/// What the fleet says about a node. Labels are in the metadata.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct NodeSpec {
    pub pools: BTreeSet<Name>,
    /// Never chosen unless a spec names the node.
    pub explicit_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeStatus {
    pub id: NodeId,
    pub home: bool,
    pub online: bool,
    /// Host architecture in the fleet roster. Each offer gives a guest architecture.
    pub arch: Arch,
    #[serde(
        default,
        deserialize_with = "lenient::or_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub host_os: Option<String>,
    pub kernel: String,
    pub version: String,
    /// What the VMs together may have. Those that are there keep what they have, also if it is more.
    pub capacity: Capacity,
    pub free: Capacity,
    /// What the node has itself. Nothing, as long as the node has not said it.
    #[serde(default)]
    pub machine: Option<Machine>,
    /// What is known of the processor. Nothing, as long as the node has not answered.
    pub cpu: Option<CpuLabel>,
    /// Whether the node is itself a virtual machine. Only x86 processors say it.
    pub virtual_machine: Option<bool>,
    /// What VMs can have there, for each backend that the answering node can read, and why not more.
    /// None, as long as the node has not said it.
    #[serde(default, deserialize_with = "lenient::items")]
    pub offers: Vec<Offer>,
    pub isolation: Isolation,
    /// What the `reach` of a network interface can be here. The node keeps a guest from the rest.
    #[serde(deserialize_with = "lenient::items")]
    pub guest_reach: BTreeSet<Reach>,
    /// The node follows an older policy, because it cannot read the newest change.
    pub outdated: bool,
    /// Only from the node itself.
    pub host_config: Option<HostConfigView>,
    /// Only on nodes that run the Roost appliance.
    pub os: Option<OsStatus>,
    /// Why the rest may be old or missing, such as that the node did not answer, or that the answering
    /// one cannot read what it says or offers.
    pub problem: Option<String>,
    /// Why the relay of this node does not work, if its settings ask for one. Only from the node
    /// itself.
    pub relay_problem: Option<String>,
    /// How the answering node reaches this one, such as `direct` or `relay`.
    pub path: Option<String>,
    pub last_seen: Option<UnixMillis>,
}

roost_types::keyed_enum!(Isolation {
    /// Every VM runs as the user that runs roost.
    User => "user",
    /// Every VM has an account of its own.
    PerVmUid => "perVmUid",
    Unknown => "unknown",
} else Unknown);

/// What the node's own configuration file says. It bounds what the API can do, so the API can only
/// show it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HostConfigView {
    pub name: Option<Name>,
    #[schemars(with = "Option<String>")]
    pub listen: Option<SocketAddr>,
    pub storage_roots: Vec<String>,
    /// Where the node keeps backups.
    #[serde(default, deserialize_with = "roost_auth::lenient::entries")]
    pub backup_roots: BTreeMap<Name, BackupRoot>,
    /// Unix user ids.
    pub local_admins: BTreeSet<u32>,
    pub manifest: Option<String>,
    /// For every VM on this node, whatever the fleet allows.
    #[serde(default, deserialize_with = "crate::lenient::spec")]
    pub limits: SettingLimits,
    /// What roostd writes to its log. `info` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<LogLevel>,
    pub fleet_admins: BTreeSet<Name>,
    pub join_token_file: Option<String>,
    #[schemars(with = "BTreeMap<String, Vec<String>>")]
    pub host_hints: BTreeMap<String, Vec<IpAddr>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OsStatus {
    pub image_version: String,
    pub boot_id: String,
    pub verity: Verity,
    pub root_read_only: bool,
    /// Started for the first time. Unless it gets well, the other version runs again.
    #[serde(default)]
    pub trial: bool,
    /// What a rollback would start.
    #[serde(default)]
    pub other_version: Option<String>,
    /// What became of the last update or rollback.
    #[serde(default)]
    pub last_change: Option<SystemChange>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SystemChange {
    pub at: UnixMillis,
    /// Whether the node runs what was asked for. Absent as long as that is open.
    pub succeeded: Option<bool>,
    pub message: String,
}

/// Restarts the node, and with it every VM that runs there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum SystemAction {
    /// Installs a system beside the one that runs, and starts it.
    Update {
        /// An image that this node or another one has.
        image: Name,
        sha256: Sha256,
        /// What an authority of the fleet signed about it. The node checks that itself, whoever
        /// asks.
        release: String,
    },
    /// Starts the system that ran before.
    Rollback {},
}

roost_types::keyed_enum!(
    /// What the kernel says about the signature over the system partition.
    Verity {
        Ok => "ok",
        Corrupt => "corrupt",
        Absent => "absent",
        Unknown => "unknown",
    } else Unknown
);

/// With less, roost itself has no room beside its VMs.
const LEAST_HOST_RESERVE: MiB = MiB(128);

validate! {
    NodeSettings: |settings, issues| {
        let capacity = &settings.capacity;
        for (path, times, most) in [
            ("capacity.cpuOvercommit", capacity.cpu_overcommit, Overcommit::MAX_CPU),
            ("capacity.memoryOvercommit", capacity.memory_overcommit, Overcommit::MAX_MEMORY),
        ] {
            if times.is_some_and(|times| times > most) {
                issues.add(path, code::OUT_OF_RANGE, format!("must be at most {most}"));
            }
        }
        if capacity.host_reserve_mib.is_some_and(|reserve| reserve < LEAST_HOST_RESERVE) {
            let message = format!("must be at least {LEAST_HOST_RESERVE}");
            issues.add("capacity.hostReserveMib", code::OUT_OF_RANGE, message);
        }
        if (settings.shutdown_timeout_seconds).is_some_and(|limit| limit > MAX_SHUTDOWN_SECONDS) {
            let message = format!("must be at most {MAX_SHUTDOWN_SECONDS}");
            issues.add("shutdownTimeoutSeconds", code::OUT_OF_RANGE, message);
        }
        if let Some(PortRange { first, last }) = settings.forward_ports {
            if first < 1024 {
                issues.add("forwardPorts.first", code::OUT_OF_RANGE, "must be at least 1024");
            }
            if last < first {
                let message = format!("must be at least {first}, the first one");
                issues.add("forwardPorts.last", code::OUT_OF_RANGE, message);
            }
        }
        if settings.images.max_size_gib == Some(GiB(0)) {
            issues.add("images.maxSizeGib", code::OUT_OF_RANGE, "must be at least 1");
        }
        // A new VM needs an image for a moment before anything shows that it does.
        if settings.images.keep_unused_hours == Some(0) {
            issues.add("images.keepUnusedHours", code::OUT_OF_RANGE, "must be at least 1");
        }
        for (index, name) in settings.images.private_hosts.iter().enumerate() {
            host(issues, &format!("images.privateHosts.{index}"), name);
        }
        if let Some(relay) = &settings.relay {
            url(issues, "relay.url", &relay.url, RELAY);
            if let RelayTls::Files { cert, key } = &relay.tls {
                absolute(issues, "relay.tls.files.cert", cert);
                absolute(issues, "relay.tls.files.key", key);
            }
            let limits = relay.limits;
            for (path, limit) in [
                ("relay.limits.maxConnections", limits.max_connections),
                ("relay.limits.connectionsPerEndpoint", limits.connections_per_endpoint),
                ("relay.limits.bytesPerSecond", limits.bytes_per_second),
            ] {
                if limit == 0 {
                    issues.add(path, code::OUT_OF_RANGE, "must be at least 1");
                }
            }
        }
        // What decides about rights, or about which node takes a VM, is settled before the VM has a
        // node. The pattern names every field, so that nobody adds such a one here by accident.
        let VmDefaults {
            agent: AgentDefaults { install: _ },
            stop: StopDefaults { graceful_timeout_seconds: _ },
            persistent,
            idle_timeout_seconds,
            keep_stopped_seconds,
            delete_after_seconds: NoHardEnd,
        } = settings.defaults;
        for (path, is_set) in [
            ("defaults.persistent", persistent.is_some()),
            ("defaults.idleTimeoutSeconds", idle_timeout_seconds.is_some()),
            ("defaults.keepStoppedSeconds", keep_stopped_seconds.is_some()),
        ] {
            if is_set {
                let message = "how long a VM lives must not depend on where it was placed, so only a \
                               project and the fleet can have a default for this; the configuration \
                               of a node can limit it";
                issues.add(path, code::INVALID, message);
            }
        }
        prefixed(issues, "defaults", validate_defaults(&settings.defaults));
    }
}

/// Only what a URL says after it was read, or nobody would notice that the name never matches.
fn host(issues: &mut Issues, path: &str, host: &str) {
    let is_v4 = || host.parse::<Ipv4Addr>().is_ok();
    // Rust writes the last part of some of them with dots, and a URL never does.
    let is_v6 =
        || !host.contains('.') && (host.parse::<Ipv6Addr>()).is_ok_and(|ip| ip.to_string() == host);
    // Whatever ends like this is a number for a URL, which writes `10.5` as `10.0.0.5`.
    let last = host.trim_end_matches('.').rsplit('.').next();
    let last = last.unwrap_or_default();
    let is_number = last.bytes().all(|b| b.is_ascii_digit())
        || (last.strip_prefix("0x"))
            .is_some_and(|digits| digits.bytes().all(|b| b.is_ascii_hexdigit()));
    let is_name = !is_number
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_'));
    if !is_name && !is_v4() && !is_v6() {
        let message = "must be a host as in a URL, in lower case and without a port or brackets";
        issues.add(path, code::INVALID, message);
    }
}

/// What a node decides about itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct NodeSettings {
    pub capacity: CapacityOverride,
    /// Runs a relay on this node when set.
    pub relay: Option<RelayServerSpec>,
    /// Whether guests may talk to the API at all.
    pub guest_api: bool,
    /// How long the VMs together may take to shut down when the node does, whatever each may take
    /// otherwise. At most 1500, and 600 when absent. Only for a node that runs as a system service.
    pub shutdown_timeout_seconds: Option<u32>,
    /// Where a host port comes from that a forward does not name. 30000 to 32767 when absent. A VM
    /// keeps a port that it has.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forward_ports: Option<PortRange>,
    pub images: ImageSettings,
    /// For new VMs on this node, before those of the fleet and after those of the project. How long a
    /// VM lives must not depend on where it was placed, so `persistent`, `idleTimeoutSeconds` and
    /// `keepStoppedSeconds` are refused here.
    #[serde(skip_serializing_if = "VmDefaults::is_empty")]
    pub defaults: VmDefaults,
}

impl Default for NodeSettings {
    fn default() -> Self {
        Self {
            capacity: CapacityOverride::default(),
            relay: None,
            guest_api: true,
            shutdown_timeout_seconds: None,
            forward_ports: None,
            images: ImageSettings::default(),
            defaults: VmDefaults::default(),
        }
    }
}

/// How the node treats images.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct ImageSettings {
    /// The most that an image may take on disk here, in GiB. 64 when absent. An image that is here
    /// already stays.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub max_size_gib: Option<GiB>,
    /// How long the content of an image stays after its last use once it has no name any more, at
    /// least 1 and 24 when absent. The node looks once an hour.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub keep_unused_hours: Option<u32>,
    /// Hosts in the networks of this node that it loads images from, whoever adds the image. From
    /// others, only somebody with `storage.modify` can load them. Each is a name or an address as it
    /// stands in the URL, without a port. Whoever may add images can make the node ask these hosts for
    /// any path on any port, so name none that does something when it is asked.
    pub private_hosts: BTreeSet<String>,
}

impl ImageSettings {
    pub fn max_size(&self) -> GiB {
        self.max_size_gib.unwrap_or(GiB(64))
    }

    pub fn keep_unused(&self) -> Millis {
        let hours = self.keep_unused_hours.unwrap_or(24);
        Millis(u64::from(hours) * 3_600_000)
    }
}

/// Every port from the first to the last one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PortRange {
    /// At least 1024.
    #[schemars(range(min = 1024))]
    pub first: u16,
    pub last: u16,
}

impl PortRange {
    /// For forwards that name no host port, unless somebody says otherwise.
    pub const FORWARDS: Self = Self {
        first: 30_000,
        last: 32_767,
    };
}

impl fmt::Display for PortRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.first, self.last)
    }
}

impl FromStr for PortRange {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let ports = text.split_once('-').and_then(|(first, last)| {
            let (first, last) = (first.parse().ok()?, last.parse().ok()?);
            Some(Self { first, last })
        });
        ports.ok_or("expected two ports, such as 30000-32767")
    }
}

/// What the VMs on the node may have together. A change stops no VM: those that are there keep what
/// they have, and new ones wait until there is room.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct CapacityOverride {
    /// Less than what `cpuOvercommit` gives. That is all when absent.
    pub vcpus: Option<u32>,
    /// How many vCPUs there are for each CPU thread of the node: 1 to 16, with at most two decimals,
    /// and 4 when absent. With more than 1 the VMs share the CPUs when all of them are busy. A single
    /// VM never gets more vCPUs than the node has threads.
    #[schemars(range(max = 16))]
    pub cpu_overcommit: Option<Overcommit>,
    /// Less than what `memoryOvercommit` gives. That is all when absent.
    pub memory: Option<MiB>,
    /// How much memory the VMs may have for each MiB that the node has for them: 1 to 2, with at most
    /// two decimals, and 1 when absent. With more than 1, a VM can lose its power at any moment: when
    /// all of them together use more than there is, they can stand still for minutes until the kernel
    /// kills one. A single VM never gets more than the node has for VMs.
    #[schemars(range(max = 2))]
    pub memory_overcommit: Option<Overcommit>,
    /// The memory that the node keeps for itself, in MiB and at least 128. When absent, that is a
    /// sixteenth of what it has, but not less than 256 and not more than 4096. VMs that were promised
    /// more than the rest keep it, but it is they who run out of memory then, as with
    /// `memoryOvercommit`.
    pub host_reserve_mib: Option<MiB>,
    /// Less than the size of the storage pool `default`. That is all when absent.
    pub disk: Option<GiB>,
}

#[doc(alias = "fleet.relay")]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RelayServerSpec {
    #[schemars(with = "String")]
    pub bind: SocketAddr,
    /// The URL clients use; a hello must be signed for exactly this one.
    pub url: String,
    #[serde(default)]
    pub tls: RelayTls,
    #[serde(default)]
    pub limits: RelayLimits,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum RelayTls {
    /// Plain HTTP, for a reverse proxy or a test network.
    #[default]
    None,
    Files {
        cert: String,
        key: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct RelayLimits {
    pub max_connections: u32,
    pub connections_per_endpoint: u32,
    /// Per endpoint.
    pub bytes_per_second: u32,
}

impl Default for RelayLimits {
    fn default() -> Self {
        Self {
            max_connections: 1024,
            connections_per_endpoint: 64,
            bytes_per_second: 32 << 20,
        }
    }
}

json_payload!(nothing to check: SystemAction);
