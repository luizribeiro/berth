use std::collections::BTreeSet;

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
    pub arch: Option<Arch>,
    pub node_labels: Labels,
    pub not_on: BTreeSet<Name>,
}

/// Only changes the order of the nodes that qualify.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct PlacementPrefer {
    /// Prefer the node that runs this VM.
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
