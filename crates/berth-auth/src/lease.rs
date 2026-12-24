use std::collections::BTreeMap;

use berth_types::{GiB, LeaseId, MiB, Name, NodeId, UnixMillis, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{AuthContext, Demand, Denied, OwnerChain, PrivilegeSet, SignedPayload, WorkloadId};

/// Capacity from a grant, set aside for one child VM. Signed by the home node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub id: LeaseId,
    pub grant: Name,
    pub child: VmId,
    /// Up to and including the parent.
    pub chain: OwnerChain,
    pub project: Name,
    pub privileges: PrivilegeSet,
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

#[derive(Clone, Copy, Debug)]
pub struct LeaseAsk<'a> {
    /// The same request again gets the same lease.
    pub request: [u8; 16],
    pub who: &'a WorkloadId,
    /// `None` when the caller is bound to one grant only.
    pub grant: Option<&'a Name>,
    pub demand: &'a Demand,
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

    /// `id` and `child` are minted by the home node and never taken from the request.
    pub fn reserve(
        &mut self,
        _cx: &AuthContext<'_>,
        _ask: LeaseAsk<'_>,
        _id: LeaseId,
        _child: VmId,
    ) -> Result<Lease, Denied> {
        todo!()
    }

    /// Records where a child landed. It may act only from there.
    pub fn settle(&mut self, _child: &VmId, _node: NodeId) {
        todo!()
    }

    pub fn release(&mut self, child: &VmId) -> Option<Lease> {
        self.leases.remove(child)
    }

    pub fn usage(&self, _grant: &Name) -> Usage {
        todo!()
    }
}
