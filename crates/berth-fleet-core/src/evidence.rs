use berth_auth::{Lease, Principal, ReplayCache, RequestProof, Signed, VerifyContext, VerifyError};
use berth_types::{Blake3, NodeId, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Lets the node that will run a VM check for itself who asked for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CallerEvidence {
    /// The caller's own proof, or that of the node on whose channel the caller spoke.
    pub proof: Signed<RequestProof>,
    /// Capacity set aside by the home node. Only and always for guests.
    pub lease: Option<Signed<Lease>>,
}

pub enum EvidenceUse<'a> {
    /// Leaves the nonce unused.
    Quote,
    Reserve {
        vm: VmId,
        replay: &'a mut ReplayCache,
    },
}

/// `create` is the digest of the exact body of the create request.
pub fn verify_evidence(
    _evidence: &CallerEvidence,
    _create: Blake3,
    _delivered_by: NodeId,
    _cx: &VerifyContext<'_>,
    _use: EvidenceUse<'_>,
) -> Result<Principal, VerifyError> {
    todo!()
}
