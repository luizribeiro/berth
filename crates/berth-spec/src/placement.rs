use std::collections::BTreeSet;

use berth_caps::{CapKey, CapSet};
use berth_types::{Arch, Labels, Name};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct PlacementSpec {
    pub target: PlacementTarget,
    pub require: PlacementRequire,
    pub prefer: PlacementPrefer,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum PlacementTarget {
    #[default]
    Auto,
    Node(Name),
    /// Any node of this node pool.
    Pool(Name),
}

/// A node that misses any of these is never chosen.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct PlacementRequire {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arch: Option<Arch>,
    pub node_labels: Labels,
    pub not_on: BTreeSet<Name>,
    /// What the VM must have of its backend, such as `identity.vmgenid`. Berth knows what the rest of
    /// the spec needs. This is for what only the owner knows, such as a guest that is a domain
    /// controller or a licence that is bound to the SMBIOS UUID.
    #[schemars(with = "CapSet")]
    pub capabilities: BTreeSet<CapKey>,
}

/// Only changes the order of the nodes that qualify.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct PlacementPrefer {
    /// Prefer the node that runs this VM.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub near: Option<Name>,
    pub strategy: Strategy,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum Strategy {
    #[default]
    Balanced,
    Pack,
}
