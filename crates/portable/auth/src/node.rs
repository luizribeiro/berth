use std::collections::{BTreeMap, BTreeSet};

use berth_types::{Labels, Name, NodeId};

use crate::{NodeRef, ScopePath};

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

pub(crate) fn node_named<'a>(nodes: &'a Nodes, name: &Name) -> Option<&'a NodeFacts> {
    nodes.values().find(|node| node.name == *name)
}

/// Whether two paths mean the same place. A node can be written as its name or as its id.
pub(crate) fn same_place(nodes: &Nodes, a: &ScopePath, b: &ScopePath) -> bool {
    match (a, b) {
        (ScopePath::Node(NodeRef::Id(id)), ScopePath::Node(NodeRef::Name(name)))
        | (ScopePath::Node(NodeRef::Name(name)), ScopePath::Node(NodeRef::Id(id))) => {
            nodes.get(id).is_some_and(|node| node.name == *name)
        }
        _ => a == b,
    }
}
