use std::fmt;

use roost_types::{FleetId, Manager, Name, NodeId, Reach, UniqueName, UnixMillis, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    Demand, GUEST_GRANTABLE, GrantEntry, Nodes, ObjectRef, OwnerLink, Policy, PolicyKind,
    Principal, Privilege, PrivilegeSet, ScopePath, SignerId, Subject, Target, TargetKind,
    WorkloadId, guards_manager,
    rights::{Rights, is_service},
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

/// A second resource the request names, such as an image or a volume.
#[derive(Clone, Copy, Debug)]
pub struct Use<'a> {
    pub privilege: Privilege,
    pub target: &'a Target,
}

/// What a decision depends on besides the request. All of it is the deciding node's own.
#[derive(Clone, Copy, Debug)]
pub struct AuthContext<'a> {
    pub fleet: FleetId,
    pub policy: &'a Policy,
    pub nodes: &'a Nodes,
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
    /// What a create needs. Required for a guest, whose grant limits it.
    pub demand: Option<&'a Demand>,
    /// The grant under which a guest creates. It may be left out when there is only one.
    pub grant: Option<&'a Name>,
    /// Who the caller says it manages objects for.
    pub manager: Option<&'a Manager>,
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
    /// The policy has something that only a newer version of Roost can enforce.
    NeedsUpdate,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{detail}")]
pub struct Denied {
    pub code: DenyCode,
    pub detail: String,
}

impl Denied {
    pub fn new(code: DenyCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }

    pub(crate) fn ceiling(field: &str) -> Self {
        Self::new(
            DenyCode::CeilingExceeded {
                field: field.to_owned(),
            },
            format!("{field} is more than the grant allows"),
        )
    }

    pub(crate) fn needs_update(what: impl fmt::Display) -> Self {
        Self::new(
            DenyCode::NeedsUpdate,
            format!("this node cannot enforce {what}; update roost on it"),
        )
    }
}

/// Why a request was allowed, for the audit log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum AllowReason {
    Acl {
        entry: Name,
    },
    LocalAdmin,
    SelfAccess,
    Grant {
        grant: Name,
    },
    /// The key belongs to the user who asks.
    Owner,
    NodeRpc,
    /// The operation is open to everyone who has a live identity.
    AnyPrincipal,
    /// Somebody brought an invite. The fleet checks it before anything happens.
    Invite,
    /// Signed by an authority of the fleet, which the fleet checks before anything happens.
    Authority,
    System(SystemTask),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SystemTask {
    TtlReaper,
    /// Stops a VM that keeps its disks when its time is up.
    TtlStop,
    /// Asks the guest of an ephemeral VM that nobody uses to shut down.
    IdleStop,
    /// Deletes an ephemeral VM that has been stopped for long enough.
    StoppedReaper,
    Reconcile,
    Autostart,
}

impl SystemTask {
    /// The one operation that the task may perform.
    pub const fn op(self) -> &'static str {
        match self {
            Self::TtlReaper | Self::StoppedReaper => "vm.delete",
            Self::TtlStop | Self::IdleStop => "vm.stop",
            Self::Reconcile | Self::Autostart => "vm.start",
        }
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

/// Evidence that [`authorize`] allowed one operation on one target. Services require it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Permit {
    principal: Option<Principal>,
    op: &'static str,
    target: Target,
    /// A service may need proof for the exact source as well as the destination.
    uses: Vec<(Privilege, Target)>,
    reason: AllowReason,
}

impl Permit {
    /// For work roostd does on its own. Audited as `system:<task>`.
    pub fn system(_authority: &SystemAuthority, task: SystemTask, target: Target) -> Self {
        Self {
            principal: None,
            op: task.op(),
            target,
            uses: Vec::new(),
            reason: AllowReason::System(task),
        }
    }

    /// Refuses a permit for another operation. The first thing every service method does.
    pub fn require(&self, op: &'static str) -> Result<(), Denied> {
        if self.op == op {
            return Ok(());
        }
        Err(Denied::new(
            DenyCode::WrongOp,
            format!("the permit is for {} and not for {op}", self.op),
        ))
    }

    /// Refuses a permit that was given without asking for `privilege` on the target. For a service
    /// that sees only in the stored object that a change needs more than its operation does.
    pub fn require_also(&self, privilege: Privilege) -> Result<(), Denied> {
        self.require_use(privilege, &self.target)
    }

    pub fn require_use(&self, privilege: Privilege, target: &Target) -> Result<(), Denied> {
        if self
            .uses
            .iter()
            .any(|(right, object)| *right == privilege && object == target)
        {
            return Ok(());
        }
        Err(Denied::new(
            DenyCode::WrongOp,
            format!("the permit for {} does not include {privilege}", self.op),
        ))
    }

    /// `None` for work roostd does on its own.
    pub fn principal(&self) -> Option<&Principal> {
        self.principal.as_ref()
    }

    pub fn op(&self) -> &'static str {
        self.op
    }

    pub fn target(&self) -> &Target {
        &self.target
    }

    /// The VM that the permit is about. Services act on this one and never on an id that is passed
    /// next to the permit.
    pub fn vm(&self) -> Option<VmId> {
        self.target.vm
    }

    pub fn reason(&self) -> &AllowReason {
        &self.reason
    }
}

/// Operations that need a live identity and no privilege.
const OPEN_TO_EVERYONE: &[&str] = &["version.get", "whoami.get", "access.effective"];

/// Operations that revoke a key. The owner of a key may always do that.
const REVOKE_KEY: &[&str] = &["device.delete", "key.revoke", "token.delete"];

/// Decides whether a request may proceed. Anything not explicitly allowed is denied.
///
/// The steps and their order: live principal, guest, root on a node, roles, uses, manager.
#[doc(alias = "access.authorization")]
pub fn authorize(cx: &AuthContext<'_>, req: &AccessRequest<'_>) -> Result<Permit, Denied> {
    let targets = [req.target]
        .into_iter()
        .chain(req.uses.iter().map(|u| u.target));
    if !targets.into_iter().all(|target| target.is_sound(cx.nodes)) {
        return Err(Denied::new(
            DenyCode::NoRole,
            "the target claims a path that does not cover it",
        ));
    }
    let reason = if let Principal::Workload(who) = req.principal {
        workload(cx, who, req)?
    } else {
        caller(cx, req)?
    };
    check_manager(cx, req, &reason)?;
    limits_are_known(cx, req)?;
    Ok(Permit {
        uses: req
            .uses
            .iter()
            .map(|used| (used.privilege, used.target.clone()))
            .collect(),
        ..permit(req.op, req.principal, req.target, reason)
    })
}

/// Whoever changes an object of another manager, or manages objects in the name of a service, needs
/// `managed.override`. Other names are only a tag, but what a service manages is changed as root
/// wrote it down, so somebody who could use its name would hand his own objects to root's file.
fn check_manager(
    cx: &AuthContext<'_>,
    req: &AccessRequest<'_>,
    reason: &AllowReason,
) -> Result<(), Denied> {
    let changes = guards_manager(req.op, req.privilege) && *reason != AllowReason::Owner;
    let creates = req.privilege == Privilege::VmCreate;
    let is_own = |manager: &Manager| {
        req.principal.service().is_some_and(|(name, node)| {
            *name == manager.name && manager.node.is_none_or(|its| its == node)
        })
    };
    let claimed = req
        .manager
        .filter(|manager| (changes || creates) && is_service(&manager.name) && !is_own(manager));
    let managed_by = req.target.managed_by.as_ref();
    let is_of_another = managed_by.is_some() && managed_by != req.manager;
    let denied = match claimed {
        Some(manager) => {
            let detail = format!(
                "only the service {} manages objects as {manager}",
                manager.name
            );
            Denied::new(DenyCode::NoRole, detail)
        }
        None if changes && is_of_another => {
            let of = managed_by.and_then(|manager| cx.nodes.get(&manager.node?));
            let detail = match of {
                Some(node) => format!("the configuration of {} declares this object", node.name),
                None => "another manager looks after this object".to_owned(),
            };
            Denied::new(DenyCode::ManagedByOther, detail)
        }
        None => return Ok(()),
    };
    let rights = Rights::of(cx, req.principal)?.on(cx, req.target);
    if rights.contains(&Privilege::ManagedOverride) {
        return Ok(());
    }
    Err(denied)
}

/// A limit that is ignored is worse than an error. It binds everybody, so this comes after the
/// question who may. What is there can still be seen, started, stopped and deleted.
fn limits_are_known(cx: &AuthContext<'_>, req: &AccessRequest<'_>) -> Result<(), Denied> {
    let uses = req.uses.iter().map(|used| (used.privilege, used.target));
    let unknown = [(req.privilege, req.target)]
        .into_iter()
        .chain(uses)
        .filter_map(|(privilege, target)| Some((target.project.as_ref()?, privilege)))
        .find_map(|(project, privilege)| cx.policy.unknown_limit(project, privilege));
    unknown.map_or(Ok(()), |limit| Err(Denied::needs_update(limit)))
}

/// Decides about the few operations that need no privilege.
pub fn authorize_open(
    cx: &AuthContext<'_>,
    op: &'static str,
    principal: &Principal,
    target: &Target,
) -> Result<Permit, Denied> {
    if !OPEN_TO_EVERYONE.contains(&op) {
        return Err(Denied::new(
            DenyCode::NoRole,
            format!("{op} needs a privilege"),
        ));
    }
    match principal {
        Principal::Workload(who) if op == "access.effective" || !speaks_here(cx, who) => {
            return Err(never(op));
        }
        Principal::Node { node } if !cx.nodes.contains_key(node) => return Err(unknown_node()),
        who => Rights::of(cx, who)?,
    };
    Ok(permit(op, principal, target, AllowReason::AnyPrincipal))
}

/// Decides about `noderpc.lease`, with which a node asks the home node for capacity in the name of a
/// guest. It is the only operation between nodes that is about somebody else, so it takes both:
/// `via` signed the request, and may speak for no guest but its own.
pub fn authorize_lease(
    cx: &AuthContext<'_>,
    via: NodeId,
    who: &WorkloadId,
    grant: Option<&Name>,
) -> Result<Permit, Denied> {
    if !cx.nodes.contains_key(&via) {
        return Err(unknown_node());
    }
    if !who.is_consistent() || who.node != via {
        return Err(Denied::new(
            DenyCode::NotSelf,
            "the node does not run the VM that it speaks for",
        ));
    }
    let (UniqueName { name, .. }, grant) = grant_of(cx, who, grant)?;
    let target = Target::grant(name.clone(), grant.entry.spec.project.clone());
    let reason = AllowReason::Grant { grant: name };
    let principal = Principal::Workload(who.clone());
    Ok(permit("noderpc.lease", &principal, &target, reason))
}

fn permit(op: &'static str, principal: &Principal, target: &Target, reason: AllowReason) -> Permit {
    Permit {
        principal: Some(principal.clone()),
        op,
        target: target.clone(),
        uses: Vec::new(),
        reason,
    }
}

fn never(op: &str) -> Denied {
    Denied::new(DenyCode::GuestNever, format!("no guest may call {op}"))
}

fn unknown_node() -> Denied {
    Denied::new(DenyCode::Revoked, "the node is not in the fleet")
}

/// Whether the guest is one of this node's own.
fn speaks_here(cx: &AuthContext<'_>, who: &WorkloadId) -> bool {
    who.is_consistent() && who.node == cx.me
}

/// Everyone who is not a guest: steps 1, 3, 4 and 5.
fn caller(cx: &AuthContext<'_>, req: &AccessRequest<'_>) -> Result<AllowReason, Denied> {
    let no_role = || {
        Denied::new(
            DenyCode::NoRole,
            format!("no role gives {} here", req.privilege),
        )
    };
    if let Principal::Node { node } = req.principal {
        if !cx.nodes.contains_key(node) {
            return Err(unknown_node());
        }
        return if req.privilege == Privilege::NodeRpc && req.uses.is_empty() {
            Ok(AllowReason::NodeRpc)
        } else {
            Err(no_role())
        };
    }
    let rights = Rights::of(cx, req.principal)?;
    let reason = (rights.reason(cx, req.privilege, req.target))
        .or_else(|| owns_key(cx, &rights, req).then_some(AllowReason::Owner))
        .ok_or_else(no_role)?;
    uses_allowed(cx, &rights, req)?;
    if let Some(demand) = req.demand {
        demand.is_covered_by(req.uses)?;
        if demand.delegate.is_some() {
            return Err(Denied::new(
                DenyCode::Escalation,
                "only a guest can pass a grant on; bind a grant to the VM instead",
            ));
        }
    }
    Ok(reason)
}

fn uses_allowed(
    cx: &AuthContext<'_>,
    rights: &Rights,
    req: &AccessRequest<'_>,
) -> Result<(), Denied> {
    let denied =
        (req.uses.iter()).position(|used| !rights.on(cx, used.target).contains(&used.privilege));
    denied.map_or(Ok(()), |index| Err(use_denied(index, req.uses)))
}

fn use_denied(index: usize, uses: &[Use<'_>]) -> Denied {
    let what = uses.get(index).map_or_else(String::new, |used| {
        format!("{} on {} is not allowed", used.privilege, used.target.own)
    });
    Denied::new(DenyCode::UseDenied { index }, what)
}

/// A user may always see and revoke its own keys, for example those of a lost device.
fn owns_key(cx: &AuthContext<'_>, rights: &Rights, req: &AccessRequest<'_>) -> bool {
    let Principal::User { user, .. } = req.principal else {
        return false;
    };
    let asks = match req.privilege {
        Privilege::KeyRead => true,
        Privilege::KeyManage => REVOKE_KEY.contains(&req.op),
        _ => false,
    };
    let within_ceiling = match rights {
        Rights::Held { ceiling, .. } => {
            (ceiling.as_ref()).is_none_or(|ceiling| ceiling.contains(&req.privilege))
        }
        Rights::Everything | Rights::OwnNode(_) => false,
    };
    if !asks || !within_ceiling || req.target.kind != TargetKind::Key {
        return false;
    }
    let policy = cx.policy;
    let owner = match &req.target.object {
        Some(ObjectRef::Policy {
            kind: PolicyKind::Device,
            name,
        }) => policy.devices.get(name).map(|device| &device.spec.user),
        Some(ObjectRef::Policy {
            kind: PolicyKind::Token,
            name,
        }) => policy.tokens.get(name).map(|token| &token.spec.owner),
        Some(ObjectRef::Key(SignerId::Device(id))) => {
            policy.device(id).map(|(_, key)| &key.spec.user)
        }
        Some(ObjectRef::Key(SignerId::Token(id))) => {
            policy.token(id).map(|(_, key)| &key.spec.owner)
        }
        _ => None,
    };
    owner == Some(user)
}

/// Step 2: guests.
fn workload(
    cx: &AuthContext<'_>,
    who: &WorkloadId,
    req: &AccessRequest<'_>,
) -> Result<AllowReason, Denied> {
    if !who.is_consistent() {
        return Err(Denied::new(
            DenyCode::NotSelf,
            "the caller is not the VM that its chain names",
        ));
    }
    match req.guest {
        GuestExposure::Never => Err(never(req.op)),
        GuestExposure::SelfOnly => about_itself(cx, who, req).map(|()| AllowReason::SelfAccess),
        GuestExposure::Granted if !GUEST_GRANTABLE.contains(&req.privilege) => Err(never(req.op)),
        GuestExposure::Granted => {
            let grant = match (&req.target.chain, req.privilege) {
                (Some(_), _) => descendant(cx, who, req)?,
                (None, Privilege::VmCreate) if req.target.vm.is_none() => new_child(cx, who, req)?,
                (None, _) => return Err(not_owned()),
            };
            Ok(AllowReason::Grant { grant })
        }
    }
}

fn not_owned() -> Denied {
    Denied::new(DenyCode::NotOwned, "the caller did not create this VM")
}

fn no_grant(detail: impl Into<String>) -> Denied {
    Denied::new(DenyCode::NoGrant, detail)
}

fn about_itself(
    cx: &AuthContext<'_>,
    who: &WorkloadId,
    req: &AccessRequest<'_>,
) -> Result<(), Denied> {
    let target = req.target;
    let itself = speaks_here(cx, who)
        && target.kind == TargetKind::Workload
        && target.vm == Some(who.vm)
        && target.node == Some(who.node)
        && target.incarnation == Some(who.incarnation);
    if !itself {
        return Err(Denied::new(
            DenyCode::NotSelf,
            "a guest may ask only about itself, while it runs",
        ));
    }
    if !req.uses.is_empty() {
        return Err(use_denied(0, req.uses));
    }
    match req.privilege {
        Privilege::SelfRead | Privilege::SelfWrite => Ok(()),
        Privilege::SelfDelete if target.temporary => Ok(()),
        Privilege::SelfDelete => Err(Denied::new(
            DenyCode::GuestNever,
            "only an ephemeral VM may delete itself",
        )),
        _ => Err(never(req.op)),
    }
}

/// A grant that exists, has not expired and is bound to one of the VMs.
fn live_grant<'a>(
    cx: &AuthContext<'a>,
    grant: &UniqueName,
    holders: &[OwnerLink],
) -> Result<&'a GrantEntry, Denied> {
    let same = cx.policy.find(PolicyKind::Grant, grant);
    same.map_err(|error| no_grant(error.to_string()))?;
    let name = &grant.name;
    let grant = (cx.policy.grants.get(name)).ok_or_else(|| no_grant("the grant is gone"))?;
    if cx.policy.gives_nothing(PolicyKind::Grant, name) {
        return Err(Denied::needs_update(format_args!("the grant {name}")));
    }
    if grant.entry.spec.expires_at.is_some_and(|end| end <= cx.now) {
        return Err(no_grant("the grant has expired"));
    }
    let bound = &grant.resolved.bound;
    if !(holders.iter()).any(|link| bound.get(&link.vm) == Some(&link.node)) {
        return Err(no_grant("the grant is not bound to the caller"));
    }
    Ok(grant)
}

/// The grant under which a guest may create VMs. A child has its parent's grant, if the parent
/// passed it on; only the home node knows whether it did.
pub fn grant_of<'a>(
    cx: &AuthContext<'a>,
    who: &WorkloadId,
    named: Option<&Name>,
) -> Result<(UniqueName, &'a GrantEntry), Denied> {
    let holders = who.chain.links();
    let passed_on = |grant: &UniqueName| {
        (holders.iter().skip(1)).all(|link| link.grant.as_ref() == Some(grant))
    };
    let mut live = (cx.policy.grants.keys())
        .filter(|name| named.is_none_or(|named| named == *name))
        .filter_map(|name| cx.policy.unique(PolicyKind::Grant, name))
        .filter(passed_on)
        .filter_map(|grant| Some((live_grant(cx, &grant, holders).ok()?, grant)))
        .map(|(entry, grant)| (grant, entry));
    match (live.next(), live.next()) {
        (Some(grant), None) => Ok(grant),
        (None, _) => Err(no_grant("no live grant is bound to the caller")),
        (Some(_), Some(_)) => Err(no_grant(
            "several grants are bound to the caller, which can only use one; unbind the others",
        )),
    }
}

/// The privileges that a guest has over a VM below it, and the grant they come from.
fn over_descendant<'a>(
    cx: &AuthContext<'_>,
    who: &WorkloadId,
    target: &'a Target,
) -> Result<(&'a UniqueName, PrivilegeSet), Denied> {
    let chain = target.chain.as_ref().ok_or_else(not_owned)?;
    let this = chain.this();
    if !who.is_consistent() || target.vm != Some(this.vm) || target.node != Some(this.node) {
        return Err(not_owned());
    }
    let (upper, lower) = chain
        .split_below(&who.vm, &who.node)
        .ok_or_else(not_owned)?;
    let link = lower.first().ok_or_else(not_owned)?;
    let which = link.grant.as_ref().ok_or_else(not_owned)?;
    let grant = live_grant(cx, which, upper)?;
    let project = &grant.entry.spec.project;
    if target.project.as_ref() != Some(project) || !target.is_in_its_project(cx.policy) {
        return Err(no_grant("the VM is not in the grant's project"));
    }
    let both = (grant.entry.spec.privileges.intersection(&link.privileges))
        .copied()
        .collect();
    Ok((which, both))
}

/// Step 2a: a VM that the caller created, or one further down.
fn descendant(
    cx: &AuthContext<'_>,
    who: &WorkloadId,
    req: &AccessRequest<'_>,
) -> Result<Name, Denied> {
    let (UniqueName { name, .. }, privileges) = over_descendant(cx, who, req.target)?;
    if !privileges.contains(&req.privilege) {
        return Err(no_grant(format!(
            "the grant does not give {}",
            req.privilege
        )));
    }
    if !req.uses.is_empty() {
        return Err(use_denied(0, req.uses));
    }
    author_can(cx, &cx.policy.grants[name], req)?;
    Ok(name.clone())
}

/// Step 2b: a VM that does not exist yet. The home node decides again when it leases capacity.
fn new_child(
    cx: &AuthContext<'_>,
    who: &WorkloadId,
    req: &AccessRequest<'_>,
) -> Result<Name, Denied> {
    let (UniqueName { name, .. }, grant) = grant_of(cx, who, req.grant)?;
    let spec = &grant.entry.spec;
    if !spec.privileges.contains(&req.privilege) {
        return Err(no_grant(format!(
            "the grant does not give {}",
            req.privilege
        )));
    }
    if req.target.project.as_ref() != Some(&spec.project) {
        return Err(no_grant("the grant is for another project"));
    }
    let demand = req
        .demand
        .ok_or_else(|| no_grant("the request does not say what it needs"))?;
    demand.fits(cx, grant, &spec.ceilings, &spec.privileges, &who.node)?;
    demand.is_covered_by(req.uses)?;
    let allowed = |used: &Use<'_>| match (used.privilege, &used.target.own) {
        (Privilege::ImageUse, ScopePath::Image(image)) => spec.ceilings.images.contains(image),
        (Privilege::StorageUse, ScopePath::Storage(pool)) => spec.ceilings.storage.contains(pool),
        (Privilege::NetworkUse, _) => {
            used.target.kind == TargetKind::Network
                && used.target.project.as_ref() == Some(&spec.project)
        }
        // Ports that are open to everybody need it too. The demand has been refused if it has any.
        (Privilege::NetworkExpose, _) => {
            spec.ceilings.reach == Reach::All
                && used.target.kind == TargetKind::Network
                && used.target.project.as_ref() == Some(&spec.project)
        }
        (Privilege::VmNest, _) => {
            spec.ceilings.nested && used.target.project.as_ref() == Some(&spec.project)
        }
        (Privilege::VmPersist, _) => {
            spec.ceilings.persistent && used.target.project.as_ref() == Some(&spec.project)
        }
        (Privilege::NodeTarget, _) => {
            used.target.kind == TargetKind::Node
                && (used.target.node).is_some_and(|node| demand.nodes.contains(&node))
        }
        _ => false,
    };
    if let Some(index) = req.uses.iter().position(|used| !allowed(used)) {
        return Err(use_denied(index, req.uses));
    }
    author_can(cx, grant, req)?;
    Ok(name)
}

/// Step 2c: nobody can do through a guest what they could not do themselves.
fn author_can(
    cx: &AuthContext<'_>,
    grant: &GrantEntry,
    req: &AccessRequest<'_>,
) -> Result<(), Denied> {
    let lost = |why: String| Denied::new(DenyCode::CreatorLost, why);
    let rights = Rights::of_creator(cx, &grant.resolved.creator)
        .map_err(|denied| lost(format!("the author of the grant: {denied}")))?;
    if !rights.on(cx, req.target).contains(&req.privilege) {
        return Err(lost(format!(
            "the author of the grant no longer has {}",
            req.privilege
        )));
    }
    uses_allowed(cx, &rights, req)
        .map_err(|denied| lost(format!("the author of the grant: {denied}")))
}

/// The privileges a principal holds on a target.
pub fn effective_on(cx: &AuthContext<'_>, who: &Principal, target: &Target) -> PrivilegeSet {
    match who {
        Principal::Workload(guest) if guest.is_consistent() => {
            let itself = target.vm == Some(guest.vm) && target.node == Some(guest.node);
            if itself {
                return [Privilege::SelfRead, Privilege::SelfWrite].into();
            }
            over_descendant(cx, guest, target)
                .map_or_else(|_| PrivilegeSet::new(), |(_, held)| held)
        }
        Principal::Node { node } if cx.nodes.contains_key(node) => [Privilege::NodeRpc].into(),
        who => Rights::of(cx, who).map_or_else(|_| PrivilegeSet::new(), |held| held.on(cx, target)),
    }
}

/// The privileges a principal holds at a path. A path alone does not say which project a VM is in
/// or which node has a storage pool, so [`effective_on`] can find more.
pub fn effective(cx: &AuthContext<'_>, who: &Principal, path: &ScopePath) -> PrivilegeSet {
    effective_on(cx, who, &Target::at(path, cx.nodes))
}

/// What somebody else may do at a path, whichever credential they use. Fails if they do not exist.
pub fn effective_of(
    cx: &AuthContext<'_>,
    who: &Subject,
    path: &ScopePath,
) -> Result<PrivilegeSet, Denied> {
    let rights = Rights::of_subject(cx, who)?;
    Ok(rights.on(cx, &Target::at(path, cx.nodes)))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use proptest::prelude::*;
    use roost_types::ObjectId;

    use super::*;
    use crate::{
        BuiltinRole, CONVERGER, Ceilings, DelegateSpec, NodeCeiling, PolicyKind, PolicySpec,
        SignerId, Subject,
        testing::{
            NOW, World, chain, creator, demand, device_id, grant, guest, incarnation, link, name,
            node, on_device, project, root_on, token_id, user, vm,
        },
    };

    fn vm_in(called: &str, of: u8, on: u8) -> Target {
        Target::vm(vm(of), node(on), project(called), chain(&[(of, on)]))
    }

    /// VM `links.last()` of the grant's project.
    fn child(links: &[(u8, u8)]) -> Target {
        let &(of, on) = links.last().unwrap();
        Target::vm(vm(of), node(on), project("lab"), chain(links))
    }

    struct Ask {
        op: &'static str,
        privilege: Privilege,
        guest: GuestExposure,
        principal: Principal,
        target: Target,
        uses: Vec<(Privilege, Target)>,
        demand: Option<Demand>,
        grant: Option<Name>,
        manager: Option<Manager>,
    }

    impl Ask {
        fn new(principal: Principal, privilege: Privilege, target: Target) -> Self {
            Self {
                op: "test.op",
                privilege,
                guest: GuestExposure::Granted,
                principal,
                target,
                uses: Vec::new(),
                demand: None,
                grant: None,
                manager: None,
            }
        }

        fn create(principal: Principal, demand: Demand) -> Self {
            let world = World::new();
            let on = demand.nodes[0];
            let mut uses = vec![(Privilege::NetworkUse, Target::network(name("lab"), on))];
            uses.extend(
                (demand.images.keys())
                    .map(|image| (Privilege::ImageUse, Target::image(image.clone(), on))),
            );
            uses.extend((demand.storage.iter()).map(|pool| {
                (
                    Privilege::StorageUse,
                    Target::storage(pool.clone(), on, &world.nodes),
                )
            }));
            uses.extend(
                (demand.nodes.iter())
                    .map(|node| (Privilege::NodeTarget, Target::node(*node, &world.nodes))),
            );
            Self {
                uses,
                demand: Some(demand),
                ..Self::new(
                    principal,
                    Privilege::VmCreate,
                    Target::new_vm(name("lab"), on),
                )
            }
        }

        fn decide(&self, world: &World) -> Result<Permit, DenyCode> {
            let uses: Vec<_> = (self.uses.iter())
                .map(|(privilege, target)| Use {
                    privilege: *privilege,
                    target,
                })
                .collect();
            let request = AccessRequest {
                op: self.op,
                privilege: self.privilege,
                guest: self.guest,
                principal: &self.principal,
                target: &self.target,
                uses: &uses,
                demand: self.demand.as_ref(),
                grant: self.grant.as_ref(),
                manager: self.manager.as_ref(),
            };
            authorize(&world.cx(), &request).map_err(|denied| denied.code)
        }
    }

    fn ci() -> Principal {
        Principal::Token {
            id: token_id("ci"),
            name: name("ci"),
            owner: name("bob"),
        }
    }

    fn parent() -> Principal {
        Principal::Workload(guest(&[(1, 1)]))
    }

    fn read(principal: Principal, target: Target) -> Ask {
        Ask::new(principal, Privilege::VmRead, target)
    }

    fn itself(temporary: bool) -> Target {
        Target::workload(vm(1), node(1), Some(incarnation(1)), temporary)
    }

    fn ceiling(field: &str) -> DenyCode {
        DenyCode::CeilingExceeded {
            field: field.to_owned(),
        }
    }

    #[test]
    fn everyone_gets_what_their_role_gives() {
        let world = World::new();
        let lab = || vm_in("lab", 7, 1);
        let acl = |entry| AllowReason::Acl { entry: name(entry) };
        for (ask, reason) in [
            (read(on_device("alice"), lab()), acl("admins")),
            (read(on_device("bob"), lab()), acl("lab-bob")),
            (read(ci(), lab()), acl("lab-bob")),
            (read(root_on(1), lab()), AllowReason::LocalAdmin),
            (Ask::create(on_device("alice"), demand()), acl("admins")),
            (
                read(parent(), child(&[(1, 1), (2, 1)])),
                AllowReason::Grant {
                    grant: name("agents"),
                },
            ),
            (
                Ask::create(parent(), demand()),
                AllowReason::Grant {
                    grant: name("agents"),
                },
            ),
            (
                Ask::new(
                    Principal::Node { node: node(2) },
                    Privilege::NodeRpc,
                    Target::fleet(),
                ),
                AllowReason::NodeRpc,
            ),
        ] {
            let permit = ask.decide(&world).unwrap();
            assert_eq!(*permit.reason(), reason);
            assert_eq!(permit.principal(), Some(&ask.principal));
            assert_eq!(permit.target(), &ask.target);
        }
    }

    #[test]
    fn a_permit_includes_only_what_was_asked_for() {
        let world = World::new();
        let (web, db) = (vm_in("lab", 7, 1), vm_in("lab", 8, 1));
        let ask = |uses| Ask {
            uses,
            ..Ask::new(on_device("bob"), Privilege::VmConfigure, web.clone())
        };
        let keys = Privilege::VmCredentials;
        let permit = ask(vec![(keys, web.clone())]).decide(&world).unwrap();
        assert_eq!(permit.require_also(keys), Ok(()));
        assert!(permit.require_use(keys, &db).is_err());
        let permit = ask(vec![(keys, db.clone())]).decide(&world).unwrap();
        assert_eq!(permit.require_use(keys, &db), Ok(()));
        assert!(permit.require_use(Privilege::VmExec, &db).is_err());
        // Bob has it, but nobody asked; or it was about another VM.
        for uses in [
            vec![],
            vec![(keys, db)],
            vec![(Privilege::VmExec, web.clone())],
        ] {
            let permit = ask(uses).decide(&world).unwrap();
            let refused = permit.require_also(keys).unwrap_err();
            assert_eq!(refused.code, DenyCode::WrongOp);
        }
    }

    /// Ids are guessed one by one, so both answers have to be the same to the last letter.
    #[test]
    fn a_vm_of_somebody_else_looks_like_none() {
        let world = World::new();
        let ask = |principal: &Principal, target: &Target| {
            let request = AccessRequest {
                op: "vm.get",
                privilege: Privilege::VmRead,
                guest: GuestExposure::Granted,
                principal,
                target,
                uses: &[],
                demand: None,
                grant: None,
                manager: None,
            };
            authorize(&world.cx(), &request)
        };
        let missing = Target::missing_vm(vm(8), node(1));
        for (who, foreign) in [
            (on_device("bob"), vm_in("default", 7, 1)),
            (parent(), vm_in("lab", 7, 1)),
        ] {
            let denied = ask(&who, &missing).unwrap_err();
            assert_eq!(ask(&who, &foreign), Err(denied));
        }
        assert!(ask(&on_device("alice"), &missing).is_ok());
    }

    /// The same for the names of grants. Rights in some project do not show which ones exist.
    #[test]
    fn a_grant_of_another_project_looks_like_none() {
        let world = World::new();
        let ask = |of: &str, target: &Target| {
            let request = AccessRequest {
                op: "grant.get",
                privilege: Privilege::GrantRead,
                guest: GuestExposure::Never,
                principal: &on_device(of),
                target,
                uses: &[],
                demand: None,
                grant: None,
                manager: None,
            };
            authorize(&world.cx(), &request)
        };
        let foreign = Target::grant(name("ci"), name("yard"));
        let missing = Target::missing_grant(Some(name("ci")));
        let denied = ask("bob", &missing).unwrap_err();
        assert_eq!(ask("bob", &foreign), Err(denied));
        assert!(ask("bob", &Target::grant(name("ci"), name("lab"))).is_ok());
        assert!(ask("alice", &missing).is_ok());
    }

    #[test]
    fn a_node_asks_for_capacity_for_its_own_guests_only() {
        let world = World::new();
        let ask = |via, links: &[(u8, u8)]| {
            let permit = authorize_lease(&world.cx(), node(via), &guest(links), None);
            permit.map_err(|denied| denied.code)
        };
        let permit = ask(1, &[(1, 1)]).unwrap();
        assert!(permit.require("noderpc.lease").is_ok());
        assert_eq!(permit.principal(), Some(&parent()));
        assert_eq!(permit.target().project, Some(name("lab")));

        assert_eq!(ask(2, &[(1, 1)]), Err(DenyCode::NotSelf));
        assert_eq!(ask(9, &[(1, 9)]), Err(DenyCode::Revoked));
        assert_eq!(ask(2, &[(7, 2)]), Err(DenyCode::NoGrant));
        let mut forged = guest(&[(1, 1)]);
        forged.node = node(2);
        let forged = authorize_lease(&world.cx(), node(2), &forged, None);
        assert_eq!(forged.unwrap_err().code, DenyCode::NotSelf);
    }

    #[test]
    fn what_somebody_else_may_do_is_what_they_get() {
        let world = World::new();
        let lab = ScopePath::Project(name("lab"));
        for who in ["alice", "bob", "eve"] {
            let own = effective(&world.cx(), &on_device(who), &lab);
            assert_eq!(
                effective_of(&world.cx(), &user(who), &lab),
                Ok(own),
                "{who}"
            );
        }
        let ci = Subject::Token(name("ci"));
        assert!(!effective_of(&world.cx(), &ci, &lab).unwrap().is_empty());
        for nobody in [user("mallory"), Subject::Token(name("cd"))] {
            assert!(effective_of(&world.cx(), &nobody, &lab).is_err());
        }
    }

    #[test]
    fn every_reason_to_deny_is_reached() {
        let lab = || vm_in("lab", 7, 1);
        let world = World::new();
        let changed = |change: &dyn Fn(&mut World)| {
            let mut world = World::new();
            change(&mut world);
            world
        };
        let edit_grant = |change: &dyn Fn(&mut GrantEntry)| {
            changed(&|world| change(world.policy.grants.get_mut(&name("agents")).unwrap()))
        };
        let mine = || child(&[(1, 1), (2, 1)]);
        let with = |ask: Ask, change: &dyn Fn(&mut Ask)| {
            let mut ask = ask;
            change(&mut ask);
            ask
        };
        let needs = |change: &dyn Fn(&mut Demand)| {
            let mut demand = demand();
            change(&mut demand);
            Ask::create(parent(), demand)
        };
        let expose = |ask: &mut Ask| {
            let network = Target::network(name("lab"), node(1));
            ask.uses.push((Privilege::NetworkExpose, network));
        };
        let without = |by: Principal, forgotten| {
            with(Ask::create(by, demand()), &|ask| {
                ask.uses.retain(|(privilege, _)| *privilege != forgotten);
            })
        };
        let about = |target: Target, privilege| {
            with(Ask::new(parent(), privilege, target), &|ask| {
                ask.guest = GuestExposure::SelfOnly
            })
        };

        let cases: Vec<(&str, World, Ask, DenyCode)> = vec![
            (
                "no role",
                world.clone(),
                read(on_device("eve"), lab()),
                DenyCode::NoRole,
            ),
            (
                "another project",
                world.clone(),
                read(on_device("bob"), vm_in("default", 7, 1)),
                DenyCode::NoRole,
            ),
            (
                "a token has less than its owner",
                world.clone(),
                Ask::new(ci(), Privilege::VmPower, lab()),
                DenyCode::NoRole,
            ),
            (
                "root on another node",
                World {
                    me: node(2),
                    ..world.clone()
                },
                read(root_on(3), vm_in("lab", 7, 2)),
                DenyCode::NoRole,
            ),
            (
                "root on a node that asks another node about its own VM",
                World {
                    me: node(2),
                    ..world.clone()
                },
                read(root_on(3), vm_in("lab", 7, 3)),
                DenyCode::NoRole,
            ),
            (
                "root on a node that is not the home changes no policy",
                World {
                    me: node(2),
                    ..world.clone()
                },
                Ask::new(root_on(2), Privilege::AccessModify, Target::access(None)),
                DenyCode::NoRole,
            ),
            (
                "a node outside of node RPC",
                world.clone(),
                read(Principal::Node { node: node(2) }, lab()),
                DenyCode::NoRole,
            ),
            (
                "a node that asks for the rights of somebody else",
                world.clone(),
                with(
                    Ask::new(
                        Principal::Node { node: node(2) },
                        Privilege::NodeRpc,
                        Target::fleet(),
                    ),
                    &|ask| ask.uses = vec![(Privilege::VmRead, lab())],
                ),
                DenyCode::NoRole,
            ),
            (
                "a target with a path that does not cover it",
                world.clone(),
                with(read(on_device("bob"), vm_in("default", 7, 1)), &|ask| {
                    ask.target.paths.push("/projects/lab".parse().unwrap());
                }),
                DenyCode::NoRole,
            ),
            (
                "an operation closed to guests",
                world.clone(),
                with(read(parent(), mine()), &|ask| {
                    ask.guest = GuestExposure::Never
                }),
                DenyCode::GuestNever,
            ),
            (
                "a privilege that no grant can give",
                world.clone(),
                Ask::new(parent(), Privilege::VmConfigure, mine()),
                DenyCode::GuestNever,
            ),
            (
                "a pet cannot delete itself",
                world.clone(),
                about(itself(false), Privilege::SelfDelete),
                DenyCode::GuestNever,
            ),
            (
                "somebody else's VM",
                world.clone(),
                read(parent(), lab()),
                DenyCode::NotOwned,
            ),
            (
                "the caller itself",
                world.clone(),
                read(parent(), child(&[(1, 1)])),
                DenyCode::NotOwned,
            ),
            (
                "the same VM id on another node",
                world.clone(),
                read(Principal::Workload(guest(&[(1, 2)])), mine()),
                DenyCode::NotOwned,
            ),
            (
                "a target that is not the end of its chain",
                world.clone(),
                with(read(parent(), mine()), &|ask| ask.target.vm = Some(vm(9))),
                DenyCode::NoRole,
            ),
            (
                "a VM with the chain of another one",
                world.clone(),
                read(
                    parent(),
                    Target::vm(vm(9), node(1), project("lab"), chain(&[(1, 1), (2, 1)])),
                ),
                DenyCode::NotOwned,
            ),
            (
                "a VM with a chain that ends on another node",
                world.clone(),
                read(
                    parent(),
                    Target::vm(vm(2), node(2), project("lab"), chain(&[(1, 1), (2, 1)])),
                ),
                DenyCode::NotOwned,
            ),
            (
                "the guest's namesake on another node",
                world.clone(),
                about(
                    Target::workload(vm(1), node(2), Some(incarnation(1)), true),
                    Privilege::SelfRead,
                ),
                DenyCode::NotSelf,
            ),
            (
                "another VM's own data",
                world.clone(),
                about(
                    Target::workload(vm(2), node(1), Some(incarnation(1)), true),
                    Privilege::SelfRead,
                ),
                DenyCode::NotSelf,
            ),
            (
                "an earlier run of the VM",
                world.clone(),
                about(
                    Target::workload(vm(1), node(1), Some(incarnation(2)), true),
                    Privilege::SelfRead,
                ),
                DenyCode::NotSelf,
            ),
            (
                "a caller whose chain names another VM",
                world.clone(),
                with(read(parent(), mine()), &|ask| {
                    let Principal::Workload(who) = &mut ask.principal else {
                        unreachable!()
                    };
                    who.chain = chain(&[(5, 1)]);
                }),
                DenyCode::NotSelf,
            ),
            (
                "a deleted grant",
                changed(&|world| world.policy.delete(PolicyKind::Grant, &name("agents"))),
                read(parent(), mine()),
                DenyCode::NoGrant,
            ),
            (
                "an expired grant",
                edit_grant(&|grant| grant.entry.spec.expires_at = Some(NOW)),
                read(parent(), mine()),
                DenyCode::NoGrant,
            ),
            (
                "an unbound grant",
                edit_grant(&|grant| grant.resolved.bound.clear()),
                read(parent(), mine()),
                DenyCode::NoGrant,
            ),
            (
                "a privilege that the grant lost",
                edit_grant(&|grant| {
                    grant
                        .entry
                        .spec
                        .privileges
                        .retain(|p| *p != Privilege::VmExec)
                }),
                Ask::new(parent(), Privilege::VmExec, mine()),
                DenyCode::NoGrant,
            ),
            (
                "a privilege that the child was created without",
                world.clone(),
                Ask::new(parent(), Privilege::VmExec, {
                    let link = OwnerLink {
                        privileges: [Privilege::VmRead].into(),
                        ..link(2, 1)
                    };
                    let chain = chain(&[(1, 1)]).child(link).unwrap();
                    Target::vm(vm(2), node(1), project("lab"), chain)
                }),
                DenyCode::NoGrant,
            ),
            (
                "a child of the grant that had the name before",
                changed(&|world| {
                    world.policy.delete(PolicyKind::Grant, &name("agents"));
                    world.put("agents", grant(creator(user("alice"))));
                }),
                read(parent(), mine()),
                DenyCode::NoGrant,
            ),
            (
                "creation with what the grant before passed on",
                changed(&|world| {
                    world.policy.delete(PolicyKind::Grant, &name("agents"));
                    world.put("agents", grant(creator(user("alice"))));
                }),
                Ask::create(Principal::Workload(guest(&[(1, 1), (2, 1)])), demand()),
                DenyCode::NoGrant,
            ),
            (
                "a child in a project that the grant left",
                edit_grant(&|grant| grant.entry.spec.project = name("default")),
                read(parent(), mine()),
                DenyCode::NoGrant,
            ),
            (
                "creation without a grant",
                world.clone(),
                Ask::create(Principal::Workload(guest(&[(8, 1)])), demand()),
                DenyCode::NoGrant,
            ),
            (
                "creation in another project",
                world.clone(),
                with(Ask::create(parent(), demand()), &|ask| {
                    ask.target = Target::new_vm(name("default"), node(1));
                }),
                DenyCode::NoGrant,
            ),
            (
                "a disabled author",
                changed(&|world| {
                    world
                        .policy
                        .users
                        .get_mut(&name("alice"))
                        .unwrap()
                        .spec
                        .disabled = true;
                }),
                read(parent(), mine()),
                DenyCode::CreatorLost,
            ),
            (
                "a demoted author",
                changed(&|world| world.allow("admins", "/", user("alice"), "viewer")),
                Ask::new(parent(), Privilege::VmExec, mine()),
                DenyCode::CreatorLost,
            ),
            (
                "an author who may not use the image",
                changed(&|world| world.put("agents", grant(creator(user("bob"))))),
                Ask::create(parent(), demand()),
                DenyCode::CreatorLost,
            ),
            (
                "a grant for no VMs",
                edit_grant(&|grant| grant.entry.spec.ceilings.max_vms = 0),
                needs(&|_| {}),
                ceiling("maxVms"),
            ),
            (
                "too many cpus",
                world.clone(),
                needs(&|d| d.vcpus = 3),
                ceiling("vmVcpus"),
            ),
            (
                "too large a part of busy cpus",
                world.clone(),
                needs(&|d| d.cpu_weight = 101),
                ceiling("vmCpuWeight"),
            ),
            (
                "too much memory",
                world.clone(),
                needs(&|d| d.memory.0 = 5000),
                ceiling("vmMemory"),
            ),
            (
                "too much disk",
                world.clone(),
                needs(&|d| d.disk.0 = 21),
                ceiling("vmDisk"),
            ),
            (
                "no end",
                world.clone(),
                needs(&|d| d.ttl_seconds = None),
                ceiling("persistent"),
            ),
            (
                "too long",
                world.clone(),
                needs(&|d| d.ttl_seconds = Some(3601)),
                ceiling("maxTtlSeconds"),
            ),
            (
                "another image",
                world.clone(),
                needs(&|d| d.images = [(name("other"), crate::testing::debian())].into()),
                ceiling("images"),
            ),
            (
                "an image name that now means something else",
                world.clone(),
                needs(&|d| d.images = [(name("debian"), roost_types::Sha256::of(b"evil"))].into()),
                ceiling("images"),
            ),
            (
                "another network",
                world.clone(),
                needs(&|d| d.networks = ["lan".parse().unwrap()].into()),
                ceiling("networks"),
            ),
            (
                "another pool",
                world.clone(),
                needs(&|d| d.storage = [name("fast")].into()),
                ceiling("storage"),
            ),
            (
                "too many forwards",
                world.clone(),
                needs(&|d| d.host_forwards = 2),
                ceiling("hostForwards"),
            ),
            (
                "a forward to the outside",
                world.clone(),
                needs(&|d| d.exposes = true),
                ceiling("exposes"),
            ),
            (
                "VMs in the VM",
                world.clone(),
                needs(&|d| d.nested = true),
                ceiling("nested"),
            ),
            (
                "VMs in the VM, of an author who may not allow them",
                {
                    let mut world = edit_grant(&|grant| {
                        grant.entry.spec.ceilings.nested = true;
                        grant.resolved.creator = creator(user("bob"));
                    });
                    world.allow("bob", "/", user("bob"), "operator");
                    world
                },
                with(needs(&|d| d.nested = true), &|ask| {
                    ask.uses
                        .push((Privilege::VmNest, Target::new_vm(name("lab"), node(1))));
                }),
                DenyCode::CreatorLost,
            ),
            (
                "no end, of an author who may not keep a VM",
                {
                    let mut world = edit_grant(&|grant| {
                        grant.entry.spec.ceilings.persistent = true;
                        grant.resolved.creator = creator(user("bob"));
                    });
                    let privileges = BuiltinRole::Operator.privileges().into_iter();
                    let most = privileges.filter(|right| *right != Privilege::VmPersist);
                    world.role("temporary", &most.collect::<Vec<_>>());
                    world.policy.delete(PolicyKind::Acl, &name("lab-bob"));
                    world.allow("bob", "/", user("bob"), "temporary");
                    world
                },
                with(needs(&|d| d.ttl_seconds = None), &|ask| {
                    ask.uses
                        .push((Privilege::VmPersist, Target::new_vm(name("lab"), node(1))));
                }),
                DenyCode::CreatorLost,
            ),
            (
                "to keep a VM that has an end, as somebody asked for it all the same",
                world.clone(),
                with(needs(&|_| {}), &|ask| {
                    ask.uses
                        .push((Privilege::VmPersist, Target::new_vm(name("lab"), node(1))));
                }),
                DenyCode::UseDenied { index: 4 },
            ),
            (
                "a guest of its own in the local network",
                world.clone(),
                needs(&|d| d.reach = Reach::Lan),
                ceiling("reach"),
            ),
            (
                "a port for everybody, where only the way out is open",
                edit_grant(&|grant| grant.entry.spec.ceilings.reach = Reach::All),
                with(needs(&|d| d.exposes = true), &expose),
                ceiling("exposes"),
            ),
            (
                "the host itself, of an author who may not open it",
                {
                    let mut world = edit_grant(&|grant| {
                        grant.entry.spec.ceilings.reach = Reach::All;
                        grant.resolved.creator = creator(user("bob"));
                    });
                    world.allow("bob", "/", user("bob"), "operator");
                    world
                },
                with(needs(&|d| d.reach = Reach::All), &expose),
                DenyCode::CreatorLost,
            ),
            (
                "another node",
                world.clone(),
                needs(&|d| d.nodes = vec![node(1), node(3)]),
                ceiling("nodes"),
            ),
            (
                "no node at all",
                world.clone(),
                with(needs(&|_| {}), &|ask| {
                    ask.demand.as_mut().unwrap().nodes.clear();
                }),
                ceiling("nodes"),
            ),
            (
                "another node than the parent's",
                edit_grant(&|grant| grant.entry.spec.ceilings.nodes = NodeCeiling::Host),
                needs(&|d| d.nodes = vec![node(2)]),
                ceiling("nodes"),
            ),
            (
                "passing on more than it has",
                world.clone(),
                needs(&|d| {
                    let mut ceilings = crate::testing::ceilings_of(&World::new());
                    ceilings.max_depth = 2;
                    d.delegate = Some(DelegateSpec {
                        ceilings,
                        ..Default::default()
                    });
                }),
                ceiling("delegate.ceilings"),
            ),
            (
                "passing on a privilege it lacks",
                edit_grant(&|grant| {
                    grant
                        .entry
                        .spec
                        .privileges
                        .retain(|p| *p != Privilege::VmExec)
                }),
                needs(&|d| {
                    d.delegate = Some(DelegateSpec {
                        privileges: [Privilege::VmExec].into(),
                        ceilings: Ceilings {
                            nodes: NodeCeiling::Named(BTreeSet::new()),
                            ..Ceilings::default_deny()
                        },
                    });
                }),
                ceiling("delegate.privileges"),
            ),
            (
                "an image that the caller may not use",
                world.clone(),
                with(read(on_device("bob"), lab()), &|ask| {
                    ask.uses = vec![
                        (Privilege::VmPower, vm_in("lab", 7, 1)),
                        (Privilege::ImageUse, Target::image(name("debian"), node(1))),
                    ];
                }),
                DenyCode::UseDenied { index: 1 },
            ),
            (
                "an image that nobody asked about",
                world.clone(),
                without(on_device("alice"), Privilege::ImageUse),
                DenyCode::UseDenied { index: 3 },
            ),
            (
                "a network that nobody asked about",
                world.clone(),
                without(on_device("alice"), Privilege::NetworkUse),
                DenyCode::UseDenied { index: 3 },
            ),
            (
                "a forward to the outside that nobody asked about",
                world.clone(),
                with(Ask::create(on_device("alice"), demand()), &|ask| {
                    ask.demand.as_mut().unwrap().exposes = true;
                }),
                DenyCode::UseDenied { index: 4 },
            ),
            (
                "VMs in the VM that nobody asked about",
                world.clone(),
                with(Ask::create(on_device("alice"), demand()), &|ask| {
                    ask.demand.as_mut().unwrap().nested = true;
                }),
                DenyCode::UseDenied { index: 4 },
            ),
            (
                "a way to the host that nobody asked about",
                world.clone(),
                with(Ask::create(on_device("alice"), demand()), &|ask| {
                    ask.demand.as_mut().unwrap().reach = Reach::All;
                }),
                DenyCode::UseDenied { index: 4 },
            ),
            (
                "a guest's image that nobody asked about",
                world.clone(),
                without(parent(), Privilege::ImageUse),
                DenyCode::UseDenied { index: 3 },
            ),
            (
                "a volume that a guest found",
                world.clone(),
                with(Ask::create(parent(), demand()), &|ask| {
                    ask.uses = vec![(
                        Privilege::VolumeUse,
                        Target::new_volume("data".parse().unwrap(), node(1), name("lab")),
                    )];
                    ask.demand.as_mut().unwrap().images.clear();
                    ask.demand.as_mut().unwrap().storage.clear();
                    ask.demand.as_mut().unwrap().networks.clear();
                }),
                DenyCode::UseDenied { index: 0 },
            ),
            (
                "an object of another manager",
                world.clone(),
                with(
                    Ask::new(on_device("bob"), Privilege::VmConfigure, lab()),
                    &|ask| {
                        ask.target.managed_by = Some(name("nix").into());
                        ask.manager = Some(name("terraform").into());
                    },
                ),
                DenyCode::ManagedByOther,
            ),
            (
                "a person who passes on a grant",
                world.clone(),
                with(Ask::create(on_device("alice"), demand()), &|ask| {
                    ask.demand.as_mut().unwrap().delegate = Some(DelegateSpec::default());
                }),
                DenyCode::Escalation,
            ),
            (
                "a disabled user",
                changed(&|world| {
                    world
                        .policy
                        .users
                        .get_mut(&name("bob"))
                        .unwrap()
                        .spec
                        .disabled = true;
                }),
                read(on_device("bob"), lab()),
                DenyCode::Disabled,
            ),
            (
                "a token of a disabled user",
                changed(&|world| {
                    world
                        .policy
                        .users
                        .get_mut(&name("bob"))
                        .unwrap()
                        .spec
                        .disabled = true;
                }),
                read(ci(), lab()),
                DenyCode::Disabled,
            ),
            (
                "a revoked device",
                changed(&|world| world.policy.delete(PolicyKind::Device, &name("bob"))),
                read(on_device("bob"), lab()),
                DenyCode::Revoked,
            ),
            (
                "a device of somebody else",
                world.clone(),
                read(
                    Principal::User {
                        user: name("alice"),
                        via: crate::UserVia::Device(device_id("bob")),
                    },
                    lab(),
                ),
                DenyCode::Revoked,
            ),
            (
                "an account that is not the user's",
                world.clone(),
                read(
                    Principal::User {
                        user: name("alice"),
                        via: crate::UserVia::LocalSocket {
                            node: node(1),
                            uid: 1001,
                        },
                    },
                    lab(),
                ),
                DenyCode::Revoked,
            ),
            (
                "a node that left",
                changed(&|world| drop(world.nodes.remove(&node(2)))),
                Ask::new(
                    Principal::Node { node: node(2) },
                    Privilege::NodeRpc,
                    Target::fleet(),
                ),
                DenyCode::Revoked,
            ),
            (
                "an expired token",
                changed(&|world| {
                    world
                        .policy
                        .tokens
                        .get_mut(&name("ci"))
                        .unwrap()
                        .spec
                        .expires_at = Some(NOW);
                }),
                read(ci(), lab()),
                DenyCode::Expired,
            ),
        ];
        for (what, world, ask, code) in cases {
            assert_eq!(ask.decide(&world).unwrap_err(), code, "{what}");
        }
    }

    #[test]
    fn a_permit_is_good_for_one_operation() {
        let mut ask = read(root_on(1), vm_in("lab", 7, 1));
        ask.op = "vm.get";
        let permit = ask.decide(&World::new()).unwrap();
        assert_eq!(permit.vm(), Some(vm(7)));
        permit.require("vm.get").unwrap();
        assert_eq!(
            permit.require("vm.delete").unwrap_err().code,
            DenyCode::WrongOp
        );

        let authority = SystemAuthority::for_wiring();
        let reaper = Permit::system(&authority, SystemTask::TtlReaper, vm_in("lab", 7, 1));
        reaper.require("vm.delete").unwrap();
        assert!(reaper.require("vm.start").is_err());
        assert_eq!(reaper.principal(), None);
    }

    #[test]
    fn a_device_ceiling_cuts_what_the_user_has() {
        let mut world = World::new();
        world
            .policy
            .devices
            .get_mut(&name("alice"))
            .unwrap()
            .spec
            .roles_ceiling = Some(name("viewer"));
        let lab = || vm_in("lab", 7, 1);
        assert!(read(on_device("alice"), lab()).decide(&world).is_ok());
        let power = Ask::new(on_device("alice"), Privilege::VmPower, lab());
        assert_eq!(power.decide(&world), Err(DenyCode::NoRole));
    }

    #[test]
    fn where_a_vm_runs_does_not_decide_who_controls_it() {
        let mut world = World::new();
        world.allow("rack", "/pools/rack", user("eve"), "admin");
        world.allow("attic", "/nodes/attic", user("eve"), "admin");
        let eve = |privilege, target| Ask::new(on_device("eve"), privilege, target).decide(&world);
        assert_eq!(
            eve(Privilege::VmRead, vm_in("lab", 7, 2)),
            Err(DenyCode::NoRole)
        );
        assert!(eve(Privilege::NodeTarget, Target::node(node(2), &world.nodes)).is_ok());
        assert!(eve(Privilege::NodeTarget, Target::node(node(3), &world.nodes)).is_ok());
        assert_eq!(
            eve(Privilege::NodeTarget, Target::node(node(1), &world.nodes)),
            Err(DenyCode::NoRole)
        );
        let storage = |on| Target::storage(name("default"), node(on), &world.nodes);
        assert!(eve(Privilege::StorageUse, storage(3)).is_ok());
        assert_eq!(
            eve(Privilege::StorageUse, storage(1)),
            Err(DenyCode::NoRole)
        );
    }

    #[test]
    fn each_kind_is_covered_by_its_own_paths_only() {
        let nodes = World::new().nodes;
        let covered = |target: Target| {
            let mut paths: Vec<_> = target.paths.iter().map(ToString::to_string).collect();
            paths.sort();
            assert!(target.is_sound(&nodes));
            paths.join(" ")
        };
        let of = vm(7);
        let vm = || vm_in("lab", 7, 2);
        let operation = roost_types::OperationId::new(NOW, [1; 10]);
        for (target, paths) in [
            (vm(), format!("/ /projects/lab /vms/{of}")),
            (
                Target::operation(operation, vm()),
                format!("/ /projects/lab /vms/{of}"),
            ),
            (
                Target::new_vm(name("lab"), node(2)),
                "/ /projects/lab".to_owned(),
            ),
            (
                Target::new_volume("data".parse().unwrap(), node(2), name("lab")),
                "/ /projects/lab /volumes/data".to_owned(),
            ),
            (
                Target::image(name("debian"), node(2)),
                "/ /images /images/debian".to_owned(),
            ),
            (
                Target::storage(name("fast"), node(3), &nodes),
                "/ /nodes/cellar /pools/rack /pools/ssd /storage/fast".to_owned(),
            ),
            (
                Target::node(node(2), &nodes),
                "/ /nodes/attic /pools/rack".to_owned(),
            ),
            (
                Target::network(name("lab"), node(2)),
                "/ /projects/lab".to_owned(),
            ),
            (Target::project(name("lab")), "/ /projects/lab".to_owned()),
            (
                Target::grant(name("agents"), name("lab")),
                "/ /access /projects/lab".to_owned(),
            ),
            (Target::access(None), "/ /access".to_owned()),
            (
                Target::key(ObjectRef::Key(SignerId::Node(node(1)))),
                "/ /access".to_owned(),
            ),
            (Target::fleet(), "/ /fleet".to_owned()),
            (Target::relay(name("edge")), "/ /fleet".to_owned()),
            (Target::of_node(TargetKind::Audit, node(2)), "/".to_owned()),
            (itself(false), String::new()),
        ] {
            assert_eq!(covered(target.clone()), paths, "{:?}", target.kind);
        }
    }

    #[test]
    fn an_entry_that_does_not_propagate_covers_one_object() {
        let mut world = World::new();
        let entry = |path| crate::testing::acl(path, user("eve"), "admin", false);
        world.put("project", entry("/projects/lab"));
        world.put("images", entry("/images"));
        let eve = |privilege, target| Ask::new(on_device("eve"), privilege, target).decide(&world);
        assert!(eve(Privilege::ProjectModify, Target::project(name("lab"))).is_ok());
        for (privilege, target) in [
            (Privilege::VmRead, vm_in("lab", 7, 1)),
            (Privilege::VmCreate, Target::new_vm(name("lab"), node(1))),
            (
                Privilege::GrantModify,
                Target::grant(name("agents"), name("lab")),
            ),
            (Privilege::ImageRead, Target::image(name("debian"), node(1))),
        ] {
            assert_eq!(eve(privilege, target), Err(DenyCode::NoRole), "{privilege}");
        }
    }

    #[test]
    fn a_user_can_always_revoke_its_own_keys() {
        let world = World::new();
        let key = |of: &str| {
            Target::key(ObjectRef::Policy {
                kind: PolicyKind::Device,
                name: name(of),
            })
        };
        let revoke = |whose: &str| {
            let mut ask = Ask::new(on_device("eve"), Privilege::KeyManage, key(whose));
            ask.op = "device.delete";
            ask.target.managed_by = Some(name("nix").into());
            ask
        };
        let permit = revoke("eve").decide(&world).unwrap();
        assert_eq!(*permit.reason(), AllowReason::Owner);
        assert_eq!(revoke("bob").decide(&world), Err(DenyCode::NoRole));
        let mut change = revoke("eve");
        change.op = "device.put";
        assert_eq!(change.decide(&world), Err(DenyCode::NoRole));
        let mut limited = World::new();
        let device = limited.policy.devices.get_mut(&name("eve")).unwrap();
        device.spec.roles_ceiling = Some(name("viewer"));
        assert_eq!(revoke("eve").decide(&limited), Err(DenyCode::NoRole));
        let by_id = Target::key(ObjectRef::Key(SignerId::Device(device_id("eve"))));
        assert!(
            Ask::new(on_device("eve"), Privilege::KeyRead, by_id)
                .decide(&world)
                .is_ok()
        );
    }

    #[test]
    fn a_manager_and_an_override_may_change_a_managed_object() {
        let world = World::new();
        let ask = |who: Principal, privilege, manager: Option<&str>| {
            let mut ask = Ask::new(who, privilege, vm_in("lab", 7, 1));
            ask.target.managed_by = Some(name("terraform").into());
            ask.manager = manager.map(|manager| name(manager).into());
            ask.decide(&world)
        };
        assert!(ask(on_device("bob"), Privilege::VmConfigure, Some("terraform")).is_ok());
        assert!(ask(on_device("alice"), Privilege::VmConfigure, None).is_ok());
        assert!(ask(on_device("bob"), Privilege::VmPower, None).is_ok());
        assert_eq!(
            ask(on_device("bob"), Privilege::VmDelete, None),
            Err(DenyCode::ManagedByOther)
        );
    }

    #[test]
    fn nobody_else_manages_objects_as_a_service() {
        let world = World::new();
        let operator = || on_device("bob");
        let new = Target::new_vm(name("lab"), node(1));
        let mut create = Ask::new(operator(), Privilege::VmCreate, new);
        assert!(create.decide(&world).is_ok());
        create.manager = Some(name("nix").into());
        assert_eq!(create.decide(&world), Err(DenyCode::NoRole));

        let by_root = |manifest: Option<&str>| Principal::LocalAdmin {
            node: node(1),
            uid: 0,
            manifest: manifest.map(name),
        };
        for managed_by in [None, Some("nix"), Some("terraform")] {
            let as_nix = |who, privilege| {
                let mut ask = Ask::new(who, privilege, vm_in("lab", 7, 1));
                ask.target.managed_by = managed_by.map(|manager| name(manager).into());
                ask.manager = Some(name("nix").into());
                ask.decide(&world).map(drop)
            };
            for privilege in [Privilege::VmConfigure, Privilege::VmDelete] {
                assert_eq!(as_nix(operator(), privilege), Err(DenyCode::NoRole));
                // Alice has `managed.override`.
                for who in [on_device("alice"), by_root(None), by_root(Some("nix"))] {
                    assert_eq!(as_nix(who, privilege), Ok(()));
                }
            }
            // What changes nothing that somebody declared does not ask who manages it.
            assert_eq!(as_nix(operator(), Privilege::VmPower), Ok(()));
        }
    }

    #[test]
    fn the_service_of_one_node_does_not_manage_what_that_of_another_does() {
        let mut world = World::new();
        let on = |n| Manager::on(name(CONVERGER), node(n));
        let service = |n| Principal::Service {
            name: name(CONVERGER),
            node: node(n),
        };
        let to = Subject::Service {
            name: name(CONVERGER),
            node: world.nodes[&node(2)].name.clone(),
        };
        world.role("keeper", &[Privilege::VmConfigure, Privilege::VmDelete]);
        world.allow("keeper", "/", to, "keeper");
        let ask = |managed_by, who, manager| {
            let mut ask = Ask::new(who, Privilege::VmConfigure, vm_in("lab", 7, 1));
            ask.target.managed_by = Some(managed_by);
            ask.manager = Some(manager);
            ask.decide(&world).map(drop)
        };
        assert_eq!(ask(on(2), service(2), on(2)), Ok(()));
        assert_eq!(
            ask(on(1), service(2), on(2)),
            Err(DenyCode::ManagedByOther),
            "the VM of the other node's configuration"
        );
        assert_eq!(
            ask(on(1), service(2), on(1)),
            Err(DenyCode::NoRole),
            "in the name of the other node"
        );
        assert_eq!(
            ask(on(1), service(2), name(CONVERGER).into()),
            Err(DenyCode::ManagedByOther),
            "without saying of which node"
        );
    }

    #[test]
    fn revoking_a_key_does_not_wait_for_its_manager() {
        let mut world = World::new();
        world.role("guard", &[Privilege::KeyManage]);
        world.allow("guard", "/", user("eve"), "guard");
        let key = ObjectRef::Key(SignerId::Device(device_id("bob")));
        let mut ask = Ask::new(on_device("eve"), Privilege::KeyManage, Target::key(key));
        ask.target.managed_by = Some(name("nix").into());
        for (op, expected) in [
            ("device.delete", Err(DenyCode::ManagedByOther)),
            ("key.revoke", Ok(())),
        ] {
            ask.op = op;
            assert_eq!(ask.decide(&world).map(drop), expected, "{op}");
        }
    }

    #[test]
    fn root_on_a_node_rules_that_node_only() {
        let world = World {
            me: node(2),
            ..World::new()
        };
        let root = |privilege, target| Ask::new(root_on(2), privilege, target).decide(&world);
        assert!(root(Privilege::VmDelete, vm_in("lab", 7, 2)).is_ok());
        assert!(root(Privilege::NodeRead, Target::node(node(3), &world.nodes)).is_ok());
        assert!(root(Privilege::FleetRead, Target::fleet()).is_ok());
        for (privilege, target) in [
            (Privilege::VmDelete, vm_in("lab", 7, 3)),
            (Privilege::NodeModify, Target::node(node(3), &world.nodes)),
            (Privilege::FleetModify, Target::fleet()),
            (
                Privilege::GrantModify,
                Target::grant(name("agents"), name("lab")),
            ),
            (
                Privilege::GrantRead,
                Target::grant(name("agents"), name("lab")),
            ),
        ] {
            assert_eq!(
                root(privilege, target),
                Err(DenyCode::NoRole),
                "{privilege}"
            );
        }
    }

    #[test]
    fn the_converger_reads_its_own_node_and_changes_nothing() {
        let converger = |on| Principal::Service {
            name: name("nix"),
            node: node(on),
        };
        let world = World::new();
        let lab = || vm_in("lab", 7, 1);
        assert!(read(converger(1), lab()).decide(&world).is_ok());
        assert_eq!(
            read(converger(2), lab()).decide(&world),
            Err(DenyCode::NoRole)
        );
        for privilege in [
            Privilege::VmConfigure,
            Privilege::AccessModify,
            Privilege::AuditRead,
        ] {
            let ask = Ask::new(converger(1), privilege, lab());
            assert_eq!(ask.decide(&world), Err(DenyCode::NoRole));
        }
    }

    #[test]
    fn a_service_is_bound_to_its_node() {
        let mut world = World::new();
        let subject = Subject::Service {
            name: name("backup"),
            node: name("attic"),
        };
        world.allow("backup", "/", subject, "viewer");
        let backup = |on| {
            read(
                Principal::Service {
                    name: name("backup"),
                    node: node(on),
                },
                vm_in("lab", 7, 1),
            )
        };
        assert!(backup(2).decide(&world).is_ok());
        assert_eq!(backup(1).decide(&world), Err(DenyCode::NoRole));
    }

    #[test]
    fn a_guest_may_ask_about_itself() {
        let world = World::new();
        let ask = |privilege, temporary| {
            let mut ask = Ask::new(parent(), privilege, itself(temporary));
            ask.guest = GuestExposure::SelfOnly;
            ask.decide(&world).map(|permit| permit.reason().clone())
        };
        assert_eq!(ask(Privilege::SelfRead, false), Ok(AllowReason::SelfAccess));
        assert_eq!(
            ask(Privilege::SelfDelete, true),
            Ok(AllowReason::SelfAccess)
        );
    }

    #[test]
    fn a_grandchild_belongs_to_every_vm_above_it() {
        let world = World::new();
        let links = [(1, 1), (2, 1), (3, 2)];
        let exec = |who: &[(u8, u8)]| {
            Ask::new(
                Principal::Workload(guest(who)),
                Privilege::VmExec,
                child(&links),
            )
            .decide(&world)
        };
        assert!(exec(&links[..1]).is_ok());
        assert!(exec(&links[..2]).is_ok());
        assert_eq!(exec(&links), Err(DenyCode::NotOwned));
        assert_eq!(exec(&[(1, 1), (4, 1)]), Err(DenyCode::NotOwned));
    }

    #[test]
    fn a_later_user_does_not_answer_for_what_the_one_before_wrote() {
        let mut world = World::new();
        let (alice, author) = (name("alice"), creator(user("alice")));
        world.policy.delete(PolicyKind::User, &alice);
        world.put("alice", PolicySpec::User(Default::default()));
        world.allow("admins", "/", user("alice"), "admin");
        world.put("agents", grant(author.clone()));
        let create = Ask::create(parent(), demand());
        assert_eq!(create.decide(&world), Err(DenyCode::CreatorLost));

        let now = world.creator(&user("alice")).unwrap();
        assert_ne!(author, now);
        world.put("agents", grant(now));
        assert!(create.decide(&world).is_ok());
    }

    #[test]
    fn rights_on_a_project_are_not_for_what_an_earlier_one_left_behind() {
        let world = World::new();
        let here = child(&[(1, 1), (2, 1)]);
        let left = here.clone().made_in(ObjectId::new([9; 16]));
        for (who, elsewhere) in [
            (on_device("bob"), Some(DenyCode::NoRole)),
            (parent(), Some(DenyCode::NoGrant)),
            (on_device("alice"), None),
        ] {
            let on = |target: &Target| read(who.clone(), target.clone()).decide(&world).err();
            assert_eq!(on(&here), None, "{who:?}");
            assert_eq!(on(&left), elsewhere, "{who:?}");
        }
    }

    #[test]
    fn a_guest_with_two_grants_names_one() {
        let mut world = World::new();
        world.put("more", grant(creator(user("alice"))));
        let mut ask = Ask::create(parent(), demand());
        assert_eq!(ask.decide(&world), Err(DenyCode::NoGrant));
        ask.grant = Some(name("more"));
        let permit = ask.decide(&world).unwrap();
        assert_eq!(
            *permit.reason(),
            AllowReason::Grant {
                grant: name("more")
            }
        );
        // A child has only the grant that it was created under.
        ask.principal = Principal::Workload(guest(&[(1, 1), (2, 1)]));
        assert_eq!(ask.decide(&world), Err(DenyCode::NoGrant));
        ask.grant = None;
        assert!(ask.decide(&world).is_ok());
    }

    #[test]
    fn open_operations_need_a_live_identity() {
        let mut world = World::new();
        let target = Target::of_node(TargetKind::System, node(1));
        let ask = |world: &World, op, who: &Principal| {
            authorize_open(&world.cx(), op, who, &target).map_err(|denied| denied.code)
        };
        let permit = ask(&world, "whoami.get", &on_device("eve")).unwrap();
        assert_eq!(*permit.reason(), AllowReason::AnyPrincipal);
        assert!(ask(&world, "whoami.get", &parent()).is_ok());
        assert_eq!(
            ask(&world, "access.effective", &parent()),
            Err(DenyCode::GuestNever)
        );
        let elsewhere = Principal::Workload(guest(&[(1, 2)]));
        assert_eq!(
            ask(&world, "whoami.get", &elsewhere),
            Err(DenyCode::GuestNever)
        );
        assert_eq!(ask(&world, "vm.get", &root_on(1)), Err(DenyCode::NoRole));
        world.policy.delete(PolicyKind::Device, &name("eve"));
        assert_eq!(
            ask(&world, "whoami.get", &on_device("eve")),
            Err(DenyCode::Revoked)
        );
    }

    #[test]
    fn effective_access_matches_the_decision() {
        let world = World::new();
        let cx = world.cx();
        let at = |who: &Principal, path: &str| effective(&cx, who, &path.parse().unwrap());
        assert_eq!(
            at(&on_device("alice"), "/"),
            crate::BuiltinRole::Admin.privileges()
        );
        assert_eq!(
            at(&on_device("bob"), "/projects/lab"),
            crate::BuiltinRole::Operator.privileges()
        );
        assert!(at(&on_device("bob"), "/").is_empty());
        assert!(at(&on_device("bob"), &format!("/vms/{}", vm(7))).is_empty());
        let held = effective_on(&cx, &on_device("bob"), &vm_in("lab", 7, 1));
        assert!(held.contains(&Privilege::VmExec));
        let held = effective_on(&cx, &parent(), &child(&[(1, 1), (2, 1)]));
        assert_eq!(held, GUEST_GRANTABLE.iter().copied().collect());
        assert!(effective_on(&cx, &parent(), &vm_in("lab", 7, 1)).is_empty());
    }

    fn links() -> impl Strategy<Value = Vec<(u8, u8)>> {
        (
            Just((1..=6).collect::<Vec<u8>>()).prop_shuffle(),
            prop::collection::vec(1..=3u8, 1..=6),
        )
            .prop_map(|(vms, nodes)| vms.into_iter().zip(nodes).collect())
    }

    proptest! {
        #[test]
        fn no_guest_reaches_a_vm_that_it_did_not_create(
            who in links(),
            of in links(),
            privilege in prop::sample::select(Privilege::ALL),
            guest_may in prop::sample::select(vec![
                GuestExposure::Never,
                GuestExposure::SelfOnly,
                GuestExposure::Granted,
            ]),
        ) {
            let world = World::new();
            let mut ask = Ask::new(Principal::Workload(guest(&who)), privilege, child(&of));
            ask.guest = guest_may;
            let this = who.last().unwrap();
            let above = of[..of.len() - 1].contains(this);
            if ask.decide(&world).is_ok() {
                prop_assert!(above);
                prop_assert_eq!(guest_may, GuestExposure::Granted);
                prop_assert!(GUEST_GRANTABLE.contains(&privilege));
                // The only grant is bound to VM 1 on node 1.
                let upper = of.iter().position(|link| link == this).unwrap();
                prop_assert!(of[..=upper].contains(&(1, 1)));
            }
        }
    }
}
