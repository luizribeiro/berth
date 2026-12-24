use std::collections::BTreeSet;

use berth_types::{GiB, MiB, Name, NetworkName, NodeId, UnixMillis};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    Ceilings, OwnerChain, Policy, PolicyChange, Principal, Privilege, PrivilegeSet, ScopePath,
};

/// Whether a guest may call an operation at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GuestExposure {
    Never,
    /// Only about the calling VM itself.
    SelfOnly,
    /// Only about VMs the caller created, within its grant.
    Granted,
}

berth_types::keyed_enum!(TargetKind {
    Vm => "vm",
    Image => "image",
    Volume => "volume",
    Storage => "storage",
    Node => "node",
    Project => "project",
    Access => "access",
    Grant => "grant",
    Key => "key",
    Fleet => "fleet",
    Relay => "relay",
    Audit => "audit",
    Operation => "operation",
    Network => "network",
    Workload => "self",
    System => "system",
});

/// What a request is about, resolved by the server before authorization.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub kind: TargetKind,
    /// Every scope path that covers the target.
    pub paths: Vec<ScopePath>,
    pub own: ScopePath,
    pub project: Option<Name>,
    pub node: Option<NodeId>,
    pub chain: Option<OwnerChain>,
    pub managed_by: Option<Name>,
}

/// A second resource the request names, such as an image or a volume.
#[derive(Clone, Copy, Debug)]
pub struct Use<'a> {
    pub privilege: Privilege,
    pub target: &'a Target,
}

/// What a new VM would consume, compared with a grant's ceilings field by field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Demand {
    pub vcpus: u16,
    pub memory: MiB,
    pub disk: GiB,
    pub ttl_seconds: Option<u64>,
    pub images: BTreeSet<Name>,
    pub networks: BTreeSet<NetworkName>,
    pub nodes: Vec<NodeId>,
    pub sandbox: bool,
    pub delegate: Option<Ceilings>,
}

#[derive(Clone, Copy, Debug)]
pub struct AccessRequest<'a> {
    pub op: &'static str,
    pub privilege: Privilege,
    pub guest: GuestExposure,
    pub principal: &'a Principal,
    pub target: &'a Target,
    pub uses: &'a [Use<'a>],
    pub demand: Option<&'a Demand>,
    pub manager: Option<&'a Name>,
    pub now: UnixMillis,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum DenyCode {
    NoRole,
    GuestNever,
    NotOwned,
    NotSelf,
    NoGrant,
    CeilingExceeded { field: String },
    UseDenied { index: usize },
    ManagedByOther,
    Escalation,
    LastAdmin,
    Disabled,
    Revoked,
    Expired,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{detail}")]
pub struct Denied {
    pub code: DenyCode,
    pub detail: String,
}

/// Why a request was allowed, for the audit log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum AllowReason {
    Acl { entry: Name },
    LocalAdmin,
    SelfAccess,
    Grant { grant: Name },
    Owner,
    NodeRpc,
    System(SystemTask),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SystemTask {
    TtlReaper,
    Reconcile,
    Autostart,
}

/// Evidence that [`authorize`] allowed one operation on one target. Services require it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Permit {
    principal: Option<Principal>,
    op: &'static str,
    target: Target,
    reason: AllowReason,
}

impl Permit {
    /// For work berthd does on its own. Audited as `system:<task>`.
    pub fn system(task: SystemTask, target: Target) -> Self {
        Self {
            principal: None,
            op: "system",
            target,
            reason: AllowReason::System(task),
        }
    }

    /// `None` for work berthd does on its own.
    pub fn principal(&self) -> Option<&Principal> {
        self.principal.as_ref()
    }

    pub fn op(&self) -> &'static str {
        self.op
    }

    pub fn target(&self) -> &Target {
        &self.target
    }

    pub fn reason(&self) -> &AllowReason {
        &self.reason
    }
}

/// Decides whether a request may proceed. Anything not explicitly allowed is denied.
pub fn authorize(_policy: &Policy, _request: &AccessRequest<'_>) -> Result<Permit, Denied> {
    todo!()
}

/// The privileges a principal holds at a path.
pub fn effective(_policy: &Policy, _principal: &Principal, _path: &ScopePath) -> PrivilegeSet {
    todo!()
}

/// Nobody may hand out what they do not hold, and the last admin cannot be removed.
pub fn check_policy_change(
    _policy: &Policy,
    _by: &Principal,
    _change: &PolicyChange,
) -> Result<(), Denied> {
    todo!()
}
