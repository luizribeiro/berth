use std::collections::{BTreeMap, BTreeSet};

use berth_types::{Labels, Name, NodeId};

/// What the roster says about a node. A node cannot change any of this itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeFacts {
    pub id: NodeId,
    pub name: Name,
    pub labels: Labels,
    pub pools: BTreeSet<Name>,
    /// Never chosen unless a spec names the node.
    pub explicit_only: bool,
}

pub type Nodes = BTreeMap<NodeId, NodeFacts>;
