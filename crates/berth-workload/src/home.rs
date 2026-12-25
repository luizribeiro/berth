//! Both ends of what the nodes of guests and the home node tell each other about children.

use std::collections::BTreeSet;

use berth_api::{
    AuditRecord, LeaseRequest, PeerKind, Problem, ProblemCode, SettleRequest, UnleaseRequest,
    Verdict, ops,
};
use berth_auth::{
    Demand, Denied, Lease, LeaseAsk, NodeRef, Principal, ScopePath, Signed, WorkloadId, grant_of,
};
use berth_client::verify_record;
use berth_fleet_core::{Roster, VmRecord};
use berth_types::{Bytes64, FleetId, Name, NodeId, VmId, VmRef};

use crate::{
    children::{Child, is_transient, is_unanswered},
    ledger::{Landed, Refused},
    service::Workload,
};

pub fn internal(error: impl ToString) -> Problem {
    Problem::new(ProblemCode::Internal, error.to_string())
}

/// What a guest wants a lease for.
#[derive(Clone, Copy)]
pub struct Wish<'a> {
    pub who: &'a WorkloadId,
    pub grant: Option<&'a Name>,
    pub demand: &'a Demand,
}

impl Workload {
    /// Gives out a lease, on the home node.
    pub async fn lend(
        &self,
        roster: &Roster,
        request: [u8; 16],
        wish: Wish<'_>,
        peer: PeerKind,
    ) -> Result<Signed<Lease>, Problem> {
        let Wish { who, grant, demand } = wish;
        let ask = LeaseAsk {
            request,
            who,
            grant,
            demand,
        };
        match self.ledger.reserve(roster, self.clock.now(), ask).await {
            Ok(lease) => Signed::sign(&lease, &*self.node.signer).map_err(internal),
            Err(Refused::Failed(problem)) => Err(problem),
            Err(Refused::Denied(denied)) => {
                self.audit_denial(roster, wish, &denied, peer).await;
                Err(denied.into())
            }
        }
    }

    /// Nobody but the ledger knows why it refused, so nobody else could write this down.
    async fn audit_denial(&self, roster: &Roster, wish: Wish<'_>, denied: &Denied, peer: PeerKind) {
        let now = self.clock.now();
        let named = grant_of(&roster.auth(self.node.id, now), wish.who, wish.grant);
        let own = &wish.who.project.name;
        let project = named.map_or(own, |(_, grant)| &grant.entry.spec.project);
        let record = AuditRecord {
            at: now,
            node: self.node.id,
            request_id: String::new(),
            principal: Some(Principal::Workload(wish.who.clone())),
            op: ops::VM_CREATE.spec.id.to_owned(),
            target: ScopePath::Project(project.clone()).to_string(),
            verdict: Verdict::Deny {
                code: denied.code.clone(),
            },
            peer,
            proof: None,
            count: 1,
        };
        if let Err(problem) = self.around.audit(record).await {
            tracing::error!(%problem, "a refused lease is missing from the audit log");
        }
    }

    /// Asks another node, the home node, for a lease.
    pub async fn borrow(
        &self,
        roster: &Roster,
        request: [u8; 16],
        wish: Wish<'_>,
    ) -> Result<Signed<Lease>, Problem> {
        let Wish { who, grant, demand } = wish;
        let body = LeaseRequest {
            request: Bytes64(request.to_vec()),
            grant: grant.cloned(),
            demand: demand.clone(),
        };
        let (home, dialer) = (roster.home(), self.around.dialer()?);
        let ask = || {
            let through = (roster, &*dialer);
            (self.peers).call(through, home, &ops::NODERPC_LEASE, &body, Some(who))
        };
        let mut reply = ask().await;
        if reply.as_ref().is_err_and(is_unanswered) {
            reply = ask().await;
        }
        let signed = reply
            .map_err(|problem| {
                if is_unanswered(&problem) {
                    Problem::new(ProblemCode::HomeUnreachable, problem.detail)
                } else {
                    problem
                }
            })?
            .lease;

        let home = roster
            .node(&home)
            .ok_or_else(|| internal("there is no home node"))?;
        let lease = signed.verify(&home.sign_key)?.into_inner();
        let as_asked = lease.fleet == roster.fleet_id()
            && lease.chain == who.chain
            && lease.demand == *demand
            && lease.nodes == demand.nodes
            && grant.is_none_or(|grant| *grant == lease.grant.name);
        if !as_asked {
            return Err(internal("the home node leased something else"));
        }
        Ok(signed)
    }

    /// Records where a child landed, on the home node.
    pub async fn take_settled(&self, roster: &Roster, told: &SettleRequest) -> Result<(), Problem> {
        let record = verified(roster, &told.record)?;
        let (now, landed) = (self.clock.now(), Landed::from(record));
        self.ledger
            .settle(roster, now, &landed, told.lease.as_ref())
            .await
    }

    /// Tells the home node where a child is, unless it knows.
    pub async fn report(&self, roster: &Roster, child: &Child) -> Result<(), Problem> {
        let (home, epoch) = (roster.home(), roster.head().0);
        let Some(news) = child.news(epoch) else {
            return Ok(());
        };
        let told = if home == self.node.id {
            self.take_settled(roster, &news).await
        } else {
            let dialer = self.around.dialer()?;
            let through = (roster, &*dialer);
            let call = (self.peers).call(through, home, &ops::NODERPC_SETTLE, &news, None);
            call.await.map(|_| ())
        };
        if !told.as_ref().is_err_and(is_transient) {
            self.children.told(child.vm, epoch).await?;
        }
        told
    }

    /// Tells the home node that a VM is gone.
    pub async fn report_gone(&self, roster: &Roster, vm: VmId) -> Result<(), Problem> {
        let home = roster.home();
        let told = if home == self.node.id {
            let now = self.clock.now();
            self.ledger.release(roster, now, vm, home).await
        } else {
            let dialer = self.around.dialer()?;
            let through = (roster, &*dialer);
            let body = UnleaseRequest { child: vm };
            let call = (self.peers).call(through, home, &ops::NODERPC_UNLEASE, &body, None);
            call.await.map(|_| ())
        };
        // A conflict ends when the home node hears where the child had landed.
        let again =
            |problem: &Problem| is_transient(problem) || problem.code == ProblemCode::Conflict;
        if !told.as_ref().is_err_and(again) {
            self.children.told_gone(vm).await?;
        }
        told
    }

    /// Says what earlier attempts could not.
    pub async fn catch_up(&self) -> Result<(), Problem> {
        let roster = self.around.roster()?;
        self.ledger.saw_home(&roster).await?;
        let (children, gone) = self.children.all(self.clock.now()).await?;
        for child in &children {
            if let Err(problem) = self.report(&roster, child).await {
                tracing::warn!(vm = %child.vm, %problem, "the home node did not take a new VM");
                if is_unanswered(&problem) {
                    return Err(problem);
                }
            }
        }
        for vm in gone.iter().map(|gone| gone.vm) {
            if let Err(problem) = self.report_gone(&roster, vm).await {
                tracing::warn!(%vm, %problem, "the home node did not take the end of a VM");
                if is_unanswered(&problem) {
                    return Err(problem);
                }
            }
        }
        Ok(())
    }

    /// Looks for children that may have ended without a word. With `all`, for every child.
    pub async fn sweep(&self, all: bool) -> Result<(), Problem> {
        let roster = self.around.roster()?;
        let now = self.clock.now();
        let mut silent = BTreeSet::new();
        if roster.home() == self.node.id {
            for suspect in self.ledger.suspects(&roster, now, all).await? {
                let mut gone = true;
                for node in suspect.nodes {
                    match self.find(&roster, node, suspect.child, &mut silent).await {
                        Ok(None) => {}
                        Ok(Some(landed)) => {
                            gone = false;
                            let settled = self.ledger.settle(&roster, now, &landed, None).await;
                            if let Err(problem) = settled {
                                tracing::error!(vm = %landed.vm, %node, %problem, "a VM has the id of another's child");
                            }
                        }
                        Err(_) => gone = false,
                    }
                }
                if gone {
                    let (child, me) = (suspect.child, self.node.id);
                    self.ledger.release(&roster, now, child, me).await?;
                    tracing::info!(vm = %child, "returned what a VM held that no node has");
                }
            }
        }
        if all {
            let (children, _) = self.children.all(now).await?;
            for record in children.iter().filter_map(Child::record) {
                let found = self
                    .find(&roster, record.node, record.vm, &mut silent)
                    .await;
                if matches!(found, Ok(None)) {
                    self.children.forget(record.vm).await?;
                }
            }
        }
        Ok(())
    }

    /// Whether a node has a VM. An error means that nobody knows. A node that did not answer is
    /// not asked again in the same round.
    async fn find(
        &self,
        roster: &Roster,
        node: NodeId,
        vm: VmId,
        silent: &mut BTreeSet<NodeId>,
    ) -> Result<Option<Landed>, Problem> {
        if node == self.node.id {
            return match self.around.vm(vm).await {
                Ok(target) => (Landed::of(target).map(Some))
                    .ok_or_else(|| internal("the VM has no owner on record")),
                Err(problem) if problem.code == ProblemCode::NotFound => Ok(None),
                Err(problem) => Err(problem),
            };
        }
        let quiet = |why| Problem::new(ProblemCode::Unreachable, format!("node {node} {why}"));
        if silent.contains(&node) {
            return Err(quiet("did not answer"));
        }
        let dialer = self.around.dialer()?;
        let body = berth_api::LocateRequest {
            vm: VmRef::Id(vm),
            project: Name::default_project(),
        };
        let through = (roster, &*dialer);
        let call = (self.peers).call(through, node, &ops::NODERPC_LOCATE, &body, None);
        let reply = call.await.inspect_err(|_| {
            silent.insert(node);
        })?;
        let Some(signed) = reply.records.first() else {
            return Ok(None);
        };
        let record = verified(roster, signed)?;
        if (record.node, record.vm) != (node, vm) {
            return Err(quiet("answered about another VM"));
        }
        Ok(Some(record.into()))
    }
}

/// Nodes keep their keys when they move to another fleet, so a signature does not say which one it
/// was made for.
pub fn check_fleet(roster: &Roster, signed_for: FleetId) -> Result<(), Problem> {
    if signed_for == roster.fleet_id() {
        return Ok(());
    }
    let detail = "this was signed for another fleet";
    Err(Problem::new(ProblemCode::Forbidden, detail))
}

/// The record, if the node it names signed it for this fleet and is a member.
pub fn verified(roster: &Roster, signed: &Signed<VmRecord>) -> Result<VmRecord, Problem> {
    let record = verify_record(signed)
        .map_err(|error| Problem::new(ProblemCode::Invalid, error.to_string()))?;
    check_fleet(roster, record.fleet)?;
    if !roster.facts().contains_key(&record.node) {
        let node = NodeRef::Id(record.node);
        let detail = format!("node {node} is not in the fleet");
        return Err(Problem::new(ProblemCode::Forbidden, detail));
    }
    Ok(record)
}
