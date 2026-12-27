use std::collections::BTreeMap;

use berth_auth::{
    AclSpec, AllowReason, DenyCode, DeviceSpec, GrantSpec, GroupSpec, Principal, PrivilegeSet,
    ProjectSpec, RoleSpec, ScopePath, SignerId, TokenSpec, Usage, UserSpec,
};
use berth_types::{Blake3, DeviceId, Name, NodeId, Sha256, TokenId, UnixMillis, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{NoStatus, Resource, lenient::open_enum, payload::json_payload};

pub type Project = Resource<ProjectSpec, NoStatus>;
pub type User = Resource<UserSpec, NoStatus>;
pub type Group = Resource<GroupSpec, NoStatus>;
pub type Role = Resource<RoleSpec, RoleStatus>;
pub type AclEntry = Resource<AclSpec, NoStatus>;
pub type Token = Resource<TokenSpec, TokenStatus>;
pub type Device = Resource<DeviceSpec, DeviceStatus>;
pub type Grant = Resource<GrantSpec, GrantStatus>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RoleStatus {
    pub builtin: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TokenStatus {
    pub id: TokenId,
    /// For good. The name can be given to another key.
    pub revoked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeviceStatus {
    pub id: DeviceId,
    /// For good. The name can be given to another key.
    pub revoked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GrantStatus {
    /// The grant gives nothing that this principal could not do itself right now.
    pub creator: String,
    /// The VMs that the names in `bind` meant when the grant was written.
    pub bound: Vec<BoundVm>,
    pub images: BTreeMap<Name, Sha256>,
    /// Absent when the answering node is not the home, which keeps the only ledger.
    #[serde(default)]
    pub usage: Option<Usage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BoundVm {
    pub vm: VmId,
    pub node: NodeId,
    /// Absent when the VM's node does not answer.
    pub name: Option<Name>,
}

/// What `key.revoke` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RevokedKey {
    pub key: SignerId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WhoAmI {
    pub principal: Principal,
    pub node: NodeId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveAccess {
    pub path: ScopePath,
    #[serde(deserialize_with = "berth_auth::lenient::items")]
    pub privileges: PrivilegeSet,
}

/// One decision, whatever it was. Equal denials in quick succession share a record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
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
    /// How many times the same happened within a short time. `at` is the time of the last one.
    #[serde(default = "one")]
    pub count: u32,
}

fn one() -> u32 {
    1
}

impl AuditRecord {
    pub fn is_allowed(&self) -> bool {
        matches!(self.verdict, Verdict::Allow { .. })
    }

    /// Also when the guest's node passed the request on.
    pub fn is_from_guest(&self) -> bool {
        self.peer == PeerKind::Guest || matches!(self.principal, Some(Principal::Workload(_)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    remote = "Self"
)]
pub enum Verdict {
    Allow {
        reason: AllowReason,
    },
    Deny {
        code: DenyCode,
    },
    Unauthenticated {
        reason: String,
    },
    /// Turned away before it became a request: by a VM's proxy, a relay or the transport.
    Refused {
        reason: String,
    },
    Unknown,
}

open_enum!(Verdict);

berth_types::keyed_enum!(PeerKind {
    LocalSocket => "localSocket",
    Fleet => "fleet",
    Guest => "guest",
    /// Somebody at a relay of this node.
    Relay => "relay",
    /// berthd itself.
    System => "system",
    Unknown => "unknown",
} else Unknown);

json_payload!(EffectiveAccess, RevokedKey, WhoAmI);
