use std::{
    collections::BTreeSet,
    net::{IpAddr, SocketAddr},
};

use berth_auth::{NodeFacts, OwnerChain, PublicKey, Signed, SignedPayload};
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
    /// 1 on the node that made the VM. Rises when the VM moves to another node.
    pub epoch: Epoch,
    pub name: Name,
    pub project: UniqueName,
    pub spec_hash: Blake3,
    pub chain: OwnerChain,
    pub reservation: ReservationId,
    pub at: UnixMillis,
    /// The last one of each node that had the VM before, so that none of them can come back with a
    /// record from an earlier time.
    pub hand_overs: Vec<Signed<HandOver>>,
}

impl SignedPayload for VmRecord {
    const DOMAIN: &'static str = "berth/vm/v3";
    const MAX_LEN: usize = 64 << 10;
}

/// A node gives a VM to another one, and never starts it again. Signed by the node that had it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandOver {
    pub fleet: FleetId,
    pub vm: VmId,
    pub from: NodeId,
    pub to: NodeId,
    /// Of the VM on its new node.
    pub epoch: Epoch,
    /// Of the definition and the disks that the new node got.
    pub content: Blake3,
    pub at: UnixMillis,
}

impl SignedPayload for HandOver {
    const DOMAIN: &'static str = "berth/handover/v1";
    const MAX_LEN: usize = 1 << 10;
}

impl HandOver {
    /// Whether the node that had the VM signed it. Its id says which key it has, so this holds also
    /// once the node is gone from the fleet. A stolen key can take VMs away from its own node only.
    pub(crate) fn checked(signed: &Signed<Self>) -> Option<Self> {
        let key = signed.claimed_key();
        let this = signed.verify(key).ok()?.into_inner();
        (this.from == NodeId::from_digest(&key.digest())).then_some(this)
    }
}

impl VmRecord {
    /// Whether its chain ends in this very VM on the node that has it.
    pub fn is_consistent(&self) -> bool {
        self.chain.this().is(&self.vm, &self.node)
    }

    /// Whether the node of this record gave the VM away, and hand-overs lead from it to the node of
    /// the other one. A higher epoch alone says nothing, because any node can write one.
    pub fn gave_way_to(&self, other: &Self) -> bool {
        if (self.fleet, self.vm) != (other.fleet, other.vm) || self.node == other.node {
            return false;
        }
        other.received_from(self.node, self.epoch)
    }

    /// A client can remember the last verified owner and epoch without caching whole signed records.
    pub fn received_from(&self, mut node: NodeId, mut epoch: Epoch) -> bool {
        if epoch >= self.epoch {
            return false;
        }
        let signed = self.hand_overs.iter().filter_map(HandOver::checked);
        let steps: Vec<_> = signed
            .filter(|step| (step.fleet, step.vm) == (self.fleet, self.vm))
            .collect();
        while (node, epoch) != (self.node, self.epoch) {
            let own = steps.iter().filter(|step| step.from == node);
            let last = own.max_by_key(|step| step.epoch);
            // Epochs only rise, so this ends.
            let Some(step) = last.filter(|step| step.epoch > epoch && step.from != step.to) else {
                return false;
            };
            (node, epoch) = (step.to, step.epoch);
        }
        true
    }

    /// Whether another node has the VM by now.
    pub fn is_former(&self, records: &[Self]) -> bool {
        records.iter().any(|other| self.gave_way_to(other))
    }
}

/// Two nodes that both claim a VM, or a name in a project. Nothing may be sent to either of them:
/// one is wrong, and nobody here can tell which, unless one gave the VM to the other. Also if their
/// projects only had the same name: the records are those that a caller could mean, and once no
/// project has the name, that is both.
pub fn claimed_twice(records: &[VmRecord]) -> Option<(&VmRecord, &VmRecord)> {
    let records: Vec<_> = records.iter().filter(|r| !r.is_former(records)).collect();
    records.iter().enumerate().find_map(|(at, first)| {
        let same = |second: &&&VmRecord| {
            second.node != first.node
                && (second.vm == first.vm
                    || (&second.project.name, &second.name) == (&first.project.name, &first.name))
        };
        records[at + 1..]
            .iter()
            .find(same)
            .map(|second| (*first, *second))
    })
}

#[cfg(test)]
mod tests {
    use berth_types::ObjectId;

    use super::*;
    use crate::testing::{ATTIC, CELLAR, HOME, NOBODY, node, record, sign, vm_record};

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

    fn hand_over(from: u8, to: u8, epoch: u64) -> HandOver {
        let record = vm_record(1, from, "web");
        HandOver {
            fleet: record.fleet,
            vm: record.vm,
            from: node(from),
            to: node(to),
            epoch: Epoch(epoch),
            content: Blake3::of(b"disks"),
            at: record.at,
        }
    }

    fn at(on: u8, epoch: u64, steps: &[(u8, HandOver)]) -> VmRecord {
        VmRecord {
            epoch: Epoch(epoch),
            hand_overs: steps.iter().map(|(by, step)| sign(*by, step)).collect(),
            ..vm_record(1, on, "web")
        }
    }

    #[test]
    fn a_node_that_gave_the_vm_away_does_not_claim_it() {
        let step = |from, to, epoch| (from, hand_over(from, to, epoch));
        let moved = at(ATTIC, 2, &[step(HOME, ATTIC, 2)]);
        let twice = at(CELLAR, 3, &[step(HOME, ATTIC, 2), step(ATTIC, CELLAR, 3)]);
        // Home had it again in between. Only its last hand-over is there.
        let and_back = at(CELLAR, 5, &[step(ATTIC, HOME, 4), step(HOME, CELLAR, 5)]);
        for (former, now) in [
            (at(HOME, 1, &[]), &moved),
            (at(HOME, 1, &[]), &twice),
            (moved.clone(), &twice),
            (at(HOME, 1, &[]), &and_back),
            (at(HOME, 4, &[step(ATTIC, HOME, 4)]), &and_back),
            (at(ATTIC, 3, &[step(HOME, ATTIC, 3)]), &and_back),
        ] {
            assert!(former.gave_way_to(now), "{former:?} to {now:?}");
            assert!(!now.gave_way_to(&former));
            let records = [former, now.clone()];
            assert_eq!(claimed_twice(&records), None);
            assert_eq!(
                [true, false],
                [0, 1].map(|n: usize| records[n].is_former(&records))
            );
        }
    }

    #[test]
    fn nobody_takes_a_vm_with_a_high_epoch() {
        let home = at(HOME, 1, &[]);
        let step = |from, to, epoch| (from, hand_over(from, to, epoch));
        let bent = |bend: fn(&mut HandOver)| {
            let mut bent = hand_over(HOME, ATTIC, 2);
            bend(&mut bent);
            (HOME, bent)
        };
        let table = [
            at(ATTIC, 99, &[]),
            // Signed by the one that takes.
            at(ATTIC, 2, &[(ATTIC, hand_over(HOME, ATTIC, 2))]),
            at(ATTIC, 2, &[step(ATTIC, ATTIC, 2)]),
            // Another VM, and another fleet.
            at(
                ATTIC,
                2,
                &[bent(|step| step.vm = vm_record(2, HOME, "db").vm)],
            ),
            at(ATTIC, 2, &[bent(|step| step.fleet = FleetId::new([1; 16]))]),
            // Given to somebody else, at another time, and with a node missing in between.
            at(ATTIC, 2, &[step(HOME, CELLAR, 2)]),
            at(ATTIC, 3, &[step(HOME, ATTIC, 2)]),
            at(ATTIC, 1, &[step(HOME, ATTIC, 1)]),
            at(ATTIC, 4, &[step(HOME, CELLAR, 2), step(NOBODY, ATTIC, 4)]),
            // Backwards.
            at(ATTIC, 2, &[step(HOME, CELLAR, 3), step(CELLAR, ATTIC, 2)]),
        ];
        for thief in table {
            let records = [home.clone(), thief];
            let both = Some((&records[0], &records[1]));
            assert_eq!(claimed_twice(&records), both);
        }
        // Whoever has it now, a third node is a claimant as before.
        let moved = at(ATTIC, 2, &[step(HOME, ATTIC, 2)]);
        let records = [home, moved, at(CELLAR, 9, &[])];
        assert_eq!(claimed_twice(&records), Some((&records[1], &records[2])));
    }
}
