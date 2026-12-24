use std::collections::BTreeMap;

use berth_types::{GiB, LeaseId, MiB, Name, NodeId, UnixMillis, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Demand, Denied, OwnerChain, Policy, SignedPayload, WorkloadId};

/// Capacity from a grant, set aside for one child VM. Signed by the home node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub id: LeaseId,
    pub grant: Name,
    pub holder: OwnerChain,
    pub child: VmId,
    pub demand: Demand,
    pub nodes: Vec<NodeId>,
    pub not_after: UnixMillis,
}

impl SignedPayload for Lease {
    const DOMAIN: &'static str = "berth/lease/v1";
    const MAX_LEN: usize = 16 << 10;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Usage {
    pub vms: u32,
    pub vcpus: u32,
    pub memory: MiB,
    pub disk: GiB,
}

/// The one ledger of what each grant has given out. Lives on the home node.
#[derive(Clone, Debug, Default)]
pub struct LeaseBook {
    leases: BTreeMap<VmId, Lease>,
}

impl LeaseBook {
    pub fn restore(leases: impl IntoIterator<Item = Lease>) -> Self {
        Self {
            leases: leases
                .into_iter()
                .map(|lease| (lease.child, lease))
                .collect(),
        }
    }

    /// Idempotent on `child`.
    pub fn reserve(
        &mut self,
        _policy: &Policy,
        _id: LeaseId,
        _who: &WorkloadId,
        _child: VmId,
        _demand: &Demand,
        _now: UnixMillis,
    ) -> Result<Lease, Denied> {
        todo!()
    }

    pub fn release(&mut self, child: &VmId) -> Option<Lease> {
        self.leases.remove(child)
    }

    pub fn usage(&self, _grant: &Name) -> Usage {
        todo!()
    }
}
