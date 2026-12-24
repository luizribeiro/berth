use berth_auth::{Lease, Principal, RequestProof, Signed, SignedPayload, WorkloadId};
use berth_types::{Blake3, FleetId, NodeId, UnixMillis};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Lets the node that will run a VM check for itself who asked for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum CallerEvidence {
    /// The caller's own proof. Its target must list the node, and its digest the body.
    Signed { proof: Signed<RequestProof> },
    /// The entry node about a caller on its local socket.
    Local(Signed<LocalAttestation>),
    /// The hosting node about its guest, with capacity leased by the home node.
    Workload {
        attestation: Signed<WorkloadAttestation>,
        lease: Signed<Lease>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalAttestation {
    pub fleet: FleetId,
    pub node: NodeId,
    pub principal: Principal,
    pub body: Blake3,
    pub exp: UnixMillis,
}

impl SignedPayload for LocalAttestation {
    const DOMAIN: &'static str = "berth/evidence/v1/local";
    const MAX_LEN: usize = 4 << 10;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadAttestation {
    pub fleet: FleetId,
    pub who: WorkloadId,
    pub body: Blake3,
    pub exp: UnixMillis,
}

impl SignedPayload for WorkloadAttestation {
    const DOMAIN: &'static str = "berth/evidence/v1/workload";
    const MAX_LEN: usize = 4 << 10;
}
