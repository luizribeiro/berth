use roost_auth::{Ceilings, Usage, WorkloadId};
use roost_types::{Name, UnixMillis, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{NoBody, NoPath, NoQuery, Operation, declare::ops, lenient, payload::json_payload};

const BY_A_GUEST: &str = "Only a guest calls it, about itself.";

ops! {
    target: Workload, runs_on: Local, guests: SelfOnly;

    /// Show the calling VM
    SELF_GET: "self.get" Get "/v1/self"
        (NoPath, NoQuery, NoBody) -> SelfInfo
        { requires: SelfRead }

    /// Show the metadata of the calling VM
    SELF_METADATA: "self.metadata" Get "/v1/self/metadata"
        (NoPath, NoQuery, NoBody) -> SelfMetadata
        { requires: SelfRead }

    /// Show what the calling VM may still create
    SELF_QUOTA: "self.quota" Get "/v1/self/quota"
        (NoPath, NoQuery, NoBody) -> Quota
        { requires: SelfRead }

    /// Report that the calling VM is ready
    SELF_READY: "self.ready" Post "/v1/self/ready"
        (NoPath, NoQuery, NoBody) -> NoBody
        { requires: SelfWrite, success: 204, not_in_manifest: BY_A_GUEST }

    /// Delete the calling VM
    SELF_DELETE: "self.delete" Delete "/v1/self"
        (NoPath, NoQuery, NoBody) -> Operation
        { requires: SelfDelete, success: 202, version: Never, not_in_manifest: BY_A_GUEST }
}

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

json_payload!(Quota, SelfInfo, SelfMetadata);
