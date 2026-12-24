use std::collections::{BTreeMap, BTreeSet};

use berth_types::{
    GiB, Incarnation, InviteId, MiB, Name, NetworkName, NodeId, OperationId, Sha256, UnixMillis,
    VmId,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    DelegateSpec, OwnerChain, Policy, PolicyChange, PolicyKind, Principal, Privilege, PrivilegeSet,
    ScopePath, SignerId,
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

/// Which object a request is about, when the path that covers it does not say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObjectRef {
    Policy { kind: PolicyKind, name: Name },
    Key(SignerId),
    Relay(Name),
    Invite(InviteId),
    Operation(OperationId),
}

/// The class of a VM, as far as authorization cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmClassTag {
    Pet,
    Sandbox,
}

/// What a request is about, resolved by the server before authorization.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub kind: TargetKind,
    /// Every scope path that covers the target.
    pub paths: Vec<ScopePath>,
    pub own: ScopePath,
    pub object: Option<ObjectRef>,
    pub project: Option<Name>,
    pub node: Option<NodeId>,
    pub vm: Option<VmId>,
    /// The VM's current run.
    pub incarnation: Option<Incarnation>,
    pub class: Option<VmClassTag>,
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
    /// The digest that each named image had when the request was made.
    pub images: BTreeMap<Name, Sha256>,
    pub networks: BTreeSet<NetworkName>,
    pub storage: BTreeSet<Name>,
    pub host_forwards: u16,
    /// Whether a forward listens on more than the host's loopback address.
    pub exposes: bool,
    pub nodes: Vec<NodeId>,
    pub sandbox: bool,
    pub delegate: Option<DelegateSpec>,
}

/// What a decision depends on besides the request.
#[derive(Clone, Copy, Debug)]
pub struct AuthContext<'a> {
    pub policy: &'a Policy,
    pub me: NodeId,
    pub home: NodeId,
    pub now: UnixMillis,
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
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum DenyCode {
    NoRole,
    GuestNever,
    NotOwned,
    NotSelf,
    NoGrant,
    /// Whoever wrote the grant could no longer do this itself.
    CreatorLost,
    CeilingExceeded {
        field: String,
    },
    UseDenied {
        index: usize,
    },
    ManagedByOther,
    Escalation,
    LastAdmin,
    Disabled,
    Revoked,
    Expired,
    /// The permit was issued for another operation.
    WrongOp,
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
    pub fn system(_authority: &SystemAuthority, task: SystemTask, target: Target) -> Self {
        Self {
            principal: None,
            op: match task {
                SystemTask::TtlReaper => "vm.delete",
                SystemTask::Reconcile | SystemTask::Autostart => "vm.start",
            },
            target,
            reason: AllowReason::System(task),
        }
    }

    /// `None` for work berthd does on its own.
    pub fn principal(&self) -> Option<&Principal> {
        self.principal.as_ref()
    }

    /// Refuses a permit for another operation. The first thing every service method does.
    pub fn require(&self, op: &'static str) -> Result<(), Denied> {
        if self.op == op {
            Ok(())
        } else {
            Err(Denied {
                code: DenyCode::WrongOp,
                detail: format!("allowed {} and not {op}", self.op),
            })
        }
    }

    pub fn vm(&self) -> Option<VmId> {
        self.target.vm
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

/// The right to act without a principal.
#[derive(Debug)]
pub struct SystemAuthority(());

impl SystemAuthority {
    /// `cargo xtask deps` checks that only the file that wires services together calls this.
    pub fn for_wiring() -> Self {
        Self(())
    }
}

/// Decides whether a request may proceed. Anything not explicitly allowed is denied.
pub fn authorize(_cx: &AuthContext<'_>, _request: &AccessRequest<'_>) -> Result<Permit, Denied> {
    todo!()
}

/// The privileges a principal holds at a path.
pub fn effective(_cx: &AuthContext<'_>, _principal: &Principal, _path: &ScopePath) -> PrivilegeSet {
    todo!()
}

/// Nobody may hand out what they do not hold, and the last admin cannot be removed.
pub fn check_policy_change(
    _cx: &AuthContext<'_>,
    _by: &Principal,
    _change: &PolicyChange,
) -> Result<(), Denied> {
    todo!()
}
