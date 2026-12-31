//! Finds a node for a new VM, and creates it there exactly once.

mod images;
mod managed;

use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::{Arc, PoisonError, Weak},
    time::Duration,
};

use futures_util::{
    StreamExt as _,
    future::{join_all, try_join_all},
    stream::FuturesUnordered,
};
use roost_api::{
    CommitRequest, CreateVm, NoBody, NoPath, OutcomeRequest, PlanReply, PlanRequest, Problem,
    ProblemCode, ReleaseRequest, VmCreated,
    ops::{
        NODERPC_ADVERT, NODERPC_COMMIT, NODERPC_CREATED, NODERPC_OUTCOME, NODERPC_QUOTE,
        NODERPC_RELEASE, NODERPC_RESERVE,
    },
};
use roost_auth::{Permit, Principal, RequestTarget, Signed, Target};
use roost_fleet_core::{
    AdvertFacts, CallerEvidence, Candidate, CommitReply, Coordinator, CoordinatorIn,
    CoordinatorOut, ImageFacts, Lost, NodeRecord, OutcomeReply, PlacementAsk, PlacementOutcome,
    QuoteReply, QuoteRequest, REPLY_DEADLINE, RESERVATION_TTL, Refusal, RefusalClass, Requirements,
    Reservation, ReserveReply, ReserveRequest, VmRecord, decide, requirements, unsuitable,
};
use roost_service::{failpoint, settings};
use roost_spec::{Completed, ImageRef, Lifetime, PlacementSpec, VmSpec};
use roost_store::Expect;
use roost_types::{
    Blake3, Bytes64, Manager, Millis, Name, NodeId, ReservationId, UnixMillis, VmId, VmRef,
};
use tokio::{
    sync::Mutex,
    time::{Instant, MissedTickBehavior, interval, sleep, timeout_at},
};

use crate::{
    FleetNode,
    errors::internal,
    peers::CallError,
    records::{AbortRecord, CommitRecord, CommitState, forget},
    routing::{Claim, drop_former},
};

/// A little longer than the coordinator waits, so that it sees the reason and not only a silence.
const REPLY: Duration = Duration::from_millis(REPLY_DEADLINE.0 + 500);
const CREATED: Duration = Duration::from_secs(10);
/// How long a commit can still be on its way. After this, a node without the VM will never have it.
const SETTLED: Millis = Millis(4 * RESERVATION_TTL.0);
/// How long a repeated create is sent to the node that got the first one.
const REMEMBERED: Millis = Millis(24 * 60 * 60 * 1000);
const SWEEP: Duration = Duration::from_secs(5);

/// One create, whoever repeats it.
struct Placing<'a> {
    project: Name,
    name: Name,
    permit: &'a Permit,
    caller: &'a Principal,
    ask: PlacementAsk,
    quote: QuoteRequest,
    reserve: ReserveRequest,
}

impl Placing<'_> {
    fn is_leased(&self) -> bool {
        self.reserve.evidence.lease.is_some()
    }

    fn commit(&self, node: NodeId, state: CommitState, at: UnixMillis) -> CommitRecord {
        CommitRecord {
            vm: self.ask.vm,
            create: self.ask.create,
            caller: self.caller.clone(),
            node,
            at,
            state,
            leased: self.is_leased(),
        }
    }
}

/// Answers with what became of a commit.
enum Fate {
    Placed(Signed<VmRecord>),
    /// The node does not have the VM and will not get it.
    Gone,
    /// The node had the VM, and somebody has deleted it since.
    Deleted,
    Unknown(String),
}

impl FleetNode {
    fn unknown(&self, caller: &Principal, node: NodeId, vm: VmId, why: &str) -> Problem {
        let node = self.called(node);
        let detail = format!("the node {node} did not say whether it created the VM: {why}");
        // Others do not know where this one is looking for a place, and could find another.
        let me = self.called(self.deps.node.id);
        let hint = format!(
            "send the same request again with the id {vm} to find out, and to the same node, {me}"
        );
        hinted(
            caller,
            Problem::new(ProblemCode::OutcomeUnknown, detail),
            hint,
        )
    }

    pub(crate) async fn explain(
        &self,
        permit: &Permit,
        request: PlanRequest,
        manager: Option<&Manager>,
    ) -> Result<PlanReply, Problem> {
        let spec = &request.spec;
        let caller = permit.principal();
        let caller = caller.ok_or_else(|| internal("nobody asks for this plan"))?;
        let mut pins = self.own_pins(spec).await?;
        let images = self.image_facts(spec, &pins, caller).await?;
        let holder = match request.id {
            Some(vm) => self.holder_of(vm, &request.project).await?,
            None => None,
        };
        let is_made = async {
            match request.id {
                // It may be gone by now. Then the create says so, and not the plan.
                Some(vm) if holder.is_none() => Ok(self.commit_of(vm).await?.is_some()),
                _ => Ok(holder.is_some()),
            }
        };
        let completed = self.completed(caller, manager, spec, &request.project, is_made);
        let completed = completed.await?;
        let requirements = self.requirements(&completed, &images, &request.project);
        let placement = &completed.spec.placement;
        if let Some(holder) = &holder {
            self.check_holder(caller, holder, placement)?;
        }
        let near = placement.prefer.near.as_ref();
        let near = self.near(caller, &request.project, near).await;
        let roster = self.replica.roster();
        let unknown = images::unknown(spec, &pins, &images);
        let preferred = requirements.without_fallback();
        let could_run = |candidates: &[Candidate]| {
            let chosen = decide(&preferred, placement, candidates, &roster).chosen;
            let has_images = |node: &NodeId| {
                let candidate = candidates.iter().find(|candidate| candidate.node == *node);
                candidate.is_some_and(|candidate| images::has_all(&unknown, candidate))
            };
            chosen.iter().any(|scored| has_images(&scored.node))
        };
        let may_go_to = |node: &NodeRecord| requirements.may_run_on(placement, node);
        let mut candidates = self.candidates(near, may_go_to, could_run).await;
        pins.extend(images::elsewhere(
            &unknown,
            placement,
            &mut candidates,
            &roster,
        )?);
        let decision = decide(&requirements, placement, &candidates, &roster);
        // The VM of an earlier request says itself how long it lives.
        let best = decision.chosen.first().filter(|_| holder.is_none());
        let best = best.and_then(|best| candidates.iter().find(|it| it.node == best.node));
        let lifetime = best.and_then(|node| self.lifetime_on(node, caller, manager, &request));
        let decision = match holder {
            Some(holder) => decision.held_by(&holder.node),
            None => decision,
        };
        Ok(PlanReply {
            decision,
            pins,
            lifetime,
        })
    }

    /// How long the VM would live there. It comes from settings that the caller may not be allowed to
    /// read, so only whoever could read it from the new VM hears it.
    fn lifetime_on(
        &self,
        node: &Candidate,
        caller: &Principal,
        manager: Option<&Manager>,
        request: &PlanRequest,
    ) -> Option<Lifetime> {
        let PlanRequest { project, spec, .. } = request;
        let new = Target::new_vm(project.clone(), node.node);
        self.may_see(caller, &new).ok()?;
        let limits = &node.facts.as_ref().ok()?.limits;
        let roster = self.replica.roster();
        let context = roster.auth(self.deps.node.id, self.deps.clock.now());
        settings::lifetime_on(&context, caller, manager, spec, project, limits).ok()
    }

    /// What every node can do. Whoever takes longer than the others is waited for only if the VM may
    /// go there, and none of those that answered `could_run` it.
    async fn candidates(
        &self,
        near: Option<NodeId>,
        may_go_to: impl Fn(&NodeRecord) -> bool,
        could_run: impl Fn(&[Candidate]) -> bool,
    ) -> Vec<Candidate> {
        let failures = self.peers.recent_failures();
        let candidate = |node, facts, rtt| Candidate {
            node,
            facts,
            rtt: near.map_or(rtt, |near| (near == node).then_some(Millis(0))),
            recent_failures: failures.get(&node).copied().unwrap_or(0),
        };
        let others = self.peers.others();
        let ask = async |node| (node, self.facts_of(node, REPLY).await);
        let mut asked: FuturesUnordered<_> = others.iter().map(ask).collect();
        let soon = Instant::now() + self.quote_timeout();
        let heard = async {
            let mut heard = Vec::new();
            while let Ok(Some((node, (facts, rtt)))) = timeout_at(soon, asked.next()).await {
                heard.push(candidate(node.id, facts, Some(rtt)));
            }
            heard
        };
        // At once, because looking at itself may take this node longer than the others have.
        let (own, mut candidates) = tokio::join!(self.own_facts(), heard);
        let own = own.map_err(|problem| problem.detail);
        candidates.push(candidate(self.deps.node.id, own, Some(Millis(0))));
        loop {
            let is_silent = |node: &&NodeRecord| candidates.iter().all(|it| it.node != node.id);
            if !others.iter().filter(is_silent).any(&may_go_to) || could_run(&candidates) {
                break;
            }
            let Some((node, (facts, rtt))) = asked.next().await else {
                break;
            };
            candidates.push(candidate(node.id, facts, Some(rtt)));
        }
        for node in &others {
            if !candidates.iter().any(|candidate| candidate.node == node.id) {
                let why = Err("did not answer in time".to_owned());
                candidates.push(candidate(node.id, why, None));
            }
        }
        candidates
    }

    /// Whether a repeated request may lead to the VM that an earlier one made.
    fn check_holder(
        &self,
        caller: &Principal,
        holder: &Claim,
        placement: &PlacementSpec,
    ) -> Result<(), Problem> {
        // Whoever may not see it learns no more than that the id is taken.
        self.may_see(caller, &holder.target())
            .map_err(|_| conflict())?;
        let reasons = unsuitable(placement, &holder.node);
        if reasons.is_empty() {
            return Ok(());
        }
        let detail = format!(
            "the VM {} is on the node {} already, which {}",
            holder.record.vm,
            holder.node.name,
            reasons.join(" and ")
        );
        Err(Problem::new(ProblemCode::AlreadyExists, detail))
    }

    /// Another VM has the name. Its node may say so without having it, so whoever is stopped by
    /// that has to hear which one it is.
    fn taken(&self, caller: &Principal, claim: &Claim) -> Problem {
        let Claim { node, record, .. } = claim;
        tracing::info!(node = %node.name, vm = %record.vm, name = %record.name, "the name is taken");
        if self.may_see(caller, &claim.target()).is_err() {
            return conflict();
        }
        let detail = format!(
            "another VM has this name: {} on the node {}, with the id {}",
            record.name, node.name, record.vm
        );
        Problem::new(ProblemCode::AlreadyExists, detail)
    }

    /// Like a new VM, one that gets another name does not wait for a node that does not answer.
    pub(crate) async fn check_new_name(
        &self,
        name: &Name,
        project: &Name,
        vm: VmId,
        caller: &Principal,
    ) -> Result<(), Problem> {
        let name = VmRef::Name(name.clone());
        let mut claims = self.own_claims(&name, project).await?;
        claims.extend(self.elsewhere(&[name], project).await);
        match claims.iter().find(|claim| claim.record.vm != vm) {
            Some(other) => Err(self.taken(caller, other)),
            None => Ok(()),
        }
    }

    /// Every node fills in a spec by itself, so this comes to what the chosen one will make of it.
    async fn completed(
        &self,
        caller: &Principal,
        manager: Option<&Manager>,
        spec: &VmSpec,
        project: &Name,
        is_made: impl Future<Output = Result<bool, Problem>>,
    ) -> Result<Completed, Problem> {
        let roster = self.replica.roster();
        let context = roster.auth(self.deps.node.id, self.deps.clock.now());
        settings::complete_or_find(&context, caller, manager, spec, project, is_made).await
    }

    fn requirements(
        &self,
        completed: &Completed,
        images: &BTreeMap<ImageRef, ImageFacts>,
        project: &Name,
    ) -> Requirements {
        let roster = self.replica.roster();
        let levels = settings::levels(roster.policy(), project);
        requirements(&completed.spec, images).with_defaults(completed, &levels)
    }

    pub(crate) async fn has_made(&self, vm: VmId, project: &Name) -> Result<bool, Problem> {
        let is_noted = self.commit_of(vm).await?.is_some();
        Ok(is_noted || self.holder_of(vm, project).await?.is_some())
    }

    pub(crate) async fn own_facts(&self) -> Result<AdvertFacts, Problem> {
        let advert = self.deps.late.admission()?.advert().await?;
        let advert = advert.verify(&self.deps.node.signer.public())?;
        (advert.facts()).map_err(|unreadable| internal(unreadable.to_string()))
    }

    pub(crate) async fn facts_of(
        &self,
        node: &NodeRecord,
        within: Duration,
    ) -> (Result<AdvertFacts, String>, Millis) {
        let clock = &self.deps.clock;
        let asked = clock.monotonic();
        let reply = (self.peers).call(node, &NODERPC_ADVERT, &NoPath {}, &NoBody, within);
        let reply = reply.await;
        let rtt = clock.monotonic().saturating_sub(asked);
        let facts = match reply {
            Ok(reply) => match self.peers.learn_advert(node, &reply.advert) {
                Ok(facts) => facts.map_err(|unreadable| unreadable.to_string()),
                Err(problem) => Err(problem.detail),
            },
            Err(CallError::Refused(problem)) => {
                Err(format!("does not say what it can do: {}", problem.detail))
            }
            Err(error) => Err(format!("did not answer: {error}")),
        };
        (facts, rtt)
    }

    /// The node with the VM that the new one should be close to. A preference ends no request, and
    /// the plan must not tell whether there is a VM that the caller may not see.
    async fn near(&self, caller: &Principal, project: &Name, vm: Option<&Name>) -> Option<NodeId> {
        let found = self.find_vm(&VmRef::Name(vm?.clone()), project).await;
        let record = found.ok()?.peek_unverified().ok()?;
        let target = Target::vm(record.vm, record.node, record.project, record.chain);
        self.may_see(caller, &target).ok()?;
        Some(record.node)
    }

    pub(crate) fn quote_timeout(&self) -> Duration {
        Duration::from_millis(self.quote_deadline.0)
    }

    pub(crate) async fn create_vm(
        &self,
        permit: &Permit,
        request: CreateVm,
        body: Vec<u8>,
        evidence: CallerEvidence,
        manager: Option<Manager>,
    ) -> Result<VmCreated, Problem> {
        let vm = request
            .id
            .ok_or_else(|| internal("a create reached placement without an id"))?;
        let is_leased = evidence.lease.is_some();
        let created = self.try_create(vm, permit, request, body, evidence, manager);
        let created = created.await;
        let is_used =
            (created.as_ref()).is_ok_and(|created| created.vm.metadata.id == vm.to_string());
        if is_leased && !is_used {
            self.return_lease(vm).await;
        }
        created
    }

    async fn try_create(
        &self,
        vm: VmId,
        permit: &Permit,
        request: CreateVm,
        body: Vec<u8>,
        evidence: CallerEvidence,
        manager: Option<Manager>,
    ) -> Result<VmCreated, Problem> {
        let caller = permit.principal();
        let caller = caller.ok_or_else(|| internal("nobody asks for this VM"))?;
        let RequestTarget::Place { nodes, .. } = evidence.proof.peek_unverified()?.target else {
            let detail = "the request names no nodes that may run the VM";
            return Err(Problem::new(ProblemCode::Invalid, detail));
        };
        let create = Blake3::of(&body);
        let facts = (self.image_facts(&request.spec, &request.pins, caller)).await?;
        let is_made = self.has_made(vm, &request.project);
        let (spec, project) = (&request.spec, &request.project);
        let completed = self.completed(caller, manager.as_ref(), spec, project, is_made);
        let completed = completed.await?;
        let requirements = self.requirements(&completed, &facts, &request.project);
        let placement = completed.spec.placement.clone();
        let near = placement.prefer.near.as_ref();
        let near = self.near(caller, &request.project, near).await;
        let placing = Placing {
            permit,
            caller,
            project: request.project.clone(),
            name: request.name.clone(),
            ask: PlacementAsk {
                vm,
                create,
                nodes,
                requirements,
                placement,
                near,
                recent_failures: self.peers.recent_failures(),
            },
            quote: QuoteRequest {
                vm,
                create,
                evidence: evidence.clone(),
            },
            reserve: ReserveRequest {
                vm,
                create: Bytes64(body),
                evidence,
                manager: manager.clone(),
            },
        };
        match manager {
            Some(manager) => {
                self.create_managed(placing, manager, request.project, request.name)
                    .await
            }
            None => self.create_once(placing).await,
        }
    }

    fn gate(&self, key: String) -> Arc<Mutex<()>> {
        let mut gates = self.gates.lock().unwrap_or_else(PoisonError::into_inner);
        gates.retain(|_, gate| Arc::strong_count(gate) > 1);
        gates.entry(key).or_default().clone()
    }

    /// Only whoever holds this decides what becomes of the VM, and writes its commit record.
    fn gate_of(&self, vm: VmId) -> Arc<Mutex<()>> {
        self.gate(format!("vm/{vm}"))
    }

    /// Creates the VM unless an earlier request with the same id did.
    async fn create_once(&self, mut placing: Placing<'_>) -> Result<VmCreated, Problem> {
        let vm = placing.ask.vm;
        // A caller that got no answer in time repeats the request while the first one still runs.
        let _one_at_a_time = self.gate_of(vm).lock_owned().await;
        if let Some(before) = self.commit_of(vm).await? {
            let is_same = (&before.caller, before.create) == (placing.caller, placing.ask.create);
            match self.fate(&before).await {
                Fate::Placed(_) if !is_same => return Err(conflict()),
                Fate::Placed(record) => return self.finish(&placing, record).await,
                // A request creates only one VM.
                Fate::Deleted if is_same => {
                    return Err(self.gone(before.node, &placing).await);
                }
                Fate::Deleted => return Err(deleted(vm)),
                Fate::Gone => self.forget_commit(vm).await?,
                Fate::Unknown(why) => {
                    return Err(self.unknown(placing.caller, before.node, vm, &why));
                }
            }
        }
        self.look_elsewhere(&mut placing).await?;
        let outcome = self.place(&placing).await?;
        let record = self.placed(&placing, outcome).await?;
        self.finish(&placing, record).await
    }

    /// The node that gets the VM looks only at its own for the name and the id. Best effort, since a
    /// node that does not answer must not keep all others from getting new VMs.
    async fn look_elsewhere(&self, placing: &mut Placing<'_>) -> Result<(), Problem> {
        let vm = VmRef::Id(placing.ask.vm);
        let name = VmRef::Name(placing.name.clone());
        let mut claims = self.own_claims(&vm, &placing.project).await?;
        claims.extend(self.own_claims(&name, &placing.project).await?);
        claims.extend(self.elsewhere(&[vm, name], &placing.project).await);
        drop_former(&mut claims);
        let (same, others): (Vec<_>, Vec<_>) =
            (claims.into_iter()).partition(|claim| claim.record.vm == placing.ask.vm);
        if let Some(other) = others.first() {
            return Err(self.taken(placing.caller, other));
        }
        if let Some(holder) = same.first() {
            self.check_holder(placing.caller, holder, &placing.ask.placement)?;
            // A node for which the caller did not sign would refuse to say that it is theirs.
            if !placing.ask.nodes.contains(&holder.node.id) {
                return Err(conflict());
            }
            placing.ask.nodes = vec![holder.node.id];
        }
        Ok(())
    }

    async fn placed(
        &self,
        placing: &Placing<'_>,
        outcome: PlacementOutcome,
    ) -> Result<Signed<VmRecord>, Problem> {
        let vm = placing.ask.vm;
        let (code, detail) = match outcome {
            PlacementOutcome::Placed(record, _) => return Ok(record),
            PlacementOutcome::NoCandidate(decision) => {
                return Err(Problem::no_candidate(&decision));
            }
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
            PlacementOutcome::Conflict(_) => return Err(conflict()),
            PlacementOutcome::Deleted(node) => {
                return Err(self.gone(node, placing).await);
            }
            PlacementOutcome::OutcomeUnknown(node) => {
                return Err(self.unknown(placing.caller, node, vm, "the answer was lost"));
            }
        };
        Err(Problem::new(code, detail))
    }

    async fn finish(
        &self,
        placing: &Placing<'_>,
        record: Signed<VmRecord>,
    ) -> Result<VmCreated, Problem> {
        let node = record.peek_unverified()?.node;
        let mut state = CommitState::Placed;
        if placing.is_leased()
            && let Err(problem) = self.deps.late.workload()?.settle(record).await
        {
            // The sweep tells the home node later.
            state = CommitState::Sent;
            tracing::warn!(vm = %placing.ask.vm, detail = %problem.detail, "cannot settle a lease");
        }
        let now = self.deps.clock.now();
        self.note_commit(placing.commit(node, state, now)).await?;
        failpoint!("place.after_commit");
        self.created_at(node, placing).await
    }

    async fn created_at(&self, node: NodeId, placing: &Placing<'_>) -> Result<VmCreated, Problem> {
        if node == self.deps.node.id {
            let same = placing.quote.clone();
            return (self.tell_created(placing.caller, same, &placing.project)).await;
        }
        let request = &placing.reserve;
        let record = self.peers.node(&node)?;
        let reply = (self.peers).call(&record, &NODERPC_CREATED, &NoPath {}, request, CREATED);
        reply.await.map_err(|error| match error {
            // The VM is there, only the signature is too old to ask for it.
            CallError::Refused(problem) if problem.status != 401 => *problem,
            error => self.unknown(placing.caller, node, placing.ask.vm, &error.to_string()),
        })
    }

    /// Why there is no VM although `node` made it for this very request. If its create failed, the
    /// VM went with it, and the caller has to hear of that and not of a deletion.
    async fn gone(&self, node: NodeId, placing: &Placing<'_>) -> Problem {
        let vm = placing.ask.vm;
        if self.own_or_peer(node).is_none() {
            return deleted(vm);
        }
        let Err(problem) = self.created_at(node, placing).await else {
            return deleted(vm);
        };
        match problem.code {
            ProblemCode::AlreadyExists => problem,
            // It takes no signature from before its start.
            ProblemCode::OutcomeUnknown => {
                let hint = "if its create failed, the same request sent again says why";
                hinted(placing.caller, deleted(vm), hint.to_owned())
            }
            _ => {
                let used = format!("the id {vm} is used up, so create the VM again without it");
                let hints: Vec<_> = problem.hint.clone().into_iter().chain([used]).collect();
                hinted(placing.caller, problem, hints.join("; "))
            }
        }
    }

    /// Gives back what the home node set aside for a VM that was not created.
    async fn return_lease(&self, vm: VmId) {
        let released = async {
            let _one_at_a_time = self.gate_of(vm).lock_owned().await;
            // Then the VM may exist, and the sweep finds out.
            if self.commit_of(vm).await?.is_some() {
                return Ok(());
            }
            self.deps.late.workload()?.release(vm).await
        };
        if let Err(problem) = released.await {
            tracing::warn!(%vm, detail = %problem.detail, "cannot give a lease back");
        }
    }

    async fn commit_of(&self, vm: VmId) -> Result<Option<CommitRecord>, Problem> {
        let key = vm.to_string();
        let commit = self.deps.store.read(move |tx| tx.get::<CommitRecord>(&key));
        Ok(commit.await?.map(|row| row.record))
    }

    async fn note_commit(&self, record: CommitRecord) -> Result<(), Problem> {
        let written = self
            .deps
            .store
            .write(move |tx| tx.put(&record, Expect::Any));
        Ok(written.await.map(drop)?)
    }

    async fn forget_commit(&self, vm: VmId) -> Result<(), Problem> {
        let key = vm.to_string();
        let deleted = (self.deps.store).write(move |tx| forget::<CommitRecord>(tx, &key));
        Ok(deleted.await?)
    }

    /// What became of a commit. The node that got it is the only one that can know.
    async fn fate(&self, commit: &CommitRecord) -> Fate {
        let gone = || match commit.state {
            CommitState::Placed => Fate::Deleted,
            CommitState::Sent => Fate::Gone,
        };
        // An answer is as old as the question, and the commit may have arrived since.
        let is_settled = commit.at.after(SETTLED) < self.deps.clock.now();
        match self.ask_outcome(commit.node, commit.vm).await {
            Ok(OutcomeReply::Committed(record)) => match self.own_or_peer(commit.node) {
                Some(node)
                    if (self.check_record(&node, &record))
                        .is_ok_and(|content| content.vm == commit.vm) =>
                {
                    Fate::Placed(record)
                }
                _ => Fate::Unknown("it sent a record that is not valid".to_owned()),
            },
            // A commit takes as long as it takes to copy an image.
            Ok(OutcomeReply::Reserved) => Fate::Unknown("it is not finished".to_owned()),
            Ok(OutcomeReply::Released) => Fate::Deleted,
            Ok(OutcomeReply::Unknown) if is_settled || commit.state == CommitState::Placed => {
                gone()
            }
            Ok(OutcomeReply::Unknown) => Fate::Unknown("the request may still arrive".to_owned()),
            // It took its VMs along, or they went with it.
            Err(_) if self.own_or_peer(commit.node).is_none() => gone(),
            Err(Lost(why)) => Fate::Unknown(why),
        }
    }

    /// The name of a node for people.
    fn called(&self, node: NodeId) -> String {
        (self.own_or_peer(node)).map_or_else(|| node.to_string(), |node| node.name.to_string())
    }

    fn own_or_peer(&self, node: NodeId) -> Option<NodeRecord> {
        self.replica.roster().node(&node).cloned()
    }

    /// Runs the coordinator until it has an outcome. An answer that comes after that is dropped, and
    /// what it reserved lapses.
    async fn place(&self, placing: &Placing<'_>) -> Result<PlacementOutcome, Problem> {
        let clock = &self.deps.clock;
        let vm = placing.ask.vm;
        let mut coordinator = Coordinator::new(placing.ask.clone(), self.replica.roster())
            .with_quote_deadline(self.quote_deadline);
        let mut todo = coordinator.step(clock.monotonic(), CoordinatorIn::Tick);
        let mut asked: FuturesUnordered<Pin<Box<dyn Future<Output = CoordinatorIn> + Send + '_>>> =
            FuturesUnordered::new();
        let mut wake_at = None;
        loop {
            for out in std::mem::take(&mut todo) {
                match out {
                    CoordinatorOut::Quote(node) => asked.push(Box::pin(async move {
                        CoordinatorIn::Quote(node, self.ask_quote(node, placing).await)
                    })),
                    CoordinatorOut::Reserve(node) => {
                        failpoint!("place.after_decide");
                        asked.push(Box::pin(async move {
                            CoordinatorIn::Reserve(node, self.ask_reserve(node, placing).await)
                        }));
                    }
                    CoordinatorOut::Commit(node, reservation) => {
                        failpoint!("place.after_reserve");
                        self.note_commit(placing.commit(node, CommitState::Sent, clock.now()))
                            .await?;
                        asked.push(Box::pin(self.ask_commit(node, reservation)));
                    }
                    CoordinatorOut::NotMade(_) => self.forget_commit(vm).await?,
                    CoordinatorOut::Release(node, reservation) => {
                        // It lapses anyway, and this placement goes on without it.
                        if let Err(problem) = self.give_back(node, reservation, vm).await {
                            let detail = problem.detail;
                            tracing::warn!(%node, %vm, %detail, "cannot give a reservation back");
                        }
                    }
                    CoordinatorOut::WakeAt(at) => wake_at = Some(at),
                    CoordinatorOut::Finished(outcome) => return Ok(outcome),
                }
            }
            let at = wake_at.ok_or_else(|| internal("the placement waits for nothing"))?;
            let wait = Duration::from_millis(at.saturating_sub(clock.monotonic()).0);
            let input = tokio::select! {
                Some(answer) = asked.next() => answer,
                () = sleep(wait) => CoordinatorIn::Tick,
            };
            todo = coordinator.step(clock.monotonic(), input);
        }
    }

    fn peer(&self, node: NodeId) -> Result<NodeRecord, Lost> {
        self.own_or_peer(node)
            .ok_or_else(|| Lost("it is not in the fleet".to_owned()))
    }

    async fn ask_quote(&self, node: NodeId, placing: &Placing<'_>) -> Result<QuoteReply, Lost> {
        if node == self.deps.node.id {
            let quote = async {
                let admission = self.deps.late.admission()?;
                admission.quote(placing.caller, placing.quote.clone()).await
            };
            return quote.await.map_err(|problem| Lost(problem.detail));
        }
        let peer = self.peer(node)?;
        let ask = &placing.quote;
        let reply = (self.peers).call(&peer, &NODERPC_QUOTE, &NoPath {}, ask, REPLY);
        let reply = reply.await?;
        if let QuoteReply::Offer { advert } = &reply
            && let Err(problem) = self.peers.learn_advert(&peer, advert)
        {
            return Err(Lost(problem.detail));
        }
        Ok(reply)
    }

    async fn ask_reserve(&self, node: NodeId, placing: &Placing<'_>) -> Result<ReserveReply, Lost> {
        let ask = &placing.reserve;
        let refused = |problem: Problem| {
            let class = match (problem.code, problem.status) {
                // Another node may have another backend, or a later version of roost.
                (ProblemCode::Unsupported, _) => RefusalClass::Unsupported,
                // Whatever is wrong with the request is wrong for every node.
                (_, 400 | 422) => RefusalClass::Invalid,
                _ => RefusalClass::Internal,
            };
            Ok(ReserveReply::Refuse(Refusal {
                class,
                reason: problem.detail,
                field: None,
                unsupported: problem.fields,
            }))
        };
        if node == self.deps.node.id {
            let reserve = async {
                let admission = self.deps.late.admission()?;
                admission.reserve(placing.permit, ask.clone()).await
            };
            return reserve.await.or_else(refused);
        }
        let peer = self.peer(node)?;
        match (self
            .peers
            .call(&peer, &NODERPC_RESERVE, &NoPath {}, ask, REPLY))
        .await
        {
            Err(CallError::Refused(problem)) => refused(*problem),
            reply => Ok(reply?),
        }
    }

    async fn ask_commit(&self, node: NodeId, reservation: Signed<Reservation>) -> CoordinatorIn {
        let is_deleted = |problem: &Problem| problem.code == ProblemCode::AlreadyExists;
        let had_no_effect = |reason| CoordinatorIn::NoCommit(node, Lost(reason));
        if node == self.deps.node.id {
            let commit = async { self.deps.late.admission()?.commit(reservation).await };
            return match commit.await {
                Ok(reply) => CoordinatorIn::Commit(node, Ok(reply)),
                Err(problem) if is_deleted(&problem) => CoordinatorIn::Deleted(node),
                // A commit that fails stores nothing.
                Err(problem) => had_no_effect(problem.detail),
            };
        }
        let peer = match self.peer(node) {
            Ok(peer) => peer,
            Err(Lost(why)) => return had_no_effect(why),
        };
        let ask = CommitRequest { reservation };
        let is_final = |reply: &_| !matches!(reply, CommitReply::Pending);
        let reply =
            (self.peers).call_until(&peer, &NODERPC_COMMIT, &NoPath {}, &ask, REPLY, is_final);
        match reply.await {
            Err(CallError::Unsent(why)) => had_no_effect(why),
            Err(CallError::Refused(problem)) if is_deleted(&problem) => {
                CoordinatorIn::Deleted(node)
            }
            reply => CoordinatorIn::Commit(node, reply.map_err(Lost::from)),
        }
    }

    async fn ask_outcome(&self, node: NodeId, vm: VmId) -> Result<OutcomeReply, Lost> {
        if node == self.deps.node.id {
            let outcome = async { self.deps.late.admission()?.outcome(vm).await };
            return outcome.await.map_err(|problem| Lost(problem.detail));
        }
        let peer = self.peer(node)?;
        let ask = OutcomeRequest { vm };
        Ok((self
            .peers
            .call(&peer, &NODERPC_OUTCOME, &NoPath {}, &ask, REPLY))
        .await?)
    }

    /// Writes down first that the reservation has to go back, so that a crash does not keep the
    /// capacity of another node.
    async fn give_back(
        &self,
        node: NodeId,
        reservation: ReservationId,
        vm: VmId,
    ) -> Result<(), Problem> {
        if node == self.deps.node.id {
            return self.deps.late.admission()?.release(reservation, vm).await;
        }
        let record = AbortRecord {
            reservation,
            vm,
            node,
            lapses_at: self.deps.clock.now().after(RESERVATION_TTL),
        };
        let written = self
            .deps
            .store
            .write(move |tx| tx.put(&record, Expect::Any));
        written.await?;
        self.sweep_soon.notify_one();
        Ok(())
    }

    async fn sweep_aborts(&self, now: UnixMillis) -> Result<(), Problem> {
        let aborts = self.deps.store.read(|tx| tx.list::<AbortRecord>()).await?;
        // At once, so that nodes that are away do not hold up what is meant for the others.
        try_join_all(
            aborts
                .into_iter()
                .map(|row| self.sweep_abort(row.record, now)),
        )
        .await?;
        Ok(())
    }

    async fn sweep_abort(&self, abort: AbortRecord, now: UnixMillis) -> Result<(), Problem> {
        let is_done = abort.lapses_at <= now
            || match self.own_or_peer(abort.node) {
                None => true,
                Some(peer) => {
                    let ask = ReleaseRequest {
                        reservation: abort.reservation,
                        vm: abort.vm,
                    };
                    let call = &NODERPC_RELEASE;
                    let released = self.peers.call(&peer, call, &NoPath {}, &ask, REPLY);
                    !matches!(
                        released.await,
                        Err(CallError::Unsent(_) | CallError::Unanswered(_))
                    )
                }
            };
        if is_done {
            let key = abort.reservation.to_string();
            let forgotten = (self.deps.store).write(move |tx| forget::<AbortRecord>(tx, &key));
            forgotten.await?;
        }
        Ok(())
    }

    /// Finds out about commits without an answer, so that a guest's capacity does not stay taken.
    async fn sweep_commits(&self, now: UnixMillis) -> Result<(), Problem> {
        let commits = self.deps.store.read(|tx| tx.list::<CommitRecord>()).await?;
        let commits = commits.into_iter().map(|row| row.record);
        let due = commits.filter(|commit| is_due(commit, now));
        join_all(due.map(async |commit| {
            // Whoever is creating the VM asks for itself what became of the commit.
            let Ok(_alone) = self.gate_of(commit.vm).try_lock_owned() else {
                return;
            };
            if let Err(problem) = self.close_commit(commit.vm, now).await {
                let detail = problem.detail;
                tracing::warn!(vm = %commit.vm, %detail, "cannot finish a placement");
            }
        }))
        .await;
        Ok(())
    }

    /// The caller holds the gate of the VM.
    async fn close_commit(&self, vm: VmId, now: UnixMillis) -> Result<(), Problem> {
        let commit = self.commit_of(vm).await?;
        let Some(commit) = commit.filter(|commit| is_due(commit, now)) else {
            return Ok(());
        };
        if commit.state == CommitState::Placed {
            return self.forget_commit(vm).await;
        }
        match self.fate(&commit).await {
            Fate::Placed(record) => {
                if commit.leased {
                    self.deps.late.workload()?.settle(record).await?;
                }
                self.note_commit(CommitRecord {
                    at: now,
                    state: CommitState::Placed,
                    ..commit
                })
                .await
            }
            fate @ (Fate::Gone | Fate::Deleted) => {
                if commit.leased {
                    self.deps.late.workload()?.release(commit.vm).await?;
                }
                if matches!(fate, Fate::Gone) {
                    return self.forget_commit(commit.vm).await;
                }
                self.note_commit(CommitRecord {
                    at: now,
                    state: CommitState::Placed,
                    ..commit
                })
                .await
            }
            Fate::Unknown(_) => Ok(()),
        }
    }
}

/// Finishes what placements left behind, also those of an earlier run of roostd.
pub async fn run(node: Weak<FleetNode>) {
    let Some(soon) = node.upgrade().map(|node| node.sweep_soon.clone()) else {
        return;
    };
    let mut ticks = interval(SWEEP);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ticks.tick() => {}
            () = soon.notified() => {}
        }
        let Some(node) = node.upgrade() else { return };
        if node.deps.late.dialer().is_err() {
            continue;
        }
        let now = node.deps.clock.now();
        let swept = async {
            node.sweep_aborts(now).await?;
            node.sweep_commits(now).await
        };
        if let Err(problem) = swept.await {
            tracing::warn!(detail = %problem.detail, "cannot finish a placement");
        }
    }
}

/// Whether nobody waits for an answer to the commit, or nobody will repeat the create.
fn is_due(commit: &CommitRecord, now: UnixMillis) -> bool {
    let kept = match commit.state {
        CommitState::Sent => RESERVATION_TTL,
        CommitState::Placed => REMEMBERED,
    };
    commit.at.after(kept) < now
}

/// A guest chooses neither the id nor the node.
fn hinted(caller: &Principal, problem: Problem, hint: String) -> Problem {
    match caller {
        Principal::Workload(_) => problem,
        _ => problem.with_hint(hint),
    }
}

pub(crate) fn deleted(vm: VmId) -> Problem {
    let detail = format!("the VM {vm} was created before, and is gone since");
    Problem::new(ProblemCode::AlreadyExists, detail)
}

fn conflict() -> Problem {
    Problem::new(ProblemCode::AlreadyExists, "another VM has this name or id")
}
