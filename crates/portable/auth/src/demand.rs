use std::collections::{BTreeMap, BTreeSet};

use roost_types::{GiB, MiB, Name, NetworkName, NodeId, Reach, Sha256, USUAL_CPU_WEIGHT};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    AuthContext, Ceilings, Denied, DenyCode, GrantEntry, NodeCeiling, Privilege, PrivilegeSet,
    ScopePath, Use,
};

/// What a new VM may do itself. Only a creator that holds as much may give it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct DelegateSpec {
    pub privileges: PrivilegeSet,
    pub ceilings: Ceilings,
}

/// What a new VM would consume, compared with a grant's ceilings field by field.
///
/// Home nodes sign it for nodes of other versions. A field that comes later is left out while it
/// asks for nothing, so that those can go on reading what does not use it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Demand {
    pub vcpus: u16,
    pub memory: MiB,
    pub disk: GiB,
    /// When the VM will be deleted. None if nobody can say that: it stays, also if it is stopped at
    /// its end, or it is deleted some time after nobody uses it any more.
    pub ttl_seconds: Option<u64>,
    /// The digest that each named image had when the request was made.
    pub images: BTreeMap<Name, Sha256>,
    pub networks: BTreeSet<NetworkName>,
    pub storage: BTreeSet<Name>,
    /// Ports on the host that lead into the VM.
    pub host_forwards: u16,
    /// Whether a forward listens on more than the host's loopback address.
    pub exposes: bool,
    /// Whether the VM may run VMs of its own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nested: bool,
    /// The furthest that the guest gets over any of its networks.
    #[serde(default, skip_serializing_if = "is_least")]
    pub reach: Reach,
    /// How much of busy CPUs the VM gets beside others.
    #[serde(default = "usual_weight", skip_serializing_if = "is_usual")]
    pub cpu_weight: u16,
    /// The nodes that may run the VM.
    pub nodes: Vec<NodeId>,
    pub delegate: Option<DelegateSpec>,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_least(reach: &Reach) -> bool {
    *reach == Reach::default()
}

const fn usual_weight() -> u16 {
    USUAL_CPU_WEIGHT
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_usual(weight: &u16) -> bool {
    *weight == USUAL_CPU_WEIGHT
}

impl Demand {
    /// Compares every field with what one holder of a grant may give to a single VM. `holder` is
    /// the node that runs the holder.
    pub(crate) fn fits(
        &self,
        cx: &AuthContext<'_>,
        grant: &GrantEntry,
        ceilings: &Ceilings,
        privileges: &PrivilegeSet,
        holder: &NodeId,
    ) -> Result<(), Denied> {
        let within = |ok: bool, field| {
            if ok {
                Ok(())
            } else {
                Err(Denied::ceiling(field))
            }
        };
        within(ceilings.max_vms > 0, "maxVms")?;
        within(ceilings.max_depth > 0, "maxDepth")?;
        within(self.vcpus <= ceilings.vm_vcpus, "vmVcpus")?;
        within(self.cpu_weight <= ceilings.vm_cpu_weight, "vmCpuWeight")?;
        within(self.memory <= ceilings.vm_memory, "vmMemory")?;
        within(self.disk <= ceilings.vm_disk, "vmDisk")?;
        match self.ttl_seconds {
            None if !ceilings.persistent => {
                let field = "persistent".to_owned();
                return Err(Denied::new(
                    DenyCode::CeilingExceeded { field },
                    "this grant only allows VMs that are deleted after a time; say when with \
                     deleteAfterSeconds, or nothing about it for the longest",
                ));
            }
            None => {}
            Some(ttl) => within(ttl <= ceilings.max_ttl_seconds, "maxTtlSeconds")?,
        }
        let known_image = |(image, digest): (&Name, &Sha256)| {
            ceilings.images.contains(image) && grant.resolved.images.get(image) == Some(digest)
        };
        within(self.images.iter().all(known_image), "images")?;
        within(self.networks.is_subset(&ceilings.networks), "networks")?;
        within(self.storage.is_subset(&ceilings.storage), "storage")?;
        within(self.host_forwards <= ceilings.host_forwards, "hostForwards")?;
        within(!self.exposes, "exposes")?;
        within(!self.nested || ceilings.nested, "nested")?;
        within(self.reach <= ceilings.reach, "reach")?;
        let allowed_node = |id: &NodeId| match &ceilings.nodes {
            NodeCeiling::Host => id == holder,
            NodeCeiling::Any => cx.nodes.contains_key(id),
            NodeCeiling::Named(names) => {
                (cx.nodes.get(id)).is_some_and(|node| names.contains(&node.name))
            }
        };
        let nodes_fit = !self.nodes.is_empty() && self.nodes.iter().all(allowed_node);
        within(nodes_fit, "nodes")?;
        if let Some(delegate) = &self.delegate {
            let below = Ceilings {
                max_depth: ceilings.max_depth - 1,
                ..ceilings.clone()
            };
            within(delegate.ceilings.le(&below), "delegate.ceilings")?;
            within(
                delegate.privileges.is_subset(privileges),
                "delegate.privileges",
            )?;
        }
        Ok(())
    }

    /// The first field in which this is more than `leased`, except for the nodes.
    pub(crate) fn excess_over(&self, leased: &Self) -> Option<&'static str> {
        let ttl_fits = match (self.ttl_seconds, leased.ttl_seconds) {
            (_, None) => true,
            (None, Some(_)) => false,
            (Some(ttl), Some(most)) => ttl <= most,
        };
        let images_fit =
            (self.images.iter()).all(|(image, digest)| leased.images.get(image) == Some(digest));
        let delegate_fits = match (&self.delegate, &leased.delegate) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(own), Some(most)) => {
                own.ceilings.le(&most.ceilings) && own.privileges.is_subset(&most.privileges)
            }
        };
        let fits = [
            (self.vcpus <= leased.vcpus, "vcpus"),
            (self.cpu_weight <= leased.cpu_weight, "cpuWeight"),
            (self.memory <= leased.memory, "memory"),
            (self.disk <= leased.disk, "disk"),
            (ttl_fits, "ttlSeconds"),
            (images_fit, "images"),
            (self.networks.is_subset(&leased.networks), "networks"),
            (self.storage.is_subset(&leased.storage), "storage"),
            (self.host_forwards <= leased.host_forwards, "hostForwards"),
            (!self.exposes, "exposes"),
            (!self.nested || leased.nested, "nested"),
            (self.reach <= leased.reach, "reach"),
            (delegate_fits, "delegate"),
        ];
        fits.iter().find(|(ok, _)| !ok).map(|(_, field)| *field)
    }

    /// Checks that the server asked for every privilege that the demand needs, so that a use that
    /// it forgot is a refusal and not a gift.
    pub(crate) fn is_covered_by(&self, uses: &[Use<'_>]) -> Result<(), Denied> {
        let has = |privilege| uses.iter().any(|used| used.privilege == privilege);
        let names = |privilege, own: ScopePath| {
            (uses.iter()).any(|used| used.privilege == privilege && used.target.own == own)
        };
        let covered = (self.images.keys())
            .all(|image| names(Privilege::ImageUse, ScopePath::Image(image.clone())))
            && (self.storage.iter())
                .all(|pool| names(Privilege::StorageUse, ScopePath::Storage(pool.clone())))
            && (self.networks.is_empty() || has(Privilege::NetworkUse))
            && (!(self.exposes || self.reach == Reach::All) || has(Privilege::NetworkExpose))
            && (!self.nested || has(Privilege::VmNest));
        if covered {
            return Ok(());
        }
        Err(Denied::new(
            DenyCode::UseDenied { index: uses.len() },
            "the request needs something that nobody checked",
        ))
    }
}
