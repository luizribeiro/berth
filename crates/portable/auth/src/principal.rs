use std::collections::BTreeSet;

use berth_types::{
    DeviceId, Incarnation, Manager, Name, NodeId, ParseError, TokenId, UniqueName, VmId,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Policy, PolicyKind, PrivilegeSet};

/// Who is asking. Always built by the node that decides, from its own roster and its own sockets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Principal {
    User {
        user: Name,
        via: UserVia,
    },
    Token {
        id: TokenId,
        name: Name,
        owner: Name,
    },
    /// A program on a node, such as the converger, over that node's own socket.
    Service {
        name: Name,
        node: NodeId,
    },
    /// Root, or whoever runs roostd, on a node.
    LocalAdmin {
        node: NodeId,
        uid: u32,
        /// The root-owned manifest that the change was found in.
        manifest: Option<Name>,
    },
    Workload(WorkloadId),
    Node {
        node: NodeId,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum UserVia {
    Device(DeviceId),
    LocalSocket { node: NodeId, uid: u32 },
}

impl Principal {
    /// Who answers for what the principal creates. None for guests, whose own creator does, and
    /// for nodes, which create nothing.
    pub fn creator(&self, policy: &Policy) -> Option<Creator> {
        match self {
            Self::User { user, .. } => policy.unique(PolicyKind::User, user).map(Creator::User),
            Self::Token { name, .. } => policy.unique(PolicyKind::Token, name).map(Creator::Token),
            Self::Service { name, node } => Some(Creator::Service {
                name: name.clone(),
                node: *node,
            }),
            Self::LocalAdmin { node, uid, .. } => Some(Creator::LocalAdmin {
                node: *node,
                uid: *uid,
            }),
            Self::Workload(_) | Self::Node { .. } => None,
        }
    }

    /// The service that asks and its node, also when it acts as root for what the manifest says.
    pub(crate) fn service(&self) -> Option<(&Name, NodeId)> {
        match self {
            Self::Service { name, node } => Some((name, *node)),
            Self::LocalAdmin { manifest, node, .. } => Some((manifest.as_ref()?, *node)),
            _ => None,
        }
    }

    /// Root of a node, as far as it acts for what the node's manifest says.
    pub fn manifest(&self) -> Option<Manager> {
        match self {
            Self::LocalAdmin { manifest, node, .. } => Some(Manager::on(manifest.clone()?, *node)),
            _ => None,
        }
    }

    /// The node on whose own socket somebody asks.
    pub(crate) fn node(&self) -> Option<NodeId> {
        match self {
            Self::Service { node, .. }
            | Self::LocalAdmin { node, .. }
            | Self::User {
                via: UserVia::LocalSocket { node, .. },
                ..
            } => Some(*node),
            Self::User { .. } | Self::Token { .. } | Self::Workload(_) | Self::Node { .. } => None,
        }
    }
}

/// A guest, known by the socket it speaks on and never by anything it says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkloadId {
    pub vm: VmId,
    pub incarnation: Incarnation,
    pub node: NodeId,
    pub project: UniqueName,
    pub chain: OwnerChain,
}

impl WorkloadId {
    /// Whether the chain ends in this very VM on this node.
    pub fn is_consistent(&self) -> bool {
        self.chain.this().is(&self.vm, &self.node)
    }
}

/// Whoever is answerable for a VM or a grant. Outlives the credential that was used.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Creator {
    User(UniqueName),
    Token(UniqueName),
    /// The node on which it asked. It stays, wherever the VM goes.
    Service {
        name: Name,
        node: NodeId,
    },
    /// The same: the node on which somebody was root.
    LocalAdmin {
        node: NodeId,
        uid: u32,
    },
}

/// One VM in a chain, and the terms under which its parent created it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OwnerLink {
    pub vm: VmId,
    /// The node that has the VM when the chain is signed. A node that takes a VM over puts itself
    /// here.
    pub node: NodeId,
    /// The policy grant that allowed the creation. None for the root VM.
    pub grant: Option<UniqueName>,
    /// What the parent may do with this VM while the grant lives. Empty for the root VM.
    pub privileges: PrivilegeSet,
}

impl OwnerLink {
    pub fn is(&self, vm: &VmId, node: &NodeId) -> bool {
        self.vm == *vm && self.node == *node
    }
}

/// How a VM came to be: the root VM's creator, then every VM from the root to the VM itself.
///
/// A VM without a workload ancestor has exactly one link.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawChain", rename_all = "camelCase")]
pub struct OwnerChain {
    pub root: Creator,
    links: Vec<OwnerLink>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct RawChain {
    root: Creator,
    links: Vec<OwnerLink>,
}

impl OwnerChain {
    pub const MAX_DEPTH: usize = 8;
    const KIND: &str = "OwnerChain";

    /// The chain of a VM that no workload created.
    pub fn new(root: Creator, vm: VmId, node: NodeId) -> Self {
        Self {
            root,
            links: vec![OwnerLink {
                vm,
                node,
                grant: None,
                privileges: PrivilegeSet::new(),
            }],
        }
    }

    pub fn child(&self, link: OwnerLink) -> Result<Self, ParseError> {
        let mut links = self.links.clone();
        links.push(link);
        Self::checked(self.root.clone(), links)
    }

    /// The root VM first, the VM itself last.
    pub fn links(&self) -> &[OwnerLink] {
        &self.links
    }

    /// The link of the VM that the chain belongs to.
    pub fn this(&self) -> &OwnerLink {
        &self.links[self.links.len() - 1]
    }

    /// Whether a workload created the VM.
    pub fn is_child(&self) -> bool {
        self.links.len() > 1
    }

    pub fn is_strict_ancestor(&self, vm: &VmId, node: &NodeId) -> bool {
        self.split_below(vm, node).is_some()
    }

    /// The links down to and including a strict ancestor, and those below it.
    pub fn split_below(&self, vm: &VmId, node: &NodeId) -> Option<(&[OwnerLink], &[OwnerLink])> {
        let at = self.links.iter().position(|link| link.is(vm, node))?;
        let (upper, lower) = self.links.split_at(at + 1);
        (!lower.is_empty()).then_some((upper, lower))
    }

    fn checked(root: Creator, links: Vec<OwnerLink>) -> Result<Self, ParseError> {
        let [first, rest @ ..] = links.as_slice() else {
            return Err(ParseError::new(Self::KIND, "must hold at least one VM"));
        };
        if links.len() > Self::MAX_DEPTH {
            return Err(ParseError::new(Self::KIND, "must hold at most 8 VMs"));
        }
        if first.grant.is_some() || !first.privileges.is_empty() {
            return Err(ParseError::new(Self::KIND, "the root VM has no grant"));
        }
        if rest.iter().any(|link| link.grant.is_none()) {
            return Err(ParseError::new(
                Self::KIND,
                "a child VM must name its grant",
            ));
        }
        let distinct: BTreeSet<_> = links.iter().map(|link| link.vm).collect();
        if distinct.len() != links.len() {
            return Err(ParseError::new(Self::KIND, "must not repeat a VM"));
        }
        Ok(Self { root, links })
    }
}

impl TryFrom<RawChain> for OwnerChain {
    type Error = ParseError;

    fn try_from(raw: RawChain) -> Result<Self, ParseError> {
        Self::checked(raw.root, raw.links)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{chain, link, node, vm};

    #[test]
    fn a_vm_is_not_its_own_ancestor() {
        let chain = chain(&[(1, 1), (2, 1), (3, 2)]);
        let (upper, lower) = chain.split_below(&vm(1), &node(1)).unwrap();
        assert_eq!((upper.len(), lower.len()), (1, 2));
        assert_eq!(lower[0].vm, vm(2));
        assert!(!chain.is_strict_ancestor(&vm(3), &node(2)));
        assert!(!chain.is_strict_ancestor(&vm(4), &node(1)));
    }

    #[test]
    fn a_vm_id_on_another_node_is_another_vm() {
        let chain = chain(&[(1, 1), (2, 1)]);
        assert!(!chain.is_strict_ancestor(&vm(1), &node(2)));
    }

    #[test]
    fn chains_are_bounded_and_acyclic() {
        let full = chain(&[
            (0, 1),
            (1, 1),
            (2, 1),
            (3, 1),
            (4, 1),
            (5, 1),
            (6, 1),
            (7, 1),
        ]);
        let extend = |chain: &OwnerChain, n| chain.child(link(n, 1));
        assert!(extend(&full, 9).is_err());
        assert!(extend(&chain(&[(1, 1), (2, 1)]), 1).is_err());
    }

    #[test]
    fn malformed_chains_are_not_read() {
        let json = serde_json::to_value(chain(&[(1, 1), (2, 1)])).unwrap();
        assert!(serde_json::from_value::<OwnerChain>(json.clone()).is_ok());

        let mut empty = json.clone();
        empty["links"] = serde_json::json!([]);
        assert!(serde_json::from_value::<OwnerChain>(empty).is_err());

        let mut root_with_grant = json.clone();
        root_with_grant["links"][0]["grant"] = json["links"][1]["grant"].clone();
        assert!(serde_json::from_value::<OwnerChain>(root_with_grant).is_err());

        let mut child_without_grant = json;
        child_without_grant["links"][1]["grant"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<OwnerChain>(child_without_grant).is_err());
    }
}
