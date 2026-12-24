use berth_auth::{Ceilings, Demand, Lease, Signed, Usage, WorkloadId};
use berth_fleet_core::Reservation;
use berth_types::{Bytes64, Name, NodeId, ReservationId, UnixMillis, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::payload::json_payload;

/// What a guest may know about itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SelfInfo {
    pub identity: WorkloadId,
    pub name: Name,
    pub expires_at: Option<UnixMillis>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SelfMetadata {
    pub id: VmId,
    pub name: Name,
    pub hostname: Option<String>,
    pub ssh_authorized_keys: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Quota {
    pub grants: Vec<GrantQuota>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GrantQuota {
    pub grant: Name,
    pub ceilings: Ceilings,
    pub usage: Usage,
    pub expires_at: Option<UnixMillis>,
}

/// From the node that hosts a guest to the home node, which keeps the only ledger of grants. The
/// signed request names the guest, so the body does not.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LeaseRequest {
    /// Chosen by the sender. The same request again gets the same lease.
    pub request: Bytes64,
    /// May be left out by a guest that has one grant.
    #[serde(default)]
    pub grant: Option<Name>,
    pub demand: Demand,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LeaseReply {
    pub lease: Signed<Lease>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UnleaseRequest {
    pub child: VmId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommitRequest {
    pub reservation: Signed<Reservation>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReleaseRequest {
    pub reservation: ReservationId,
    pub vm: VmId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OutcomeRequest {
    pub vm: VmId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AdvertRequest {
    pub node: NodeId,
}

json_payload!(
    AdvertRequest,
    CommitRequest,
    LeaseReply,
    LeaseRequest,
    OutcomeRequest,
    Quota,
    ReleaseRequest,
    SelfInfo,
    SelfMetadata,
    UnleaseRequest,
);
