use berth_types::{DeviceId, Incarnation, Name, NodeId, ParseError, TokenId, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{PrivilegeSet, Subject};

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
    /// A program on a node, such as the converger, over the local socket.
    Service {
        name: Name,
        node: NodeId,
    },
    LocalAdmin {
        node: NodeId,
        uid: u32,
        /// Set when the request only repeats what the node's root-owned manifest says.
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

/// A guest, known by the socket it speaks on and never by anything it says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkloadId {
    pub vm: VmId,
    pub incarnation: Incarnation,
    pub node: NodeId,
    pub project: Name,
    pub chain: OwnerChain,
}

/// Who wrote a grant, or created the first VM of a chain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Creator {
    Subject(Subject),
    LocalAdmin { node: NodeId, uid: u32 },
}

/// One VM of a chain, and the rights its parent has over it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OwnerLink {
    pub vm: VmId,
    pub node: NodeId,
    /// The grant under which the parent created this VM. `None` for the root.
    pub grant: Option<Name>,
    pub privileges: PrivilegeSet,
}

/// The VMs that led to this one: the root ancestor first, the VM itself last.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", try_from = "RawChain")]
pub struct OwnerChain {
    pub root: Creator,
    links: Vec<OwnerLink>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(rename = "OwnerChain")]
struct RawChain {
    root: Creator,
    links: Vec<OwnerLink>,
}

impl OwnerChain {
    pub const MAX_DEPTH: usize = 8;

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
        RawChain {
            root: self.root.clone(),
            links,
        }
        .try_into()
    }

    pub fn links(&self) -> &[OwnerLink] {
        &self.links
    }

    pub fn is_strict_ancestor(&self, vm: &VmId, node: &NodeId) -> bool {
        self.links[..self.links.len() - 1]
            .iter()
            .any(|link| link.vm == *vm && link.node == *node)
    }
}

impl TryFrom<RawChain> for OwnerChain {
    type Error = ParseError;

    fn try_from(RawChain { root, links }: RawChain) -> Result<Self, ParseError> {
        const KIND: &str = "OwnerChain";
        if links.is_empty() || links.len() > Self::MAX_DEPTH {
            return Err(ParseError::new(KIND, "must hold 1 to 8 VMs"));
        }
        let distinct: std::collections::BTreeSet<_> = links.iter().map(|link| link.vm).collect();
        if distinct.len() != links.len() {
            return Err(ParseError::new(KIND, "must not repeat a VM"));
        }
        Ok(Self { root, links })
    }
}

#[cfg(test)]
mod tests {
    use berth_types::UnixMillis;

    use super::*;

    const HERE: NodeId = NodeId::new([1; 16]);

    fn vm(n: u8) -> VmId {
        VmId::new(UnixMillis(u64::from(n)), [n; 10])
    }

    fn link(n: u8) -> OwnerLink {
        OwnerLink {
            vm: vm(n),
            node: HERE,
            grant: None,
            privileges: PrivilegeSet::new(),
        }
    }

    fn root() -> OwnerChain {
        let creator = Creator::LocalAdmin { node: HERE, uid: 0 };
        OwnerChain::new(creator, vm(0), HERE)
    }

    #[test]
    fn a_vm_is_not_its_own_ancestor() {
        let chain = root().child(link(1)).unwrap();
        assert!(chain.is_strict_ancestor(&vm(0), &HERE));
        assert!(!chain.is_strict_ancestor(&vm(0), &NodeId::new([2; 16])));
        assert!(!chain.is_strict_ancestor(&vm(1), &HERE));
        assert!(!chain.is_strict_ancestor(&vm(2), &HERE));
    }

    #[test]
    fn chains_are_bounded_and_acyclic() {
        assert!(root().child(link(0)).is_err());
        let full = (1..8).try_fold(root(), |chain, n| chain.child(link(n)));
        assert!(full.unwrap().child(link(9)).is_err());
        let mut json = serde_json::to_value(root()).unwrap();
        json["links"] = serde_json::json!([]);
        assert!(serde_json::from_value::<OwnerChain>(json).is_err());
    }
}
