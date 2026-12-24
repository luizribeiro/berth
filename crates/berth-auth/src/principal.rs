use berth_types::{DeviceId, Incarnation, Name, NodeId, ParseError, TokenId, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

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
        home: bool,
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

/// The VMs that led to this one: the root ancestor first, the VM itself last.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "Vec<VmId>")]
pub struct OwnerChain(Vec<VmId>);

impl OwnerChain {
    pub const MAX_DEPTH: usize = 8;

    pub fn root(vm: VmId) -> Self {
        Self(vec![vm])
    }

    pub fn child(&self, vm: VmId) -> Result<Self, ParseError> {
        let mut chain = self.0.clone();
        chain.push(vm);
        Self::try_from(chain)
    }

    pub fn vms(&self) -> &[VmId] {
        &self.0
    }

    pub fn is_strict_ancestor(&self, ancestor: &VmId) -> bool {
        self.0[..self.0.len() - 1].contains(ancestor)
    }
}

impl TryFrom<Vec<VmId>> for OwnerChain {
    type Error = ParseError;

    fn try_from(vms: Vec<VmId>) -> Result<Self, ParseError> {
        const KIND: &str = "OwnerChain";
        if vms.is_empty() || vms.len() > Self::MAX_DEPTH {
            return Err(ParseError::new(KIND, "must hold 1 to 8 VMs"));
        }
        let distinct: std::collections::BTreeSet<_> = vms.iter().collect();
        if distinct.len() != vms.len() {
            return Err(ParseError::new(KIND, "must not repeat a VM"));
        }
        Ok(Self(vms))
    }
}

#[cfg(test)]
mod tests {
    use berth_types::UnixMillis;

    use super::*;

    fn vm(n: u8) -> VmId {
        VmId::new(UnixMillis(u64::from(n)), [n; 10])
    }

    #[test]
    fn a_vm_is_not_its_own_ancestor() {
        let chain = OwnerChain::root(vm(1)).child(vm(2)).unwrap();
        assert!(chain.is_strict_ancestor(&vm(1)));
        assert!(!chain.is_strict_ancestor(&vm(2)));
        assert!(!chain.is_strict_ancestor(&vm(3)));
    }

    #[test]
    fn chains_are_bounded_and_acyclic() {
        assert!(OwnerChain::try_from(vec![]).is_err());
        assert!(OwnerChain::root(vm(1)).child(vm(1)).is_err());
        let full = OwnerChain::try_from((0..8).map(vm).collect::<Vec<_>>()).unwrap();
        assert!(full.child(vm(9)).is_err());
        assert!(serde_json::from_str::<OwnerChain>("[]").is_err());
    }
}
