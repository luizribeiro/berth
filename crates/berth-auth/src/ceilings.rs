use std::collections::BTreeSet;

use berth_types::{GiB, MiB, Name, NetworkName};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::PrivilegeSet;

/// What a new VM may do itself. Only a creator that holds as much may give it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct DelegateSpec {
    pub privileges: PrivilegeSet,
    pub ceilings: Ceilings,
}

/// The most a grant allows. A sub-grant can only shrink it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Ceilings {
    pub max_vms: u32,
    pub total_vcpus: u32,
    pub total_memory: MiB,
    pub total_disk: GiB,
    pub vm_vcpus: u16,
    pub vm_memory: MiB,
    pub vm_disk: GiB,
    pub max_ttl_seconds: u64,
    /// Whether VMs without a time to live may be created.
    pub persistent: bool,
    pub images: BTreeSet<Name>,
    pub networks: BTreeSet<NetworkName>,
    pub storage: BTreeSet<Name>,
    /// How many ports of the host's loopback address each VM may use.
    pub host_forwards: u16,
    pub nodes: NodeCeiling,
    /// How many more generations of VMs may be created below the holder.
    pub max_depth: u8,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum NodeCeiling {
    /// Only the node that runs the holder.
    #[default]
    Host,
    Any,
    Named(BTreeSet<Name>),
}

impl Default for Ceilings {
    fn default() -> Self {
        Self::default_deny()
    }
}

impl Ceilings {
    pub fn default_deny() -> Self {
        Self {
            max_vms: 0,
            total_vcpus: 0,
            total_memory: MiB(0),
            total_disk: GiB(0),
            vm_vcpus: 0,
            vm_memory: MiB(0),
            vm_disk: GiB(0),
            max_ttl_seconds: 0,
            persistent: false,
            images: BTreeSet::new(),
            networks: BTreeSet::new(),
            storage: BTreeSet::new(),
            host_forwards: 0,
            nodes: NodeCeiling::Host,
            max_depth: 0,
        }
    }

    /// The greatest ceilings that are within both.
    pub fn meet(&self, _other: &Self) -> Self {
        todo!()
    }

    /// Whether every field is within `other`.
    pub fn le(&self, _other: &Self) -> bool {
        todo!()
    }
}
