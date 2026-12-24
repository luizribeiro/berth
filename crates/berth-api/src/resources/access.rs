use berth_auth::{
    AclSpec, AllowReason, DenyCode, DeviceSpec, GrantSpec, GroupSpec, Principal, PrivilegeSet,
    ProjectSpec, RoleSpec, ScopePath, TokenSpec, Usage, UserSpec,
};
use berth_types::{Blake3, DeviceId, NodeId, TokenId, UnixMillis};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{NoStatus, Resource, payload::json_payload};

pub type Project = Resource<ProjectSpec, NoStatus>;
pub type User = Resource<UserSpec, NoStatus>;
pub type Group = Resource<GroupSpec, NoStatus>;
pub type Role = Resource<RoleSpec, RoleStatus>;
pub type AclEntry = Resource<AclSpec, NoStatus>;
pub type Token = Resource<TokenSpec, TokenStatus>;
pub type Device = Resource<DeviceSpec, DeviceStatus>;
pub type Grant = Resource<GrantSpec, GrantStatus>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RoleStatus {
    pub builtin: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TokenStatus {
    pub id: TokenId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceStatus {
    pub id: DeviceId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GrantStatus {
    pub usage: Usage,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WhoAmI {
    pub principal: Principal,
    pub node: NodeId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EffectiveAccess {
    pub path: ScopePath,
    pub privileges: PrivilegeSet,
}

/// One decision, whatever it was.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AuditRecord {
    pub at: UnixMillis,
    pub node: NodeId,
    pub request_id: String,
    /// Absent when nobody was authenticated.
    pub principal: Option<Principal>,
    pub op: String,
    pub target: String,
    pub verdict: Verdict,
    pub peer: PeerKind,
    /// Digest of the signed request, if there was one.
    pub proof: Option<Blake3>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Verdict {
    Allow { reason: AllowReason },
    Deny { code: DenyCode },
    Unauthenticated { reason: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum PeerKind {
    LocalSocket,
    Fleet,
    Guest,
    /// berthd itself.
    System,
}

json_payload!(EffectiveAccess, WhoAmI);
