use std::net::SocketAddr;

use berth_caps::CapSet;
use berth_fleet_core::Capacity;
use berth_types::{Arch, GiB, MiB, Name, NodeId, UnixMillis};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{NoStatus, Resource, payload::json_payload};

pub type Node = Resource<NodeSpec, NodeStatus>;
pub type NodeSettingsObject = Resource<NodeSettings, NoStatus>;

/// What the fleet says about a node. Labels are in the metadata.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct NodeSpec {
    pub pool: Option<Name>,
    /// Never chosen unless a spec names the node.
    pub explicit_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeStatus {
    pub id: NodeId,
    pub home: bool,
    pub online: bool,
    pub arch: Arch,
    pub kernel: String,
    pub version: String,
    pub capacity: Capacity,
    pub free: Capacity,
    pub caps: CapSet,
    pub isolation: Isolation,
    /// How the answering node reaches this one, such as `direct` or `relay`.
    pub path: Option<String>,
    pub last_seen: Option<UnixMillis>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum Isolation {
    /// Every VM runs as the user that runs berth.
    User,
    /// Every VM has an account of its own.
    PerVmUid,
}

/// What a node decides about itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct NodeSettings {
    pub capacity: CapacityOverride,
    pub explicit_only: bool,
    /// Runs a relay on this node when set.
    pub relay: Option<RelayServerSpec>,
    /// Whether guests may talk to the API at all.
    pub guest_api: bool,
    pub quote_timeout_ms: u32,
}

impl Default for NodeSettings {
    fn default() -> Self {
        Self {
            capacity: CapacityOverride::default(),
            explicit_only: false,
            relay: None,
            guest_api: true,
            quote_timeout_ms: 800,
        }
    }
}

/// Offers less than the machine has. Absent fields are detected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct CapacityOverride {
    pub vcpus: Option<u32>,
    pub memory: Option<MiB>,
    pub disk: Option<GiB>,
}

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
    /// Per endpoint.
    pub bytes_per_second: Option<u32>,
}

impl Default for RelayLimits {
    fn default() -> Self {
        Self {
            max_connections: 1024,
            bytes_per_second: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Version {
    pub version: String,
    pub api: String,
}

json_payload!(Version);
