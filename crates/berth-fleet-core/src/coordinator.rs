use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

use berth_auth::{Signed, SignedPayload};
use berth_spec::{FieldError, PlacementSpec};
use berth_types::{Blake3, Bytes64, Epoch, FleetId, Millis, Name, NodeId, ReservationId, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    CallerEvidence, Candidate, Decision, NodeAdvert, RejectedNode, Requirements, Roster, VmRecord,
    decide, unsuitable,
};

/// How long to wait for a better offer than those that are there.
pub const QUOTE_DEADLINE: Millis = Millis(800);
/// How long a node may take to answer a reserve or a commit, or to make the only offer.
pub const REPLY_DEADLINE: Millis = Millis(5_000);
pub const RESERVATION_TTL: Millis = Millis(15_000);
pub const MAX_ALTERNATES: usize = 3;
const OUTCOME_ASKS: u32 = 3;
const OUTCOME_INTERVAL: Millis = Millis(1_000);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuoteRequest {
    pub vm: VmId,
    /// Digest of the body of the create request.
    pub create: Blake3,
    pub evidence: CallerEvidence,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum QuoteReply {
    Offer {
        advert: Signed<NodeAdvert>,
    },
    Refuse(Refusal),
    /// See [`ReserveReply::Existing`]. Without it a repeated create could choose another node.
    Existing(Signed<VmRecord>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReserveRequest {
    pub vm: VmId,
    /// The exact body of the create request, which the evidence covers.
    pub create: Bytes64,
    pub evidence: CallerEvidence,
    /// The value of the `Berth-Manager` header, which the evidence covers.
    #[serde(default)]
    pub manager: Option<Name>,
}

/// The clock starts at the node that issued it; other nodes only know the length.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reservation {
    pub fleet: FleetId,
    pub id: ReservationId,
    pub vm: VmId,
    pub node: NodeId,
    pub epoch: Epoch,
    /// Digest of the body of the create request.
    pub body: Blake3,
    pub ttl: Millis,
}

impl SignedPayload for Reservation {
    const DOMAIN: &'static str = "berth/reservation/v1";
    const MAX_LEN: usize = 1 << 10;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ReserveReply {
    Reserved(Signed<Reservation>),
    /// The node already has this VM from the same principal and body, so an earlier commit got
    /// through.
    Existing(Signed<VmRecord>),
    /// Another VM has this id or name.
    Conflict,
    Refuse(Refusal),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum CommitReply {
    Committed(Signed<VmRecord>),
    Refuse(Refusal),
    /// Nothing was made and nothing will be.
    Expired,
    /// An earlier commit of the same reservation is not finished. The outcome will tell.
    Pending,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum OutcomeReply {
    Unknown,
    Reserved,
    Committed(Signed<VmRecord>),
    /// The node had the VM, and it is gone.
    Released,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, thiserror::Error)]
#[error("{reason}")]
#[serde(rename_all = "camelCase")]
pub struct Refusal {
    pub class: RefusalClass,
    pub reason: String,
    pub field: Option<String>,
    /// With [`RefusalClass::Unsupported`]: every field that asks for something the node lacks.
    #[serde(default)]
    pub unsupported: Vec<FieldError>,
}

/// After `Invalid` no other node is asked, because it would say the same. `Unsupported` is only about
/// the node that says it: another one may have another backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum RefusalClass {
    Capacity,
    Busy,
    Policy,
    Invalid,
    Unsupported,
    Internal,
}

/// No answer arrived. The request may still have had its effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lost(pub String);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoordinatorIn {
    Quote(NodeId, Result<QuoteReply, Lost>),
    Reserve(NodeId, Result<ReserveReply, Lost>),
    Commit(NodeId, Result<CommitReply, Lost>),
    Outcome(NodeId, Result<OutcomeReply, Lost>),
    /// The first one starts the placement.
    Tick,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoordinatorOut {
    Quote(NodeId),
    Reserve(NodeId),
    Commit(NodeId, Signed<Reservation>),
    Release(NodeId, ReservationId),
    AskOutcome(NodeId),
    /// Send a `Tick` at this time. Replaces every earlier one.
    WakeAt(Millis),
    Finished(PlacementOutcome),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlacementOutcome {
    /// The first of `chosen` is the node that runs the VM, unless the VM existed already.
    Placed(Signed<VmRecord>, Decision),
    /// No node took it. Those that are still in `chosen` were not asked.
    NoCandidate(Decision),
    Refused(NodeId, Refusal),
    /// Another VM on this node has the id or the name.
    Conflict(NodeId),
    /// The answer to the commit was lost, so the VM may exist. Whoever repeats the create has to ask
    /// this node alone, or there could be two of it.
    OutcomeUnknown(NodeId),
}

/// What to place, and where it may go.
#[derive(Clone, Debug)]
pub struct PlacementAsk {
    pub vm: VmId,
    /// Digest of the body of the create request.
    pub create: Blake3,
    /// The nodes that the caller's proof names.
    pub nodes: Vec<NodeId>,
    pub requirements: Requirements,
    pub placement: PlacementSpec,
    /// The node with the VM that `prefer.near` names.
    pub near: Option<NodeId>,
    /// See [`Candidate::recent_failures`].
    pub recent_failures: BTreeMap<NodeId, u32>,
}

#[derive(Clone, Debug)]
enum Phase {
    New,
    Quoting {
        sent: Millis,
        offers: BTreeMap<NodeId, Option<Candidate>>,
    },
    Reserving(NodeId),
    Committing(NodeId),
    /// The commit was sent and no answer came. From here on no other node may be asked.
    InDoubt {
        node: NodeId,
        asks: u32,
    },
    Done,
}

/// Quote, decide, reserve, commit, with fallback to the next best node. Sans-IO.
#[derive(Clone, Debug)]
pub struct Coordinator {
    ask: PlacementAsk,
    roster: Arc<Roster>,
    phase: Phase,
    until: Millis,
    decision: Decision,
    next: VecDeque<NodeId>,
    quote_deadline: Millis,
}

impl Coordinator {
    pub fn new(ask: PlacementAsk, roster: Arc<Roster>) -> Self {
        Self {
            ask,
            roster,
            phase: Phase::New,
            until: Millis(0),
            decision: Decision::default(),
            next: VecDeque::new(),
            quote_deadline: QUOTE_DEADLINE,
        }
    }

    /// Gives the nodes another time to make their offers than [`QUOTE_DEADLINE`].
    pub fn with_quote_deadline(mut self, deadline: Millis) -> Self {
        self.quote_deadline = deadline;
        self
    }

    pub fn vm(&self) -> VmId {
        self.ask.vm
    }

    pub fn nodes(&self) -> &[NodeId] {
        &self.ask.nodes
    }

    /// `now` is a monotonic clock. Answers that come late are fine: a reservation that is no longer
    /// wanted is released.
    pub fn step(&mut self, now: Millis, input: CoordinatorIn) -> Vec<CoordinatorOut> {
        match input {
            CoordinatorIn::Tick => self.tick(now),
            CoordinatorIn::Quote(node, reply) => self.quoted(now, node, reply),
            CoordinatorIn::Reserve(node, reply) => self.reserved(now, node, reply),
            CoordinatorIn::Commit(node, reply) => self.committed(now, node, reply),
            CoordinatorIn::Outcome(node, reply) => self.outcome(node, reply),
        }
    }

    fn tick(&mut self, now: Millis) -> Vec<CoordinatorOut> {
        if matches!(self.phase, Phase::New) {
            return self.start(now);
        }
        if matches!(self.phase, Phase::Done) {
            return Vec::new();
        }
        if now < self.until {
            return vec![CoordinatorOut::WakeAt(self.until)];
        }
        match self.phase {
            Phase::New | Phase::Done => Vec::new(),
            Phase::Quoting { sent, .. } if self.needs_another_offer(now) => {
                vec![self.wait(sent, REPLY_DEADLINE)]
            }
            Phase::Quoting { .. } => self.choose(now),
            Phase::Reserving(node) => self.pass_over(now, node, "did not answer in time"),
            Phase::Committing(node) => self.doubt(now, node, 1),
            Phase::InDoubt { node, asks } if asks < OUTCOME_ASKS => self.doubt(now, node, asks + 1),
            Phase::InDoubt { node, .. } => self.finish(PlacementOutcome::OutcomeUnknown(node)),
        }
    }

    fn start(&mut self, now: Millis) -> Vec<CoordinatorOut> {
        let offers: BTreeMap<_, _> = self.ask.nodes.iter().map(|node| (*node, None)).collect();
        if offers.is_empty() {
            return self.choose(now);
        }
        let mut out: Vec<_> = offers.keys().copied().map(CoordinatorOut::Quote).collect();
        self.phase = Phase::Quoting { sent: now, offers };
        out.push(self.wait(now, self.quote_deadline));
        out
    }

    fn quoted(
        &mut self,
        now: Millis,
        node: NodeId,
        reply: Result<QuoteReply, Lost>,
    ) -> Vec<CoordinatorOut> {
        let facts = match reply {
            Ok(QuoteReply::Existing(record)) if self.may_have_it(node) => {
                return self.existing(now, node, record);
            }
            // By its own word it would get VMs that are not meant for it.
            Ok(QuoteReply::Existing(_)) => Err("says that it has the VM already".to_owned()),
            Ok(QuoteReply::Offer { advert }) => match self.trusted(node, &advert) {
                Some(advert) => advert.facts().map_err(|unreadable| unreadable.to_string()),
                None => Err("sent an offer that this node cannot verify".to_owned()),
            },
            Ok(QuoteReply::Refuse(refusal)) => Err(refusal.reason),
            Err(Lost(why)) => Err(format!("did not answer: {why}")),
        };
        let near = self.ask.near;
        let recent_failures = self.failures(node);
        let Phase::Quoting { sent, offers } = &mut self.phase else {
            return Vec::new();
        };
        let Some(slot) = offers.get_mut(&node) else {
            return Vec::new();
        };
        let rtt = match near {
            Some(near) => (near == node).then_some(Millis(0)),
            None => Some(now.saturating_sub(*sent)),
        };
        slot.get_or_insert(Candidate {
            node,
            facts,
            rtt,
            recent_failures,
        });
        let is_late = now >= sent.saturating_add(self.quote_deadline);
        if offers.values().all(Option::is_some) || (is_late && !self.needs_another_offer(now)) {
            self.choose(now)
        } else {
            Vec::new()
        }
    }

    /// Whether nobody who has answered can take the VM, and somebody else still may.
    fn needs_another_offer(&self, now: Millis) -> bool {
        let Phase::Quoting { sent, offers } = &self.phase else {
            return false;
        };
        let mut silent = offers.iter().filter(|(_, offer)| offer.is_none());
        let is_pointless = now >= sent.saturating_add(REPLY_DEADLINE)
            || !silent.any(|(node, _)| self.may_have_it(*node));
        let here: Vec<_> = offers.values().flatten().cloned().collect();
        !is_pointless && self.judge(&here).chosen.is_empty()
    }

    fn judge(&self, candidates: &[Candidate]) -> Decision {
        let ask = &self.ask;
        decide(&ask.requirements, &ask.placement, candidates, &self.roster)
    }

    fn choose(&mut self, now: Millis) -> Vec<CoordinatorOut> {
        let offers = match std::mem::replace(&mut self.phase, Phase::New) {
            Phase::Quoting { offers, .. } => offers,
            _ => BTreeMap::new(),
        };
        let candidates: Vec<_> = (offers.into_iter())
            .map(|(node, offer)| {
                offer.unwrap_or_else(|| Candidate {
                    node,
                    facts: Err("did not answer in time".to_owned()),
                    rtt: None,
                    recent_failures: self.failures(node),
                })
            })
            .collect();
        self.decision = self.judge(&candidates);
        let chosen = self.decision.chosen.iter().map(|scored| scored.node);
        self.next = chosen.take(1 + MAX_ALTERNATES).collect();
        self.reserve_next(now)
    }

    fn reserve_next(&mut self, now: Millis) -> Vec<CoordinatorOut> {
        let Some(node) = self.next.pop_front() else {
            let decision = std::mem::take(&mut self.decision);
            return self.finish(PlacementOutcome::NoCandidate(decision));
        };
        self.phase = Phase::Reserving(node);
        vec![
            CoordinatorOut::Reserve(node),
            self.wait(now, REPLY_DEADLINE),
        ]
    }

    fn reserved(
        &mut self,
        now: Millis,
        node: NodeId,
        reply: Result<ReserveReply, Lost>,
    ) -> Vec<CoordinatorOut> {
        let reserving = matches!(self.phase, Phase::Reserving(asked) if asked == node);
        match reply {
            Ok(ReserveReply::Existing(record)) => self.existing(now, node, record),
            Ok(ReserveReply::Reserved(signed)) => match self.trusted(node, &signed) {
                Some(reservation) if !reserving => {
                    vec![CoordinatorOut::Release(node, reservation.id)]
                }
                Some(reservation) if reservation.body == self.ask.create => {
                    self.phase = Phase::Committing(node);
                    let wait = self.wait(now, REPLY_DEADLINE);
                    vec![CoordinatorOut::Commit(node, signed), wait]
                }
                _ if reserving => {
                    self.pass_over(now, node, "sent a reservation that this node cannot verify")
                }
                _ => Vec::new(),
            },
            _ if !reserving => Vec::new(),
            Ok(ReserveReply::Conflict) => self.finish(PlacementOutcome::Conflict(node)),
            Ok(ReserveReply::Refuse(refusal)) => self.refused(now, node, refusal),
            Err(Lost(why)) => self.pass_over(now, node, &format!("did not answer: {why}")),
        }
    }

    fn committed(
        &mut self,
        now: Millis,
        node: NodeId,
        reply: Result<CommitReply, Lost>,
    ) -> Vec<CoordinatorOut> {
        let in_doubt = match self.phase {
            Phase::Committing(asked) if asked == node => false,
            Phase::InDoubt { node: asked, .. } if asked == node => true,
            _ => return Vec::new(),
        };
        match reply {
            Ok(CommitReply::Committed(record)) if self.is_ours(node, &record) => {
                self.placed(record)
            }
            Ok(CommitReply::Refuse(refusal)) => self.refused(now, node, refusal),
            Ok(CommitReply::Expired) => self.pass_over(now, node, "let the reservation expire"),
            // The node says that it took the VM, so a record that proves nothing is no refusal.
            Ok(CommitReply::Committed(_) | CommitReply::Pending) | Err(_) if in_doubt => Vec::new(),
            Ok(CommitReply::Committed(_) | CommitReply::Pending) | Err(_) => {
                self.doubt(now, node, 1)
            }
        }
    }

    fn doubt(&mut self, now: Millis, node: NodeId, asks: u32) -> Vec<CoordinatorOut> {
        self.phase = Phase::InDoubt { node, asks };
        vec![
            CoordinatorOut::AskOutcome(node),
            self.wait(now, OUTCOME_INTERVAL),
        ]
    }

    /// Only a record settles the doubt. After any other answer the commit could still arrive.
    fn outcome(&mut self, from: NodeId, reply: Result<OutcomeReply, Lost>) -> Vec<CoordinatorOut> {
        match (&self.phase, reply) {
            (Phase::InDoubt { node, .. }, Ok(OutcomeReply::Committed(record)))
                if *node == from && self.is_ours(from, &record) =>
            {
                self.placed(record)
            }
            _ => Vec::new(),
        }
    }

    /// The node has the VM from an earlier attempt.
    fn existing(
        &mut self,
        now: Millis,
        node: NodeId,
        record: Signed<VmRecord>,
    ) -> Vec<CoordinatorOut> {
        match self.phase {
            Phase::Quoting { .. } | Phase::Reserving(_) if self.is_ours(node, &record) => {
                self.placed(record)
            }
            Phase::Reserving(asked) if asked == node => {
                self.pass_over(now, node, "sent a record that this node cannot verify")
            }
            _ => Vec::new(),
        }
    }

    fn placed(&mut self, record: Signed<VmRecord>) -> Vec<CoordinatorOut> {
        let decision = std::mem::take(&mut self.decision);
        self.finish(PlacementOutcome::Placed(record, decision))
    }

    fn refused(&mut self, now: Millis, node: NodeId, refusal: Refusal) -> Vec<CoordinatorOut> {
        match refusal.class {
            RefusalClass::Invalid => self.finish(PlacementOutcome::Refused(node, refusal)),
            RefusalClass::Unsupported => {
                let mut unsupported = refusal.unsupported;
                if unsupported.is_empty() {
                    unsupported.push(FieldError::unsupported("", &*refusal.reason));
                }
                self.reject(node, &refusal.reason, unsupported);
                self.reserve_next(now)
            }
            _ => self.pass_over(now, node, &refusal.reason),
        }
    }

    fn pass_over(&mut self, now: Millis, node: NodeId, why: &str) -> Vec<CoordinatorOut> {
        self.reject(node, why, Vec::new());
        self.reserve_next(now)
    }

    fn reject(&mut self, node: NodeId, why: &str, unsupported: Vec<FieldError>) {
        let chosen = &mut self.decision.chosen;
        if let Some(at) = chosen.iter().position(|scored| scored.node == node) {
            let scored = chosen.remove(at);
            self.decision.rejected.push(RejectedNode {
                node,
                name: scored.name,
                reasons: vec![why.to_owned()],
                unsupported,
                excluded: false,
            });
        }
    }

    fn finish(&mut self, outcome: PlacementOutcome) -> Vec<CoordinatorOut> {
        self.phase = Phase::Done;
        vec![CoordinatorOut::Finished(outcome)]
    }

    fn wait(&mut self, now: Millis, time: Millis) -> CoordinatorOut {
        self.until = now.saturating_add(time);
        CoordinatorOut::WakeAt(self.until)
    }

    fn failures(&self, node: NodeId) -> u32 {
        self.ask.recent_failures.get(&node).copied().unwrap_or(0)
    }

    fn may_have_it(&self, node: NodeId) -> bool {
        let record = self.roster.node(&node);
        record.is_some_and(|record| unsuitable(&self.ask.placement, record).is_empty())
    }

    fn is_ours(&self, node: NodeId, record: &Signed<VmRecord>) -> bool {
        self.trusted(node, record).is_some()
    }

    /// The payload, if the node signed it and it is about this fleet, this node and this VM.
    fn trusted<T: Issued>(&self, node: NodeId, signed: &Signed<T>) -> Option<T> {
        let key = self.roster.node(&node)?.sign_key;
        let payload = signed.verify(&key).ok()?.into_inner();
        let (fleet, issuer, vm) = payload.about();
        let fits = fleet == self.roster.fleet_id()
            && issuer == node
            && vm.is_none_or(|vm| vm == self.ask.vm);
        fits.then_some(payload)
    }
}

/// What a node signs during a placement.
trait Issued: SignedPayload {
    /// The fleet and the node that it is about, and the VM if it is about one.
    fn about(&self) -> (FleetId, NodeId, Option<VmId>);
}

impl Issued for NodeAdvert {
    fn about(&self) -> (FleetId, NodeId, Option<VmId>) {
        (self.fleet, self.node, None)
    }
}

impl Issued for Reservation {
    fn about(&self) -> (FleetId, NodeId, Option<VmId>) {
        (self.fleet, self.node, Some(self.vm))
    }
}

impl Issued for VmRecord {
    fn about(&self) -> (FleetId, NodeId, Option<VmId>) {
        (self.fleet, self.node, Some(self.vm))
    }
}

#[cfg(test)]
mod tests {
    use berth_caps::Needs;
    use proptest::prelude::*;

    use super::*;
    use crate::{
        AdvertFacts, Capacity,
        testing::{
            self, ATTIC, CELLAR, HOME, Lab, NOBODY, NOW, capacity, name, node, sign, vm, vm_record,
        },
    };

    const BODY: &[u8] = b"{}";
    /// One that the nodes were in before, with the same keys.
    const OLD_FLEET: FleetId = FleetId::new([1; 16]);
    const START: Millis = Millis(1_000);

    fn vcpus(vcpus: u32) -> Capacity {
        capacity(vcpus, 0, 0)
    }

    fn ask(n: u8, nodes: &[u8]) -> PlacementAsk {
        PlacementAsk {
            vm: vm(n),
            create: Blake3::of(BODY),
            nodes: nodes.iter().copied().map(node).collect(),
            requirements: Requirements {
                needs: Needs::default(),
                capacity: vcpus(1),
                images: [].into(),
                storage: [].into(),
                size: berth_spec::VmSize {
                    vcpus: 1,
                    cpu_weight: 100,
                    memory: berth_types::MiB(0),
                    disk: None,
                    ttl_seconds: None,
                    agent: None,
                },
            },
            placement: PlacementSpec::default(),
            near: None,
            recent_failures: BTreeMap::new(),
        }
    }

    fn roster() -> Arc<Roster> {
        Arc::new(Lab::new().roster().clone())
    }

    fn advert(on: u8, free: u32) -> NodeAdvert {
        let facts = AdvertFacts {
            capacity: vcpus(4),
            free: vcpus(free),
            ..testing::facts()
        };
        testing::advert(on, &facts)
    }

    fn offer(on: u8, free: u32) -> CoordinatorIn {
        let advert = sign(on, &advert(on, free));
        CoordinatorIn::Quote(node(on), Ok(QuoteReply::Offer { advert }))
    }

    fn reservation(on: u8) -> Reservation {
        Reservation {
            fleet: Lab::new().fleet(),
            id: ReservationId::new(NOW, [on; 10]),
            vm: vm(1),
            node: node(on),
            epoch: Epoch(1),
            body: Blake3::of(BODY),
            ttl: RESERVATION_TTL,
        }
    }

    fn reserved(on: u8) -> CoordinatorIn {
        let reservation = sign(on, &reservation(on));
        CoordinatorIn::Reserve(node(on), Ok(ReserveReply::Reserved(reservation)))
    }

    fn placed_on(on: u8) -> Signed<VmRecord> {
        sign(on, &vm_record(1, on, "web"))
    }

    fn refusal(class: RefusalClass) -> Refusal {
        Refusal {
            class,
            reason: "no room".into(),
            field: None,
            unsupported: Vec::new(),
        }
    }

    fn lost() -> Lost {
        Lost("reset".into())
    }

    /// The nodes that the outputs reach for, so that tests can leave out the timers.
    fn asked(out: &[CoordinatorOut]) -> Vec<&CoordinatorOut> {
        (out.iter())
            .filter(|out| !matches!(out, CoordinatorOut::WakeAt(_)))
            .collect()
    }

    /// Attic has the most room, then cellar, then home.
    fn quoted() -> (Coordinator, Vec<CoordinatorOut>) {
        let mut coordinator = Coordinator::new(ask(1, &[HOME, ATTIC, CELLAR]), roster());
        let out = coordinator.step(START, CoordinatorIn::Tick);
        assert_eq!(asked(&out).len(), 3);
        assert!(out.contains(&CoordinatorOut::WakeAt(
            START.saturating_add(QUOTE_DEADLINE)
        )));
        for (on, free) in [(HOME, 2), (ATTIC, 4)] {
            assert_eq!(coordinator.step(START, offer(on, free)), []);
        }
        let out = coordinator.step(START, offer(CELLAR, 3));
        (coordinator, out)
    }

    fn committing() -> Coordinator {
        let (mut coordinator, _) = quoted();
        let out = coordinator.step(START, reserved(ATTIC));
        let expected = CoordinatorOut::Commit(node(ATTIC), sign(ATTIC, &reservation(ATTIC)));
        assert_eq!(asked(&out), [&expected]);
        coordinator
    }

    fn finished(out: &[CoordinatorOut]) -> &PlacementOutcome {
        match out {
            [CoordinatorOut::Finished(outcome)] => outcome,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_best_node_gets_the_vm() {
        let (_, out) = quoted();
        assert_eq!(asked(&out), [&CoordinatorOut::Reserve(node(ATTIC))]);
        let mut coordinator = committing();
        let reply = CommitReply::Committed(placed_on(ATTIC));
        let out = coordinator.step(START, CoordinatorIn::Commit(node(ATTIC), Ok(reply)));
        let PlacementOutcome::Placed(record, decision) = finished(&out) else {
            panic!("{out:?}");
        };
        assert_eq!(*record, placed_on(ATTIC));
        assert_eq!(decision.chosen[0].node, node(ATTIC));
        assert_eq!(coordinator.step(START, CoordinatorIn::Tick), []);
    }

    #[test]
    fn a_silent_node_costs_the_deadline_and_is_named() {
        let mut coordinator =
            Coordinator::new(ask(1, &[ATTIC, CELLAR]), roster()).with_quote_deadline(Millis(3000));
        coordinator.step(START, CoordinatorIn::Tick);
        coordinator.step(START, offer(CELLAR, 4));
        let deadline = START.saturating_add(Millis(3000));
        let early = coordinator.step(START, CoordinatorIn::Tick);
        assert_eq!(early, [CoordinatorOut::WakeAt(deadline)]);
        let out = coordinator.step(deadline, CoordinatorIn::Tick);
        assert_eq!(asked(&out), [&CoordinatorOut::Reserve(node(CELLAR))]);
        assert_eq!(coordinator.step(deadline, offer(ATTIC, 4)), []);

        let refuse = Ok(ReserveReply::Refuse(refusal(RefusalClass::Capacity)));
        let out = coordinator.step(deadline, CoordinatorIn::Reserve(node(CELLAR), refuse));
        let PlacementOutcome::NoCandidate(decision) = finished(&out) else {
            panic!("{out:?}");
        };
        let reasons: BTreeMap<_, _> = (decision.rejected.iter())
            .map(|node| (node.name.as_str(), node.reasons[0].as_str()))
            .collect();
        let expected = [("attic", "did not answer in time"), ("cellar", "no room")];
        assert_eq!(reasons, expected.into());
    }

    #[test]
    fn the_only_node_that_can_take_the_vm_gets_more_time() {
        let mut waits = Coordinator::new(ask(1, &[ATTIC, CELLAR]), roster());
        waits.step(START, CoordinatorIn::Tick);
        waits.step(START, offer(CELLAR, 0));
        let deadline = START.saturating_add(QUOTE_DEADLINE);
        let end = START.saturating_add(REPLY_DEADLINE);
        let out = waits.step(deadline, CoordinatorIn::Tick);
        assert_eq!(out, [CoordinatorOut::WakeAt(end)]);

        let mut answered = waits.clone();
        let out = answered.step(deadline, offer(ATTIC, 4));
        assert_eq!(asked(&out), [&CoordinatorOut::Reserve(node(ATTIC))]);
        let out = waits.step(end, CoordinatorIn::Tick);
        assert!(matches!(finished(&out), PlacementOutcome::NoCandidate(_)));

        let mut ask = ask(1, &[ATTIC, CELLAR]);
        ask.placement.require.not_on = [name("attic")].into();
        let mut elsewhere = Coordinator::new(ask, roster());
        elsewhere.step(START, CoordinatorIn::Tick);
        elsewhere.step(START, offer(CELLAR, 0));
        let out = elsewhere.step(deadline, CoordinatorIn::Tick);
        assert!(matches!(finished(&out), PlacementOutcome::NoCandidate(_)));
    }

    #[test]
    fn an_offer_counts_only_from_the_node_that_signed_it() {
        let from_attic =
            |advert| CoordinatorIn::Quote(node(ATTIC), Ok(QuoteReply::Offer { advert }));
        let forged = |by: u8, about: u8| from_attic(sign(by, &advert(about, 4)));
        let old = NodeAdvert {
            fleet: OLD_FLEET,
            ..advert(ATTIC, 4)
        };
        for bad in [
            forged(CELLAR, ATTIC),
            forged(ATTIC, CELLAR),
            forged(NOBODY, ATTIC),
            from_attic(sign(ATTIC, &old)),
        ] {
            let mut coordinator = Coordinator::new(ask(1, &[ATTIC]), roster());
            coordinator.step(START, CoordinatorIn::Tick);
            let out = coordinator.step(START, bad);
            assert!(matches!(finished(&out), PlacementOutcome::NoCandidate(_)));
        }
        let mut coordinator = Coordinator::new(ask(1, &[ATTIC]), roster());
        coordinator.step(START, CoordinatorIn::Tick);
        assert_eq!(
            coordinator.step(START, offer(CELLAR, 4)),
            [],
            "was not asked"
        );
        let out = coordinator.step(START, CoordinatorIn::Quote(node(ATTIC), Err(lost())));
        assert!(matches!(finished(&out), PlacementOutcome::NoCandidate(_)));
    }

    #[test]
    fn a_node_gets_no_vm_that_may_not_go_there_by_saying_that_it_has_it() {
        let has_it = || {
            let record = QuoteReply::Existing(placed_on(CELLAR));
            CoordinatorIn::Quote(node(CELLAR), Ok(record))
        };
        let mut coordinator = Coordinator::new(ask(1, &[ATTIC, CELLAR]), roster());
        coordinator.step(START, CoordinatorIn::Tick);
        let out = coordinator.step(START, has_it());
        assert!(matches!(finished(&out), PlacementOutcome::Placed(..)));

        let mut ask = ask(1, &[ATTIC, CELLAR]);
        ask.placement.require.not_on = [name("cellar")].into();
        let mut coordinator = Coordinator::new(ask, roster());
        coordinator.step(START, CoordinatorIn::Tick);
        assert_eq!(coordinator.step(START, has_it()), []);
        let out = coordinator.step(START, offer(ATTIC, 4));
        assert_eq!(asked(&out), [&CoordinatorOut::Reserve(node(ATTIC))]);
        let refuse = Ok(ReserveReply::Refuse(refusal(RefusalClass::Capacity)));
        let out = coordinator.step(START, CoordinatorIn::Reserve(node(ATTIC), refuse));
        assert!(matches!(finished(&out), PlacementOutcome::NoCandidate(_)));
    }

    #[test]
    fn a_node_that_cannot_be_understood_says_which_release_it_runs() {
        for (facts_json, reason) in [
            (
                r#"{"version":"9.0.0","free":"plenty"}"#,
                "runs berth 9.0.0, and this release of berth cannot read what the node can do",
            ),
            (
                "\u{1}",
                "this release of berth cannot read what the node can do",
            ),
        ] {
            let advert = NodeAdvert {
                facts_json: facts_json.into(),
                ..advert(ATTIC, 4)
            };
            let advert = sign(ATTIC, &advert);
            let mut coordinator = Coordinator::new(ask(1, &[ATTIC]), roster());
            coordinator.step(START, CoordinatorIn::Tick);
            let offer = CoordinatorIn::Quote(node(ATTIC), Ok(QuoteReply::Offer { advert }));
            let out = coordinator.step(START, offer);
            let PlacementOutcome::NoCandidate(decision) = finished(&out) else {
                panic!("{out:?}");
            };
            assert_eq!(decision.rejected[0].reasons, [reason]);
        }
    }

    #[test]
    fn what_a_refusal_means_depends_on_its_class() {
        for class in [
            RefusalClass::Capacity,
            RefusalClass::Busy,
            RefusalClass::Policy,
            RefusalClass::Unsupported,
            RefusalClass::Internal,
        ] {
            let next = CoordinatorOut::Reserve(node(CELLAR));
            let (mut coordinator, _) = quoted();
            let refuse = Ok(ReserveReply::Refuse(refusal(class)));
            let out = coordinator.step(START, CoordinatorIn::Reserve(node(ATTIC), refuse));
            assert_eq!(asked(&out), [&next]);
            let refuse = Ok(CommitReply::Refuse(refusal(class)));
            let out = committing().step(START, CoordinatorIn::Commit(node(ATTIC), refuse));
            assert_eq!(asked(&out), [&next]);
        }
        let expired = CoordinatorIn::Commit(node(ATTIC), Ok(CommitReply::Expired));
        let out = committing().step(START, expired);
        assert_eq!(asked(&out), [&CoordinatorOut::Reserve(node(CELLAR))]);

        let mut coordinator = Coordinator::new(ask(1, &[ATTIC]), roster());
        coordinator.step(START, CoordinatorIn::Tick);
        coordinator.step(START, offer(ATTIC, 4));
        let unsupported = Refusal {
            unsupported: ["cpu.model", "nics"]
                .map(|field| FieldError::unsupported(field, "not here"))
                .into(),
            ..refusal(RefusalClass::Unsupported)
        };
        let refuse = Ok(ReserveReply::Refuse(unsupported));
        let out = coordinator.step(START, CoordinatorIn::Reserve(node(ATTIC), refuse));
        let PlacementOutcome::NoCandidate(decision) = finished(&out) else {
            panic!("{out:?}");
        };
        let unsupported = decision.unsupported();
        let fields: Vec<_> = unsupported.iter().map(|field| &*field.path).collect();
        assert_eq!(fields, ["cpu.model", "nics"]);

        let invalid = refusal(RefusalClass::Invalid);
        let (mut coordinator, _) = quoted();
        let refuse = Ok(ReserveReply::Refuse(invalid.clone()));
        let out = coordinator.step(START, CoordinatorIn::Reserve(node(ATTIC), refuse));
        assert_eq!(
            *finished(&out),
            PlacementOutcome::Refused(node(ATTIC), invalid)
        );

        let (mut coordinator, _) = quoted();
        let conflict = CoordinatorIn::Reserve(node(ATTIC), Ok(ReserveReply::Conflict));
        let out = coordinator.step(START, conflict);
        assert_eq!(*finished(&out), PlacementOutcome::Conflict(node(ATTIC)));
    }

    #[test]
    fn a_reservation_for_something_else_is_not_used() {
        type Bend = fn(&mut Reservation);
        let table: [(u8, Bend); 6] = [
            (ATTIC, |r| r.fleet = OLD_FLEET),
            (ATTIC, |r| r.vm = vm(2)),
            (ATTIC, |r| r.node = node(CELLAR)),
            (ATTIC, |r| r.body = Blake3::of(b"other")),
            (CELLAR, |_| {}),
            (NOBODY, |_| {}),
        ];
        for (by, bend) in table {
            let (mut coordinator, _) = quoted();
            let mut bent = reservation(ATTIC);
            bend(&mut bent);
            let reply = Ok(ReserveReply::Reserved(sign(by, &bent)));
            let out = coordinator.step(START, CoordinatorIn::Reserve(node(ATTIC), reply));
            assert_eq!(asked(&out), [&CoordinatorOut::Reserve(node(CELLAR))]);
        }
    }

    #[test]
    fn a_lost_reserve_moves_on_and_a_late_one_is_given_back() {
        let (mut coordinator, _) = quoted();
        let late = START.saturating_add(REPLY_DEADLINE);
        let out = coordinator.step(late, CoordinatorIn::Tick);
        assert_eq!(asked(&out), [&CoordinatorOut::Reserve(node(CELLAR))]);
        let release = CoordinatorOut::Release(node(ATTIC), reservation(ATTIC).id);
        assert_eq!(
            coordinator.step(late, reserved(ATTIC)),
            std::slice::from_ref(&release)
        );
        let out = coordinator.step(late, reserved(CELLAR));
        assert!(matches!(asked(&out)[..], [CoordinatorOut::Commit(..)]));
        assert_eq!(coordinator.step(late, reserved(ATTIC)), [release]);
    }

    #[test]
    fn a_vm_that_a_node_has_already_is_the_answer() {
        let existing = || Ok(QuoteReply::Existing(placed_on(CELLAR)));
        let mut coordinator = Coordinator::new(ask(1, &[ATTIC, CELLAR]), roster());
        coordinator.step(START, CoordinatorIn::Tick);
        let out = coordinator.step(START, CoordinatorIn::Quote(node(CELLAR), existing()));
        assert!(
            matches!(finished(&out), PlacementOutcome::Placed(record, _) if *record == placed_on(CELLAR))
        );

        let (mut coordinator, _) = quoted();
        let reply = Ok(ReserveReply::Existing(placed_on(ATTIC)));
        let out = coordinator.step(START, CoordinatorIn::Reserve(node(ATTIC), reply));
        assert!(matches!(finished(&out), PlacementOutcome::Placed(..)));

        // Another node cannot claim it, and neither can this one claim another VM.
        let other_vm = sign(ATTIC, &vm_record(2, ATTIC, "web"));
        let old = VmRecord {
            fleet: OLD_FLEET,
            ..vm_record(1, ATTIC, "web")
        };
        for bad in [placed_on(CELLAR), other_vm, sign(ATTIC, &old)] {
            let (mut coordinator, _) = quoted();
            let reply = Ok(ReserveReply::Existing(bad));
            let out = coordinator.step(START, CoordinatorIn::Reserve(node(ATTIC), reply));
            assert_eq!(asked(&out), [&CoordinatorOut::Reserve(node(CELLAR))]);
        }
    }

    #[test]
    fn after_a_lost_commit_no_other_node_is_asked() {
        let forged = CommitReply::Committed(placed_on(CELLAR));
        for reply in [Err(lost()), Ok(forged)] {
            let mut coordinator = committing();
            let mut out = coordinator.step(START, CoordinatorIn::Commit(node(ATTIC), reply));
            let mut now = START;
            for _ in 0..OUTCOME_ASKS {
                assert_eq!(asked(&out), [&CoordinatorOut::AskOutcome(node(ATTIC))]);
                for useless in [
                    Err(lost()),
                    Ok(OutcomeReply::Unknown),
                    Ok(OutcomeReply::Reserved),
                    Ok(OutcomeReply::Released),
                    Ok(OutcomeReply::Committed(placed_on(CELLAR))),
                ] {
                    let input = CoordinatorIn::Outcome(node(ATTIC), useless);
                    assert_eq!(coordinator.step(now, input), []);
                }
                now = now.saturating_add(OUTCOME_INTERVAL);
                out = coordinator.step(now, CoordinatorIn::Tick);
            }
            assert_eq!(
                *finished(&out),
                PlacementOutcome::OutcomeUnknown(node(ATTIC))
            );
        }
    }

    /// A repeated create must not move on while the node still stores the first one.
    #[test]
    fn a_commit_that_is_under_way_is_waited_for() {
        let (mut coordinator, _) = quoted();
        coordinator.step(START, reserved(ATTIC));
        let pending = || CoordinatorIn::Commit(node(ATTIC), Ok(CommitReply::Pending));
        let out = coordinator.step(START, pending());
        assert_eq!(asked(&out), [&CoordinatorOut::AskOutcome(node(ATTIC))]);
        assert_eq!(coordinator.step(START, pending()), []);
        let outcome = OutcomeReply::Committed(placed_on(ATTIC));
        let out = coordinator.step(START, CoordinatorIn::Outcome(node(ATTIC), Ok(outcome)));
        assert!(matches!(
            &out[..],
            [CoordinatorOut::Finished(PlacementOutcome::Placed(..))]
        ));
    }

    #[test]
    fn a_doubt_ends_with_the_record_or_with_the_late_answer() {
        let in_doubt = || {
            let mut coordinator = committing();
            let now = START.saturating_add(REPLY_DEADLINE);
            let out = coordinator.step(now, CoordinatorIn::Tick);
            assert_eq!(asked(&out), [&CoordinatorOut::AskOutcome(node(ATTIC))]);
            coordinator
        };
        let record = || Ok(OutcomeReply::Committed(placed_on(ATTIC)));
        let out = in_doubt().step(START, CoordinatorIn::Outcome(node(ATTIC), record()));
        assert!(matches!(finished(&out), PlacementOutcome::Placed(..)));
        let other = in_doubt().step(START, CoordinatorIn::Outcome(node(CELLAR), record()));
        assert_eq!(other, []);

        let late = CommitReply::Committed(placed_on(ATTIC));
        let out = in_doubt().step(START, CoordinatorIn::Commit(node(ATTIC), Ok(late)));
        assert!(matches!(finished(&out), PlacementOutcome::Placed(..)));
        let late = CommitReply::Refuse(refusal(RefusalClass::Busy));
        let out = in_doubt().step(START, CoordinatorIn::Commit(node(ATTIC), Ok(late)));
        assert_eq!(asked(&out), [&CoordinatorOut::Reserve(node(CELLAR))]);
    }

    #[test]
    fn nowhere_to_go_ends_at_once() {
        let mut coordinator = Coordinator::new(ask(1, &[]), roster());
        let out = coordinator.step(START, CoordinatorIn::Tick);
        let nothing = PlacementOutcome::NoCandidate(Decision::default());
        assert_eq!(*finished(&out), nothing);
    }

    #[test]
    fn only_a_few_nodes_are_tried() {
        let mut lab = Lab::new();
        let nodes: Vec<u8> = (50..56).collect();
        for n in &nodes {
            let record = crate::testing::record(*n, &format!("node-{n}"));
            lab.push(HOME, lab.join(&record, n + 100));
        }
        let mut coordinator = Coordinator::new(ask(1, &nodes), Arc::new(lab.roster().clone()));
        coordinator.step(START, CoordinatorIn::Tick);
        let mut out = Vec::new();
        for n in &nodes {
            out = coordinator.step(START, offer(*n, 4));
        }
        let mut tried = 0;
        while let [CoordinatorOut::Reserve(node), _] = out[..] {
            tried += 1;
            out = coordinator.step(START, CoordinatorIn::Reserve(node, Err(lost())));
        }
        assert_eq!(tried, 1 + MAX_ALTERNATES);
        let PlacementOutcome::NoCandidate(decision) = finished(&out) else {
            panic!("{out:?}");
        };
        assert_eq!((decision.chosen.len(), decision.rejected.len()), (2, 4));
        assert_eq!(decision.rejected[0].reasons, ["did not answer: reset"]);
        assert_ne!(decision.rejected[0].name, name("home"));
    }

    /// A node with room for a few VMs of one vCPU, which does what the protocol asks of it.
    #[derive(Debug)]
    struct Model {
        key: u8,
        room: usize,
        reserved: BTreeMap<ReservationId, VmId>,
        vms: BTreeMap<VmId, Signed<VmRecord>>,
        issued: u8,
    }

    impl Model {
        fn free(&self) -> usize {
            self.room - self.reserved.len() - self.vms.len()
        }

        fn answer(&mut self, number: u8, request: &CoordinatorOut) -> Option<CoordinatorIn> {
            let me = node(self.key);
            let known = self.vms.get(&vm(number)).cloned();
            Some(match request {
                CoordinatorOut::Quote(_) => match known {
                    Some(record) => CoordinatorIn::Quote(me, Ok(QuoteReply::Existing(record))),
                    None => offer(self.key, u32::try_from(self.free()).unwrap()),
                },
                CoordinatorOut::Reserve(_) => {
                    let reply = if let Some(record) = known {
                        ReserveReply::Existing(record)
                    } else if self.free() == 0 {
                        ReserveReply::Refuse(refusal(RefusalClass::Capacity))
                    } else {
                        self.issued += 1;
                        let reservation = Reservation {
                            id: ReservationId::new(NOW, [self.issued; 10]),
                            vm: vm(number),
                            ..reservation(self.key)
                        };
                        self.reserved.insert(reservation.id, reservation.vm);
                        ReserveReply::Reserved(sign(self.key, &reservation))
                    };
                    CoordinatorIn::Reserve(me, Ok(reply))
                }
                CoordinatorOut::Commit(_, reservation) => {
                    let id = reservation.peek_unverified().unwrap().id;
                    let reply = match self.reserved.remove(&id) {
                        Some(vm) => {
                            let called = format!("vm-{number}");
                            let record = sign(self.key, &vm_record(number, self.key, &called));
                            self.vms.insert(vm, record.clone());
                            CommitReply::Committed(record)
                        }
                        None => CommitReply::Expired,
                    };
                    CoordinatorIn::Commit(me, Ok(reply))
                }
                CoordinatorOut::Release(_, id) => {
                    self.reserved.remove(id);
                    return None;
                }
                CoordinatorOut::AskOutcome(_) => {
                    let reply = known.map_or(OutcomeReply::Unknown, OutcomeReply::Committed);
                    CoordinatorIn::Outcome(me, Ok(reply))
                }
                CoordinatorOut::WakeAt(_) | CoordinatorOut::Finished(_) => return None,
            })
        }
    }

    fn receiver(out: &CoordinatorOut) -> Option<NodeId> {
        match out {
            CoordinatorOut::Quote(node)
            | CoordinatorOut::Reserve(node)
            | CoordinatorOut::Commit(node, _)
            | CoordinatorOut::Release(node, _)
            | CoordinatorOut::AskOutcome(node) => Some(*node),
            CoordinatorOut::WakeAt(_) | CoordinatorOut::Finished(_) => None,
        }
    }

    /// The caller only learns that no answer came, whether the node got the request or not.
    fn no_answer(request: &CoordinatorOut) -> Option<CoordinatorIn> {
        match request {
            CoordinatorOut::Quote(node) => Some(CoordinatorIn::Quote(*node, Err(lost()))),
            CoordinatorOut::Reserve(node) => Some(CoordinatorIn::Reserve(*node, Err(lost()))),
            CoordinatorOut::Commit(node, _) => Some(CoordinatorIn::Commit(*node, Err(lost()))),
            CoordinatorOut::AskOutcome(node) => Some(CoordinatorIn::Outcome(*node, Err(lost()))),
            _ => None,
        }
    }

    enum Mail {
        Request(usize, CoordinatorOut),
        Reply(usize, CoordinatorIn),
    }

    /// Lets coordinators place one VM each, with messages delayed, reordered and lost as `fate` says.
    fn play(rooms: [usize; 2], callers: u8, fate: &[u8]) -> (Vec<Model>, Vec<PlacementOutcome>) {
        let mut nodes: Vec<_> = [ATTIC, CELLAR]
            .into_iter()
            .zip(rooms)
            .map(|(key, room)| Model {
                key,
                room,
                reserved: BTreeMap::new(),
                vms: BTreeMap::new(),
                issued: 0,
            })
            .collect();
        let roster = roster();
        let mut coordinators: Vec<_> = (1..=callers)
            .map(|n| Coordinator::new(ask(n, &[ATTIC, CELLAR]), roster.clone()))
            .collect();
        let mut wake = vec![Some(START); coordinators.len()];
        let mut outcomes = vec![None; coordinators.len()];
        let mut mail: Vec<Mail> = Vec::new();
        let mut now = START;
        let mut fate = fate.iter().copied();
        for _ in 0..1_000 {
            let roll = usize::from(fate.next().unwrap_or(0));
            let timer = roll % 7 == 6 || mail.is_empty();
            let (to, out) = if timer {
                let Some((to, at)) = (wake.iter().enumerate())
                    .filter_map(|(to, at)| at.map(|at| (to, at)))
                    .min_by_key(|(_, at)| *at)
                else {
                    break;
                };
                now = now.max(at);
                (to, coordinators[to].step(now, CoordinatorIn::Tick))
            } else {
                let lost = roll % 5 == 4;
                match mail.remove(roll % mail.len()) {
                    Mail::Request(from, request) if lost => {
                        mail.extend(no_answer(&request).map(|reply| Mail::Reply(from, reply)));
                        continue;
                    }
                    Mail::Request(from, request) => {
                        let to = receiver(&request);
                        let to = nodes.iter_mut().find(|n| Some(node(n.key)) == to).unwrap();
                        let number = u8::try_from(from).unwrap() + 1;
                        let reply = if roll % 11 == 10 {
                            to.answer(number, &request);
                            no_answer(&request)
                        } else {
                            to.answer(number, &request)
                        };
                        assert!(to.reserved.len() + to.vms.len() <= to.room);
                        mail.extend(reply.map(|reply| Mail::Reply(from, reply)));
                        continue;
                    }
                    Mail::Reply(to, reply) => (to, coordinators[to].step(now, reply)),
                }
            };
            for out in out {
                match out {
                    CoordinatorOut::WakeAt(at) => wake[to] = Some(at),
                    CoordinatorOut::Finished(outcome) => {
                        assert!(outcomes[to].replace(outcome).is_none());
                        wake[to] = None;
                    }
                    request => mail.push(Mail::Request(to, request)),
                }
            }
        }
        (nodes, outcomes.into_iter().map(Option::unwrap).collect())
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn coordinators_never_overcommit_or_create_a_vm_twice(
            rooms in [0..3usize, 0..3usize],
            fate in prop::collection::vec(any::<u8>(), 0..120),
        ) {
            let (nodes, outcomes) = play(rooms, 3, &fate);
            for (n, outcome) in (1..).zip(outcomes) {
                let holders: Vec<_> = (nodes.iter())
                    .filter(|node| node.vms.contains_key(&vm(n)))
                    .map(|holder| node(holder.key))
                    .collect();
                prop_assert!(holders.len() <= 1, "{holders:?}");
                match outcome {
                    PlacementOutcome::Placed(record, decision) => {
                        let on = record.peek_unverified().unwrap().node;
                        prop_assert_eq!(holders, [on]);
                        prop_assert_eq!(decision.chosen[0].node, on);
                    }
                    PlacementOutcome::OutcomeUnknown(on) => {
                        prop_assert!(holders.iter().all(|holder| *holder == on));
                    }
                    other => prop_assert!(holders.is_empty(), "{other:?}"),
                }
            }
        }

        #[test]
        fn without_losses_every_vm_that_fits_is_placed(rooms in [0..3usize, 0..3usize]) {
            let (nodes, outcomes) = play(rooms, 3, &[]);
            let placed = outcomes.iter().filter(|o| matches!(o, PlacementOutcome::Placed(..)));
            prop_assert_eq!(placed.count(), rooms.iter().sum::<usize>().min(3));
            prop_assert!(nodes.iter().all(|node| node.reserved.is_empty()));
        }
    }
}
