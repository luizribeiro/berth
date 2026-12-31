use std::collections::BTreeSet;

use roost_types::{GiB, MiB, Name, NetworkName, Reach, USUAL_CPU_WEIGHT};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The most a grant allows. A sub-grant can only shrink it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Ceilings {
    pub max_vms: u32,
    pub total_vcpus: u32,
    pub total_memory: MiB,
    pub total_disk: GiB,
    pub vm_vcpus: u16,
    /// How much of busy CPUs a child may have beside others. 100 is what every VM has.
    pub vm_cpu_weight: u16,
    pub vm_memory: MiB,
    pub vm_disk: GiB,
    /// When a child has to be deleted, counted from when it is made. One that says nothing about it
    /// is deleted then, or after 90 days.
    pub max_ttl_seconds: u64,
    /// Whether a child may be there without such an end.
    pub persistent: bool,
    /// Whether a child may run VMs of its own.
    pub nested: bool,
    /// How far a child may get over its networks.
    pub reach: Reach,
    pub images: BTreeSet<Name>,
    pub networks: BTreeSet<NetworkName>,
    pub storage: BTreeSet<Name>,
    /// Ports on the host's loopback address, for each child. A guest can never expose more.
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

fn common<T: Ord + Clone>(a: &BTreeSet<T>, b: &BTreeSet<T>) -> BTreeSet<T> {
    a.intersection(b).cloned().collect()
}

impl Ceilings {
    pub fn default_deny() -> Self {
        Self {
            max_vms: 0,
            total_vcpus: 0,
            total_memory: MiB(0),
            total_disk: GiB(0),
            vm_vcpus: 0,
            vm_cpu_weight: USUAL_CPU_WEIGHT,
            vm_memory: MiB(0),
            vm_disk: GiB(0),
            max_ttl_seconds: 0,
            persistent: false,
            nested: false,
            reach: Reach::Internet,
            images: BTreeSet::new(),
            networks: BTreeSet::new(),
            storage: BTreeSet::new(),
            host_forwards: 0,
            nodes: NodeCeiling::Host,
            max_depth: 0,
        }
    }

    /// The greatest ceilings that are within both.
    #[must_use]
    pub fn meet(&self, other: &Self) -> Self {
        Self {
            max_vms: self.max_vms.min(other.max_vms),
            total_vcpus: self.total_vcpus.min(other.total_vcpus),
            total_memory: self.total_memory.min(other.total_memory),
            total_disk: self.total_disk.min(other.total_disk),
            vm_vcpus: self.vm_vcpus.min(other.vm_vcpus),
            vm_cpu_weight: self.vm_cpu_weight.min(other.vm_cpu_weight),
            vm_memory: self.vm_memory.min(other.vm_memory),
            vm_disk: self.vm_disk.min(other.vm_disk),
            max_ttl_seconds: self.max_ttl_seconds.min(other.max_ttl_seconds),
            persistent: self.persistent && other.persistent,
            nested: self.nested && other.nested,
            reach: self.reach.min(other.reach),
            images: common(&self.images, &other.images),
            networks: common(&self.networks, &other.networks),
            storage: common(&self.storage, &other.storage),
            host_forwards: self.host_forwards.min(other.host_forwards),
            nodes: self.nodes.meet(&other.nodes),
            max_depth: self.max_depth.min(other.max_depth),
        }
    }

    /// Whether every field is within `other`.
    pub fn le(&self, other: &Self) -> bool {
        self.meet(other) == *self
    }
}

impl NodeCeiling {
    /// `Host` and `Named` have no node in common that holds for every holder.
    #[must_use]
    pub fn meet(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::Any, nodes) | (nodes, Self::Any) => nodes.clone(),
            (Self::Host, Self::Host) => Self::Host,
            (Self::Named(a), Self::Named(b)) => Self::Named(common(a, b)),
            (Self::Host, Self::Named(_)) | (Self::Named(_), Self::Host) => {
                Self::Named(BTreeSet::new())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::testing::ceilings;

    #[test]
    fn the_default_allows_nothing() {
        let none = Ceilings::default();
        assert_eq!(none.max_vms, 0);
        assert!(!none.persistent && !none.nested);
        assert_eq!(none.reach, Reach::Internet);
        assert_eq!(none.vm_cpu_weight, 100);
        assert_eq!(serde_json::from_str::<Ceilings>("{}").unwrap(), none);
    }

    proptest! {
        #[test]
        fn meet_is_a_semilattice(a in ceilings(), b in ceilings(), c in ceilings()) {
            prop_assert_eq!(a.meet(&a), a.clone());
            prop_assert_eq!(a.meet(&b), b.meet(&a));
            prop_assert_eq!(a.meet(&b).meet(&c), a.meet(&b.meet(&c)));
        }

        #[test]
        fn meet_is_the_greatest_lower_bound(a in ceilings(), b in ceilings(), c in ceilings()) {
            let both = a.meet(&b);
            prop_assert!(both.le(&a) && both.le(&b));
            prop_assert_eq!(c.le(&a) && c.le(&b), c.le(&both));
        }

        #[test]
        fn le_is_a_partial_order(a in ceilings(), b in ceilings(), c in ceilings()) {
            prop_assert!(a.le(&a));
            prop_assert!(!(a.le(&b) && b.le(&a)) || a == b);
            let (low, mid) = (a.meet(&b).meet(&c), a.meet(&b));
            prop_assert!(low.le(&mid) && mid.le(&a) && low.le(&a));
        }

        /// `le` is defined through `meet`, so check it against the plain reading of each field.
        #[test]
        fn le_compares_every_field(a in ceilings(), b in ceilings()) {
            let nodes = match (&a.nodes, &b.nodes) {
                (_, NodeCeiling::Any) | (NodeCeiling::Host, NodeCeiling::Host) => true,
                (NodeCeiling::Named(a), NodeCeiling::Named(b)) => a.is_subset(b),
                (NodeCeiling::Named(a), NodeCeiling::Host) => a.is_empty(),
                _ => false,
            };
            let fieldwise = a.max_vms <= b.max_vms
                && a.total_vcpus <= b.total_vcpus
                && a.total_memory <= b.total_memory
                && a.total_disk <= b.total_disk
                && a.vm_vcpus <= b.vm_vcpus
                && a.vm_cpu_weight <= b.vm_cpu_weight
                && a.vm_memory <= b.vm_memory
                && a.vm_disk <= b.vm_disk
                && a.max_ttl_seconds <= b.max_ttl_seconds
                && a.persistent <= b.persistent
                && a.nested <= b.nested
                && a.reach <= b.reach
                && a.images.is_subset(&b.images)
                && a.networks.is_subset(&b.networks)
                && a.storage.is_subset(&b.storage)
                && a.host_forwards <= b.host_forwards
                && nodes
                && a.max_depth <= b.max_depth;
            prop_assert_eq!(a.le(&b), fieldwise);
        }
    }
}
