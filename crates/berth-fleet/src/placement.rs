use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use berth_api::{CreateVm, PlanReply, PlanRequest, Problem, ProblemCode, VmCreated};
use berth_auth::{Permit, Principal, RequestTarget};
use berth_fleet_core::{
    CallerEvidence, Candidate, CommitReply, Coordinator, CoordinatorIn, CoordinatorOut, Lost,
    PlacementAsk, PlacementOutcome, QuoteRequest, Refusal, RefusalClass, Requirements,
    ReserveRequest, decide, requirements,
};
use berth_service::{PlacementService, failpoint, settings};
use berth_spec::VmSpec;
use berth_types::{Blake3, Bytes64, Millis, Name, NodeId};

use crate::{FleetNode, Handle};

#[async_trait]
impl PlacementService for Handle {
    async fn plan(&self, permit: &Permit, request: PlanRequest) -> Result<PlanReply, Problem> {
        permit.require("placement.plan")?;
        let names: BTreeSet<_> = request.spec.image_names().cloned().collect();
        let pins = if names.is_empty() {
            BTreeMap::new()
        } else {
            self.deps.late.storage()?.pin_images(&names).await?
        };
        let candidate = self.candidate().await;
        let requirements = self.requirements(permit, &request.spec, &request.project)?;
        let candidates = [candidate];
        let decision = decide(
            &requirements,
            &request.spec.placement,
            &candidates,
            &self.replica.roster(),
        );
        Ok(PlanReply { decision, pins })
    }

    async fn create(
        &self,
        permit: &Permit,
        request: CreateVm,
        body: Vec<u8>,
        evidence: CallerEvidence,
        manager: Option<Name>,
    ) -> Result<VmCreated, Problem> {
        if manager.is_some() {
            return Err(Problem::not_implemented("creating managed VMs"));
        }
        let vm = request.id.ok_or_else(|| {
            Problem::new(
                ProblemCode::Internal,
                "a create reached placement without an id",
            )
        })?;
        let RequestTarget::Place { nodes, .. } = evidence.proof.peek_unverified()?.target else {
            return Err(Problem::new(
                ProblemCode::Invalid,
                "the request names no nodes that may run the VM",
            ));
        };
        let create = Blake3::of(&body);
        let requirements = self.requirements(permit, &request.spec, &request.project)?;
        let ask = PlacementAsk {
            vm,
            create,
            nodes,
            requirements,
            placement: request.spec.placement.clone(),
            near: None,
            recent_failures: BTreeMap::new(),
        };
        let quote = QuoteRequest {
            vm,
            create,
            evidence: evidence.clone(),
        };
        let reserve = ReserveRequest {
            vm,
            create: Bytes64(body),
            evidence,
            manager,
        };
        self.place(permit, ask, quote, reserve).await
    }

    async fn managed(
        &self,
        _manager: &Name,
        _project: &Name,
        _name: &Name,
    ) -> Result<NodeId, Problem> {
        Err(Problem::not_implemented("placement.managed"))
    }
}

/// What to do about a node that is not this one, until requests go between nodes.
fn elsewhere<T>(node: NodeId) -> Result<T, Lost> {
    Err(Lost(format!("this version cannot reach the node {node}")))
}

fn caller(permit: &Permit) -> Result<&Principal, Problem> {
    let caller = permit.principal();
    caller.ok_or_else(|| Problem::new(ProblemCode::Internal, "nobody asks for this VM"))
}

impl FleetNode {
    async fn candidate(&self) -> Candidate {
        let own_key = self.deps.node.signer.public();
        let advert = async {
            let advert = self.deps.late.admission()?.advert().await?;
            Ok::<_, Problem>(advert.verify(&own_key)?.into_inner())
        };
        Candidate {
            node: self.deps.node.id,
            offer: advert.await.map_err(|problem| problem.detail),
            rtt: Some(Millis(0)),
            recent_failures: 0,
        }
    }

    fn requirements(
        &self,
        permit: &Permit,
        spec: &VmSpec,
        project: &Name,
    ) -> Result<Requirements, Problem> {
        if spec.placement.prefer.near.is_some() {
            return Err(Problem::not_implemented("placing a VM near another one"));
        }
        let roster = self.replica.roster();
        let context = roster.auth(self.deps.node.id, self.deps.clock.now());
        let completed = settings::complete_for(&context, caller(permit)?, spec, project)?;
        Ok(requirements(&completed.spec, &BTreeMap::new()))
    }

    /// Feeds the coordinator with the answers of this node. Its admission runs in this process, so
    /// an error of it before the commit says that nothing was promised.
    async fn place(
        &self,
        permit: &Permit,
        ask: PlacementAsk,
        quote: QuoteRequest,
        reserve: ReserveRequest,
    ) -> Result<VmCreated, Problem> {
        let (me, vm) = (self.deps.node.id, ask.vm);
        let admission = self.deps.late.admission()?;
        let caller = caller(permit)?;
        let clock = &self.deps.clock;
        let mut coordinator = Coordinator::new(ask, self.replica.roster());
        let mut todo = coordinator.step(clock.monotonic(), CoordinatorIn::Tick);
        let mut wake_at = None;
        loop {
            let mut answers = Vec::new();
            for out in std::mem::take(&mut todo) {
                match out {
                    CoordinatorOut::Quote(node) => {
                        let reply = if node == me {
                            Ok(admission.quote(caller, quote.clone()).await?)
                        } else {
                            elsewhere(node)
                        };
                        answers.push(CoordinatorIn::Quote(node, reply));
                    }
                    CoordinatorOut::Reserve(node) => {
                        failpoint!("place.after_decide");
                        let reply = if node == me {
                            Ok(admission.reserve(permit, reserve.clone()).await?)
                        } else {
                            elsewhere(node)
                        };
                        answers.push(CoordinatorIn::Reserve(node, reply));
                    }
                    CoordinatorOut::Commit(node, reservation) => {
                        failpoint!("place.after_reserve");
                        let reply = if node == me {
                            admission.commit(reservation).await.or_else(refused)
                        } else {
                            elsewhere(node)
                        };
                        answers.push(CoordinatorIn::Commit(node, reply));
                    }
                    CoordinatorOut::Release(node, id) if node == me => {
                        admission.release(id, vm).await?;
                    }
                    CoordinatorOut::Release(..) => {}
                    CoordinatorOut::AskOutcome(node) => {
                        let reply = if node == me {
                            let outcome = admission.outcome(vm).await;
                            outcome.map_err(|problem| Lost(problem.detail))
                        } else {
                            elsewhere(node)
                        };
                        answers.push(CoordinatorIn::Outcome(node, reply));
                    }
                    CoordinatorOut::WakeAt(at) => wake_at = Some(at),
                    CoordinatorOut::Finished(outcome) => {
                        placed(outcome)?;
                        failpoint!("place.after_commit");
                        return admission.created(vm).await;
                    }
                }
            }
            if answers.is_empty() {
                let at = wake_at.take().ok_or_else(|| {
                    Problem::new(ProblemCode::Internal, "the placement waits for nothing")
                })?;
                let wait = at.saturating_sub(clock.monotonic());
                tokio::time::sleep(std::time::Duration::from_millis(wait.0)).await;
                answers.push(CoordinatorIn::Tick);
            }
            for answer in answers {
                todo.extend(coordinator.step(clock.monotonic(), answer));
            }
        }
    }
}

/// A commit that failed in this process stored nothing, which is certain and not a lost answer.
fn refused(problem: Problem) -> Result<CommitReply, Lost> {
    let class = match problem.code {
        ProblemCode::AlreadyExists => RefusalClass::Invalid,
        _ => RefusalClass::Internal,
    };
    Ok(CommitReply::Refuse(Refusal {
        class,
        reason: problem.detail,
        field: None,
        unsupported: Vec::new(),
    }))
}

fn placed(outcome: PlacementOutcome) -> Result<(), Problem> {
    let (code, detail) = match outcome {
        PlacementOutcome::Placed(..) => return Ok(()),
        PlacementOutcome::NoCandidate(decision) => return Err(Problem::no_candidate(&decision)),
        PlacementOutcome::Refused(_, refusal) => {
            let code = match refusal.class {
                RefusalClass::Capacity | RefusalClass::Busy => ProblemCode::NoCapacity,
                RefusalClass::Policy => ProblemCode::Forbidden,
                RefusalClass::Invalid => ProblemCode::Conflict,
                RefusalClass::Unsupported => ProblemCode::Unsupported,
                RefusalClass::Internal => ProblemCode::Internal,
            };
            (code, refusal.reason)
        }
        PlacementOutcome::Conflict(_) => (
            ProblemCode::AlreadyExists,
            "another VM has this name or id".to_owned(),
        ),
        PlacementOutcome::OutcomeUnknown(node) => (
            ProblemCode::OutcomeUnknown,
            format!("the node {node} did not say whether it created the VM"),
        ),
    };
    Err(Problem::new(code, detail))
}
