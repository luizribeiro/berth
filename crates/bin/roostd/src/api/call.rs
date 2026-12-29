use std::sync::{Arc, Mutex, PoisonError};

use bytes::Bytes;
use http::{header::IF_MATCH, request::Parts};
use hyper::body::Incoming;
use roost_api::{
    AuditRecord, AuthKind, MANAGER_HEADER, Method, OpScope, OpSpec, PeerKind, Problem, ProblemCode,
    PutQuery, Validate, Verdict,
    ops::{NODERPC_LEASE, WHOAMI_GET},
};
use roost_auth::{
    AllowReason, AuthContext, Denied, DenyCode, GuestExposure, ObjectRef, Permit, Principal,
    Privilege, PrivilegeSet, ScopePath, Target, TargetKind, WorkloadId, authorize_lease,
    authorize_open, effective, effective_on, manager_meant,
};
use roost_fleet_core::Roster;
use roost_service::{Checks, Deps, Facts, Needs, WriteOptions, could};
use roost_types::{Manager, Name, NodeId};
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::{
    Api, Params,
    authenticate::{Caller, peer_kind},
    budget::Slot,
    routes::invalid,
    trace::{self, Asker, Phase},
};

/// One request, on its way to the service that answers it.
pub struct Call {
    pub(super) api: Arc<Api>,
    pub(super) spec: &'static OpSpec,
    /// Absent only for what everybody may ask.
    pub(super) caller: Option<Caller>,
    pub(super) params: Params,
    pub(super) parts: Parts,
    pub(super) body: Bytes,
    /// A body that is too long to be read at once.
    pub(super) upload: Option<Incoming>,
    pub(super) id: String,
    /// What the path is about, for operations that run where their object is.
    pub(super) found: Option<Target>,
    pub(super) trail: Arc<Trail>,
    #[expect(dead_code, reason = "counts as running until the call is dropped")]
    pub(super) slot: Slot,
}

/// What the audit log says about a request so far.
#[derive(Default)]
pub struct Trail(Mutex<Option<AuditRecord>>);

impl Trail {
    fn follow(&self, record: &AuditRecord) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(record.clone());
    }

    /// The record that is missing when a service refuses what was allowed so far, because it looked
    /// at more than the target.
    pub fn refused(&self, problem: &Problem) -> Option<AuditRecord> {
        let forbidden = matches!(
            problem.code,
            ProblemCode::Forbidden | ProblemCode::ManagedByOther
        );
        let last = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        let last = last.filter(|last| forbidden && last.is_allowed());
        last.map(|last| AuditRecord {
            verdict: Verdict::Refused {
                reason: problem.detail.clone(),
            },
            ..last
        })
    }
}

/// What a request needs besides the privilege of its operation.
#[derive(Clone, Copy, Default)]
pub struct Also<'a> {
    uses: &'a [(Privilege, Target)],
    needs: Option<&'a Needs>,
}

impl<'a> Also<'a> {
    pub fn uses(uses: &'a [(Privilege, Target)]) -> Self {
        Self { uses, needs: None }
    }

    /// Compares what the VM needs with the grant of a guest as well.
    pub fn needs(needs: &'a Needs) -> Self {
        Self {
            uses: &[],
            needs: Some(needs),
        }
    }

    fn checks<'t>(self, spec: &'static OpSpec, target: &'t Target) -> Result<Checks<'t>, Problem> {
        let named = self.needs.iter().flat_map(|needs| &needs.uses);
        let named = named.map(|(used, target)| (used.privilege(), target.clone()));
        let uses = self.uses.iter().cloned().chain(named).collect();
        let demand = self.needs.map(|needs| needs.demand.clone());
        Checks::by_hand(spec, target, uses, demand)
    }
}

/// What the audit log calls a target. Several kinds share a path, so those also have their name.
pub fn describe(target: &Target) -> String {
    let own = &target.own;
    match &target.object {
        Some(ObjectRef::Policy { kind, name }) => format!("{own} {kind} {name}"),
        Some(ObjectRef::Key(key)) => format!("{own} {key}"),
        Some(ObjectRef::Relay(name)) => format!("{own} relay {name}"),
        Some(ObjectRef::Invite(invite)) => format!("{own} {invite}"),
        Some(ObjectRef::Operation(operation)) => format!("{own} {operation}"),
        Some(ObjectRef::Backup(backup)) => format!("{own} {backup}"),
        None => own.to_string(),
    }
}

fn verdict_of(decision: &Result<Permit, Denied>) -> Verdict {
    match decision {
        Ok(permit) => Verdict::Allow {
            reason: permit.reason().clone(),
        },
        Err(denied) => Verdict::Deny {
            code: denied.code.clone(),
        },
    }
}

impl Call {
    pub fn deps(&self) -> &Deps {
        &self.api.deps
    }

    pub fn me(&self) -> NodeId {
        self.api.deps.node.id
    }

    pub fn path<P: DeserializeOwned>(&self) -> Result<P, Problem> {
        let params = self.params.iter();
        let params = params.map(|(name, value)| ((*name).to_owned(), Value::from(value.as_str())));
        serde_json::from_value(Value::Object(params.collect())).map_err(invalid)
    }

    pub fn query<Q: DeserializeOwned>(&self) -> Result<Q, Problem> {
        serde_urlencoded::from_str(self.parts.uri.query().unwrap_or_default()).map_err(invalid)
    }

    pub(super) fn header(
        &self,
        name: impl http::header::AsHeaderName,
    ) -> Result<Option<&str>, Problem> {
        let mut values = self.parts.headers.get_all(name).iter();
        let value = values.next();
        if values.next().is_some() {
            return Err(invalid("a header occurs twice"));
        }
        value
            .map(|value| value.to_str().map_err(invalid))
            .transpose()
    }

    pub fn manager(&self) -> Result<Option<Manager>, Problem> {
        let Some(named) = self.header(MANAGER_HEADER)? else {
            return Ok(None);
        };
        let named = named.parse().map_err(invalid)?;
        let meant = manager_meant(named, self.principal()?, self.is_shared());
        meant.map(Some).map_err(invalid)
    }

    /// Whether the operation changes something of the whole fleet and not of one node.
    pub(super) fn is_shared(&self) -> bool {
        self.spec.scope == OpScope::Home
    }

    /// Nobody may believe that a version was compared when it was not.
    pub(super) fn check_conditions(&self) -> Result<(), Problem> {
        if self.if_match()?.is_some() && !self.spec.takes_version() {
            let detail = format!("{} cannot depend on a version", self.spec.id);
            return Err(invalid(detail));
        }
        Ok(())
    }

    /// The version that the caller expects, without the quotes of an ETag.
    fn if_match(&self) -> Result<Option<String>, Problem> {
        let version = self.header(IF_MATCH)?.map(|tag| {
            let version = tag.strip_prefix('"').and_then(|tag| tag.strip_suffix('"'));
            version
                .map(str::to_owned)
                .ok_or_else(|| invalid("If-Match takes one version in double quotes"))
        });
        version.transpose()
    }

    /// What the headers and the proof say about a write. The rest is in its query.
    pub fn write_options(&self) -> Result<WriteOptions, Problem> {
        Ok(WriteOptions {
            if_match: self.if_match()?,
            manager: self.manager()?,
            proof: self.caller()?.proof.clone(),
            ..WriteOptions::default()
        })
    }

    pub fn put_options(&self, query: &PutQuery) -> Result<WriteOptions, Problem> {
        if query.release && query.adopt {
            return Err(invalid("an object is either adopted or released"));
        }
        Ok(WriteOptions {
            dry_run: query.dry_run,
            force: query.force,
            adopt: query.adopt,
            release: query.release,
            ..self.write_options()?
        })
    }

    pub fn delete_options(&self, dry_run: bool, force: bool) -> Result<WriteOptions, Problem> {
        Ok(WriteOptions {
            dry_run,
            force,
            ..self.write_options()?
        })
    }

    pub fn caller(&self) -> Result<&Caller, Problem> {
        self.caller
            .as_ref()
            .ok_or_else(|| Problem::new(ProblemCode::Internal, "nobody was asked who calls"))
    }

    pub fn principal(&self) -> Result<&Principal, Problem> {
        Ok(&self.caller()?.principal)
    }

    pub fn guest(&self) -> Result<Option<&WorkloadId>, Problem> {
        Ok(match self.principal()? {
            Principal::Workload(who) => Some(who),
            _ => None,
        })
    }

    /// Some operations are only for one kind of caller, whatever its privileges.
    pub(super) async fn check_kind(&self) -> Result<(), Problem> {
        let Some(caller) = &self.caller else {
            return Ok(());
        };
        let principal = &caller.principal;
        let code = match principal {
            Principal::Workload(_) if self.is_lease_for_a_guest() => return Ok(()),
            Principal::Workload(_) if self.spec.guest == GuestExposure::Never => {
                Some(DenyCode::GuestNever)
            }
            _ => None,
        };
        let (fits, who) = if code.is_some() {
            (false, "somebody who is not a guest")
        } else if self.spec.auth == AuthKind::LocalAdmin {
            let is_local = caller.proof.is_none();
            (
                is_local && matches!(principal, Principal::LocalAdmin { .. }),
                "an administrator of this node, on its own socket",
            )
        } else if self.spec.auth == AuthKind::Node {
            (
                matches!(principal, Principal::Node { .. }),
                "another node of the fleet",
            )
        } else if self.spec.target == TargetKind::Workload {
            (
                matches!(principal, Principal::Workload(_)) && caller.via.is_none(),
                "a guest of this node",
            )
        } else {
            return Ok(());
        };
        if fits {
            return Ok(());
        }
        let code = code.unwrap_or(DenyCode::NoRole);
        let kind = self.spec.target.to_string();
        self.audit(kind, Verdict::Deny { code }).await?;
        let detail = format!("only {who} may call {}", self.spec.id);
        Err(Problem::new(ProblemCode::Forbidden, detail))
    }

    /// The home node gives capacity to a guest that its own node vouches for.
    fn is_lease_for_a_guest(&self) -> bool {
        self.spec.id == NODERPC_LEASE.spec.id
            && (self.caller.as_ref()).is_some_and(|caller| caller.via.is_some())
    }

    pub fn roster(&self) -> Result<Arc<Roster>, Problem> {
        Ok(self.deps().late.fleet()?.roster())
    }

    pub fn context<'a>(&self, roster: &'a Roster) -> AuthContext<'a> {
        roster.auth(self.me(), self.deps().clock.now())
    }

    /// For whom the caller says it manages objects.
    fn manager_for(&self, spec: &OpSpec) -> Result<Option<Manager>, Problem> {
        match spec.method {
            // It decides nothing about reading, and a list would leave out what gives an error.
            Method::Get => Ok(self.manager().unwrap_or(None)),
            _ => self.manager(),
        }
    }

    /// Decides and tells nobody.
    fn judge(&self, phase: Phase, checks: &Checks<'_>) -> Result<Result<Permit, Denied>, Problem> {
        let (roster, principal) = (self.roster()?, self.principal()?);
        let manager = self.manager_for(checks.spec())?;
        let by = Asker {
            principal,
            grant: None,
            manager: manager.as_ref(),
        };
        let context = self.context(&roster);
        let decision = checks.ask(&context, by.principal, by.grant, by.manager)?;
        trace::question(self, phase, by, checks, &decision);
        Ok(decision)
    }

    /// Whether the caller could do this at all, for a screen or an object of a list.
    fn could(&self, phase: Phase, target: &Target) -> Result<Result<(), Denied>, Problem> {
        let (roster, principal) = (self.roster()?, self.principal()?);
        let manager = self.manager_for(self.spec)?;
        let by = Asker {
            principal,
            grant: None,
            manager: manager.as_ref(),
        };
        let context = self.context(&roster);
        let decision = could(self.spec, target, &context, by.principal, by.manager)?;
        trace::could(self, phase, by, target, &decision);
        Ok(decision)
    }

    /// Decides, and has the decision in the audit log before anything can happen.
    async fn decide(&self, checks: &Checks<'_>) -> Result<Permit, Problem> {
        let decision = self.judge(Phase::Permit, checks)?;
        let (target, verdict) = (describe(checks.target()), verdict_of(&decision));
        self.audit_op(checks.spec(), target, verdict).await?;
        Ok(decision?)
    }

    /// For operations whose rules are all about their target.
    pub async fn permit(&self, target: &Target) -> Result<Permit, Problem> {
        self.permit_with(target, &()).await
    }

    /// For operations with rules about what else the request touches.
    pub async fn permit_with<F: Facts>(
        &self,
        target: &Target,
        facts: &F,
    ) -> Result<Permit, Problem> {
        self.permit_for(self.spec, target, facts).await
    }

    /// For another operation that this one consists of. The caller must be allowed to do it alone.
    pub async fn permit_for<F: Facts>(
        &self,
        spec: &'static OpSpec,
        target: &Target,
        facts: &F,
    ) -> Result<Permit, Problem> {
        self.decide(&Checks::of(spec, target, facts)?).await
    }

    /// For families without rules, until they have some.
    pub async fn permit_by_hand(
        &self,
        spec: &'static OpSpec,
        target: &Target,
        also: Also<'_>,
    ) -> Result<Permit, Problem> {
        self.decide(&also.checks(spec, target)?).await
    }

    /// Like [`Self::permit`], with something in the audit log that the target does not say.
    pub async fn permit_noting(&self, target: &Target, note: &str) -> Result<Permit, Problem> {
        let checks = Checks::of(self.spec, target, &())?;
        let decision = self.judge(Phase::Permit, &checks)?;
        let what = format!("{}: {note}", describe(target));
        self.audit(what, verdict_of(&decision)).await?;
        Ok(decision?)
    }

    /// For what [`authorize`] does not decide. Returns what the caller gets to see.
    pub async fn deny(&self, target: &Target, denied: Denied) -> Result<Problem, Problem> {
        trace::deny(self, target, &denied);
        let code = denied.code.clone();
        self.audit(describe(target), Verdict::Deny { code }).await?;
        Ok(denied.into())
    }

    /// Refuses whoever could not do this whatever else the request says, so that later errors tell
    /// them nothing. A refusal is in the audit log, and the final decision will be.
    pub async fn screen(&self, target: &Target) -> Result<(), Problem> {
        match self.could(Phase::Screen, target)? {
            Ok(()) => Ok(()),
            Err(denied) => Err(self.deny(target, denied).await?),
        }
    }

    /// Like [`Self::screen`], when what the request says is known already. For families without rules,
    /// until they have some.
    pub async fn screen_by_hand(&self, target: &Target, also: Also<'_>) -> Result<(), Problem> {
        let checks = also.checks(self.spec, target)?;
        match self.judge(Phase::Screen, &checks)? {
            Ok(_) => Ok(()),
            Err(denied) => Err(self.deny(target, denied).await?),
        }
    }

    /// For the capacity that a guest of another node asks for.
    pub async fn permit_lease(&self, grant: Option<&Name>) -> Result<Permit, Problem> {
        let not_a_guest = || {
            let detail = "a node asks for capacity only for its guests";
            Denied::new(DenyCode::NoRole, detail)
        };
        let decision = match (self.guest()?, self.caller()?.via) {
            (Some(who), Some(via)) => {
                let roster = self.roster()?;
                authorize_lease(&self.context(&roster), via, who, grant)
            }
            _ => Err(not_a_guest()),
        };
        let target = decision.as_ref().map_or_else(
            |_| self.spec.target.to_string(),
            |permit| describe(permit.target()),
        );
        trace::lease(self, grant, &decision);
        self.audit(target, verdict_of(&decision)).await?;
        Ok(decision?)
    }

    /// For an answer with many objects, each of which [`Self::may`] decides about.
    pub async fn audit_list(&self) -> Result<(), Problem> {
        let reason = AllowReason::AnyPrincipal;
        let kind = self.spec.target.to_string();
        self.audit(kind, Verdict::Allow { reason }).await
    }

    pub fn may(&self, target: &Target) -> bool {
        let decision = self.could(Phase::May, target);
        decision.is_ok_and(|decision| decision.is_ok())
    }

    /// Whether the caller's key, account or VM is still one that may ask anything.
    pub async fn is_live(&self) -> bool {
        let Ok(caller) = self.caller() else {
            return false;
        };
        let Ok(roster) = self.roster() else {
            return false;
        };
        let spoken_for = (caller.via).is_none_or(|node| roster.facts().contains_key(&node));
        let live = match &caller.principal {
            Principal::Workload(who) if caller.via.is_none() => {
                let Ok(workload) = self.deps().late.workload() else {
                    return false;
                };
                let now = workload.identity(who.vm, who.incarnation).await;
                now.is_ok_and(|now| now == *who)
            }
            Principal::Workload(_) => true,
            who => {
                let target = Target::of_node(TargetKind::System, self.me());
                authorize_open(&self.context(&roster), WHOAMI_GET.spec.id, who, &target).is_ok()
            }
        };
        spoken_for && live
    }

    pub fn privileges(&self, target: &Target) -> Result<PrivilegeSet, Problem> {
        let roster = self.roster()?;
        let context = self.context(&roster);
        Ok(effective_on(&context, self.principal()?, target))
    }

    pub fn has(&self, privilege: Privilege, target: &Target) -> bool {
        let privileges = self.privileges(target);
        let has = privileges.is_ok_and(|privileges| privileges.contains(&privilege));
        trace::right(self, privilege, target, has);
        has
    }

    pub fn privileges_at(&self, path: &ScopePath) -> Result<PrivilegeSet, Problem> {
        let roster = self.roster()?;
        Ok(effective(&self.context(&roster), self.principal()?, path))
    }

    pub async fn audit(&self, target: String, verdict: Verdict) -> Result<(), Problem> {
        self.audit_op(self.spec, target, verdict).await
    }

    async fn audit_op(
        &self,
        spec: &OpSpec,
        target: String,
        verdict: Verdict,
    ) -> Result<(), Problem> {
        let caller = self.caller.as_ref();
        let record = AuditRecord {
            at: self.deps().clock.now(),
            node: self.me(),
            request_id: self.id.clone(),
            principal: caller.map(|caller| caller.principal.clone()),
            op: spec.id.to_owned(),
            target,
            verdict,
            peer: self.peer(),
            proof: caller.and_then(|caller| Some(caller.proof.as_ref()?.digest())),
            count: 1,
        };
        self.trail.follow(&record);
        self.api.audit(record).await
    }

    fn peer(&self) -> PeerKind {
        let peer = self.parts.extensions.get();
        peer.map_or(PeerKind::Unknown, peer_kind)
    }
}

pub fn validated<T: Validate>(body: &T) -> Result<(), Problem> {
    body.validate().map_err(Problem::unprocessable)
}
