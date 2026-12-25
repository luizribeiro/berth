use std::{
    collections::BTreeSet,
    net::{IpAddr, SocketAddr},
};

use berth_auth::{NodeFacts, OwnerChain, PublicKey, SignedPayload};
use berth_types::{
    Arch, Blake3, Epoch, FleetId, Labels, Name, NodeId, ReservationId, UniqueName, UnixMillis, VmId,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeRecord {
    pub id: NodeId,
    pub name: Name,
    pub sign_key: PublicKey,
    /// The ed25519 key of the node's transport endpoint.
    pub transport_key: [u8; 32],
    pub arch: Arch,
    pub labels: Labels,
    pub pools: BTreeSet<Name>,
    /// Never chosen unless a spec names the node.
    pub explicit_only: bool,
    /// Hints only: the transport key decides who answers.
    pub addrs: Vec<SocketAddr>,
    pub joined: UnixMillis,
}

impl NodeRecord {
    /// Whether the id is the one that the key gives.
    pub fn is_consistent(&self) -> bool {
        self.id == NodeId::from_digest(&self.sign_key.digest())
    }

    pub fn facts(&self) -> NodeFacts {
        NodeFacts {
            id: self.id,
            name: self.name.clone(),
            labels: self.labels.clone(),
            pools: self.pools.clone(),
            explicit_only: self.explicit_only,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayRecord {
    pub name: Name,
    pub url: String,
    /// Addresses for the URL's host, so no public DNS is needed.
    pub host_hints: Vec<IpAddr>,
    /// The node that runs the relay, if it is one of ours.
    pub node: Option<NodeId>,
    pub disabled: bool,
}

/// How to reach a node, and the key it must prove.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeAddr {
    pub node: NodeId,
    pub transport_key: [u8; 32],
    pub direct: Vec<SocketAddr>,
    pub relays: Vec<RelayRecord>,
}

/// Where a VM lives. Signed by the node that runs it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmRecord {
    pub fleet: FleetId,
    pub vm: VmId,
    pub node: NodeId,
    /// Rises when the VM moves to another node.
    pub epoch: Epoch,
    pub name: Name,
    pub project: UniqueName,
    pub spec_hash: Blake3,
    pub chain: OwnerChain,
    pub reservation: ReservationId,
    pub at: UnixMillis,
}

impl SignedPayload for VmRecord {
    const DOMAIN: &'static str = "berth/vm/v2";
    const MAX_LEN: usize = 16 << 10;
}

/// Two nodes that both claim a VM, or a name in a project. Nothing may be sent to either of them:
/// one is wrong, and nobody here can tell which. Also if their projects only had the same name: the
/// records are those that a caller could mean, and once no project has the name, that is both.
pub fn claimed_twice(records: &[VmRecord]) -> Option<(&VmRecord, &VmRecord)> {
    records.iter().enumerate().find_map(|(at, first)| {
        let same = |second: &&VmRecord| {
            second.node != first.node
                && (second.vm == first.vm
                    || (&second.project.name, &second.name) == (&first.project.name, &first.name))
        };
        records[at + 1..]
            .iter()
            .find(same)
            .map(|second| (first, second))
    })
}

#[cfg(test)]
mod tests {
    use berth_types::ObjectId;

    use super::*;
    use crate::testing::{ATTIC, CELLAR, HOME, NOBODY, node, record, vm_record};

    #[test]
    fn a_node_is_known_by_its_key() {
        let mut attic = record(ATTIC, "attic");
        assert!(attic.is_consistent());
        attic.id = node(NOBODY);
        assert!(!attic.is_consistent());
    }

    #[test]
    fn two_nodes_cannot_both_have_a_vm_or_a_name() {
        let web = vm_record(1, HOME, "web");
        let in_project = |called: &str, id| VmRecord {
            project: UniqueName {
                name: called.parse().unwrap(),
                id,
            },
            ..vm_record(2, ATTIC, "web")
        };
        let other_project = in_project("lab", web.project.id);
        let earlier_project = in_project("default", ObjectId::DRAFT);
        let table = [
            (vm_record(2, ATTIC, "db"), false),
            (vm_record(2, ATTIC, "web"), true),
            (vm_record(1, ATTIC, "db"), true),
            (vm_record(1, HOME, "web"), false),
            (other_project, false),
            (earlier_project, true),
        ];
        for (other, twice) in table {
            let records = [web.clone(), vm_record(3, CELLAR, "ci"), other.clone()];
            let expected = twice.then_some((&records[0], &records[2]));
            assert_eq!(claimed_twice(&records), expected);
        }
        assert_eq!(claimed_twice(&[]), None);
    }
}
