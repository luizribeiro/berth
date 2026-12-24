use berth_auth::{Ceilings, Demand, Lease, Signed, Usage, WorkloadId};
use berth_fleet_core::{NodeAdvert, Reservation, VmRecord};
use berth_types::{Bytes64, Name, ReservationId, UnixMillis, VmId, VmRef};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{lenient, payload::json_payload};

/// What a guest may know about itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SelfInfo {
    pub identity: WorkloadId,
    pub name: Name,
    pub expires_at: Option<UnixMillis>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SelfMetadata {
    pub id: VmId,
    pub name: Name,
    pub hostname: Option<String>,
    pub ssh_authorized_keys: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Quota {
    pub grants: Vec<GrantQuota>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GrantQuota {
    pub grant: Name,
    #[serde(deserialize_with = "lenient::spec")]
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
#[serde(rename_all = "camelCase")]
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AdvertReply {
    pub advert: Signed<NodeAdvert>,
}

/// Asks a node which VMs it holds under this id, or under this name in the project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LocateRequest {
    pub vm: VmRef,
    pub project: Name,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LocateReply {
    pub records: Vec<Signed<VmRecord>>,
}

/// Tells the home node where a child landed. The child can act only from there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SettleRequest {
    pub record: Signed<VmRecord>,
}

json_payload!(
    AdvertReply,
    CommitRequest,
    LeaseReply,
    LeaseRequest,
    LocateReply,
    LocateRequest,
    OutcomeRequest,
    Quota,
    ReleaseRequest,
    SelfInfo,
    SelfMetadata,
    SettleRequest,
    UnleaseRequest,
);
