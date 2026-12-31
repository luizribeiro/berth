use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

use roost_auth::{Signed, SignedPayload};
use roost_spec::{FieldError, PlacementSpec};
use roost_types::{Blake3, Bytes64, Epoch, FleetId, Manager, Millis, NodeId, ReservationId, VmId};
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
/// How often to look after a commit whose answer is overdue, and how long to wait in between.
const COMMIT_LOOKS: u32 = 3;
const COMMIT_INTERVAL: Millis = Millis(1_000);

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
    /// The value of the `Roost-Manager` header, which the evidence covers.
    #[serde(default)]
    pub manager: Option<Manager>,
}

/// The clock starts at the node that issued it; other nodes only know the length.
///
/// The node keeps it in memory alone, and commits it at most once. So once the node says that there
/// is nothing under this id, no commit of it that is still on its way can make a VM.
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
    const DOMAIN: &'static str = "roost/reservation/v1";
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
    /// Also to every later commit of the reservation, as long as the VM is there.
    Committed(Signed<VmRecord>),
    /// Final, like `Expired`.
    Refuse(Refusal),
    /// Nothing was made and nothing will be, whatever became of earlier commits.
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
    /// The commit had no effect, for example because nothing got to the node. This says nothing
    /// about an earlier one.
    NoCommit(NodeId, Lost),
    /// The node had made the VM after an earlier commit, and somebody has deleted it since.
    Deleted(NodeId),
    /// The first one starts the placement.
    Tick,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoordinatorOut {
    Quote(NodeId),
    Reserve(NodeId),
    /// Comes again if the answer was lost. From the first one on, the node may have the VM.
    Commit(NodeId, Signed<Reservation>),
    /// The node has no VM from these commits and will get none, so others may be asked.
    NotMade(NodeId),
    Release(NodeId, ReservationId),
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
    /// The VM was made on this node and is gone since. A request makes only one.
    Deleted(NodeId),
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
    Committing(Committing),
    Done,
}

/// One commit is under way at a time. Otherwise one that never got to the node could look like the
/// end of the matter while another one makes the VM.
#[derive(Clone, Debug)]
struct Committing {
    node: NodeId,
    reservation: Signed<Reservation>,
    /// Whether nobody knows yet what became of the last one that was sent.
    is_under_way: bool,
    /// Whether an answer was lost. Then only the node can say that it has not made the VM.
    in_doubt: bool,
    looks: u32,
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
            CoordinatorIn::NoCommit(node, why) => self.not_committed(now, node, why),
            CoordinatorIn::Deleted(node) if self.committing(node).is_some() => {
                self.finish(PlacementOutcome::Deleted(node))
            }
            CoordinatorIn::Deleted(_) => Vec::new(),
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
            Phase::Committing(_) => self.look_after_commit(now),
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

    /// A late answer might keep the VM's network or restart policy intact.
    fn needs_another_offer(&self, now: Millis) -> bool {
        let Phase::Quoting { sent, offers } = &self.phase else {
            return false;
        };
        let silent = offers.iter().filter(|(_, offer)| offer.is_none());
        let ask = &self.ask;
        if now >= sent.saturating_add(REPLY_DEADLINE)
            || !silent
                .filter_map(|(id, _)| self.roster.node(id))
                .any(|node| ask.requirements.may_run_on(&ask.placement, node))
        {
            return false;
        }
        let here: Vec<_> = offers.values().flatten().cloned().collect();
        decide(
            &ask.requirements.without_fallback(),
            &ask.placement,
            &here,
            &self.roster,
        )
        .chosen
        .is_empty()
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
                    self.phase = Phase::Committing(Committing {
                        node,
                        reservation: signed.clone(),
                        is_under_way: true,
                        in_doubt: false,
                        looks: 0,
                    });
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
        if self.committing(node).is_none() {
            return Vec::new();
        }
        match reply {
            Ok(CommitReply::Committed(record)) if self.is_ours(node, &record) => {
                self.placed(record)
            }
            Ok(CommitReply::Refuse(refusal)) => not_made(node, self.refused(now, node, refusal)),
            Ok(CommitReply::Expired) => not_made(
                node,
                self.pass_over(now, node, "let the reservation expire"),
            ),
            // The node says that it took the VM, so a record that proves nothing is no refusal.
            Ok(CommitReply::Committed(_) | CommitReply::Pending) | Err(_) => self.doubt(now, node),
        }
    }

    fn not_committed(&mut self, now: Millis, node: NodeId, Lost(why): Lost) -> Vec<CoordinatorOut> {
        match self.committing(node) {
            Some(commit) if commit.in_doubt => {
                commit.is_under_way = false;
                Vec::new()
            }
            Some(_) => not_made(node, self.pass_over(now, node, &why)),
            None => Vec::new(),
        }
    }

    fn committing(&mut self, node: NodeId) -> Option<&mut Committing> {
        match &mut self.phase {
            Phase::Committing(commit) if commit.node == node => Some(commit),
            _ => None,
        }
    }

    /// Nobody knows what came of the commit but the node, which answers the same commit again
    /// with what is true then. It may have been restarted since.
    fn doubt(&mut self, now: Millis, node: NodeId) -> Vec<CoordinatorOut> {
        let Some(commit) = self.committing(node) else {
            return Vec::new();
        };
        commit.is_under_way = false;
        if std::mem::replace(&mut commit.in_doubt, true) {
            return Vec::new();
        }
        // So far it was only late, and from now on there is something to look after.
        commit.looks = 0;
        self.look_after_commit(now)
    }

    fn look_after_commit(&mut self, now: Millis) -> Vec<CoordinatorOut> {
        let Phase::Committing(commit) = &mut self.phase else {
            return Vec::new();
        };
        if commit.looks == COMMIT_LOOKS {
            let node = commit.node;
            return self.finish(PlacementOutcome::OutcomeUnknown(node));
        }
        commit.looks += 1;
        let again = (!commit.is_under_way)
            .then(|| CoordinatorOut::Commit(commit.node, commit.reservation.clone()));
        commit.is_under_way = true;
        let wait = self.wait(now, COMMIT_INTERVAL);
        again.into_iter().chain([wait]).collect()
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

fn not_made(node: NodeId, then: Vec<CoordinatorOut>) -> Vec<CoordinatorOut> {
    [vec![CoordinatorOut::NotMade(node)], then].concat()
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
    use std::sync::LazyLock;

    use proptest::prelude::*;
    use roost_caps::Needs;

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
                image_boot: None,
                needs: Needs::default(),
                capacity: vcpus(1),
                images: [].into(),
                storage: [].into(),
                size: roost_spec::VmSize {
                    vcpus: 1,
                    cpu_weight: 100,
                    memory: roost_types::MiB(0),
                    disk: None,
                    lifetime: roost_spec::Lifetime::Persistent { stop_after: None },
                    agent: None,
                },
                otherwise: None,
            },
            placement: PlacementSpec::default(),
            near: None,
            recent_failures: BTreeMap::new(),
        }
    }

    fn roster() -> Arc<Roster> {
        static ROSTER: LazyLock<Arc<Roster>> =
            LazyLock::new(|| Arc::new(Lab::new().roster().clone()));
        ROSTER.clone()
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
            fleet: roster().fleet_id(),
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
    fn only_a_possible_better_host_extends_the_wait_for_an_image_vm() {
        use roost_caps::Cap;
        use roost_spec::{Asker, resolve};

        let mut ask = ask(1, &[ATTIC, CELLAR]);
        let spec = serde_json::from_value(serde_json::json!({
            "disks":{"root":{"source":{"image":"debian"}}}
        }))
        .unwrap();
        let vm = resolve(&spec, Asker::Person, &[]).unwrap();
        ask.requirements = crate::requirements(&vm.spec, &BTreeMap::new()).with_defaults(&vm, &[]);
        ask.requirements.needs.arch = Some(roost_types::Arch::X86_64);
        let mut facts = testing::facts();
        for cap in [Cap::DiskOverlay, Cap::ReachLan, Cap::GuestShutdownEvent] {
            facts.offers[0].caps.remove(&cap);
        }
        let mut lab = Lab::new();
        let mut arm = testing::record(4, "arm");
        arm.arch = roost_types::Arch::Aarch64;
        lab.push(HOME, lab.join(&arm, 55));
        let deadline = START.saturating_add(QUOTE_DEADLINE);
        for (other, waits) in [(node(CELLAR), true), (arm.id, false)] {
            ask.nodes = [node(ATTIC), other].into();
            let mut coordinator = Coordinator::new(ask.clone(), Arc::new(lab.roster().clone()));
            coordinator.step(START, CoordinatorIn::Tick);
            let advert = sign(ATTIC, &testing::advert(ATTIC, &facts));
            let local = CoordinatorIn::Quote(node(ATTIC), Ok(QuoteReply::Offer { advert }));
            assert!(coordinator.step(START, local).is_empty());
            let out = coordinator.step(deadline, CoordinatorIn::Tick);
            if waits {
                assert_eq!(
                    out,
                    [CoordinatorOut::WakeAt(START.saturating_add(REPLY_DEADLINE))]
                );
                let advert = sign(CELLAR, &testing::advert(CELLAR, &testing::facts()));
                let late = CoordinatorIn::Quote(other, Ok(QuoteReply::Offer { advert }));
                let out = coordinator.step(deadline, late);
                assert_eq!(asked(&out), [&CoordinatorOut::Reserve(other)]);
            } else {
                assert_eq!(asked(&out), [&CoordinatorOut::Reserve(node(ATTIC))]);
            }
        }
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
                "runs roost 9.0.0, and this release of roost cannot read what the node can do",
            ),
            (
                "\u{1}",
                "this release of roost cannot read what the node can do",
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
            let not_made = CoordinatorOut::NotMade(node(ATTIC));
            for reply in [
                CoordinatorIn::Commit(node(ATTIC), Ok(CommitReply::Refuse(refusal(class)))),
                CoordinatorIn::NoCommit(node(ATTIC), lost()),
                CoordinatorIn::Commit(node(ATTIC), Ok(CommitReply::Expired)),
            ] {
                let out = committing().step(START, reply);
                assert_eq!(asked(&out), [&not_made, &next]);
            }
        }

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

    fn commit(on: u8) -> CoordinatorOut {
        CoordinatorOut::Commit(node(on), sign(on, &reservation(on)))
    }

    #[test]
    fn after_a_lost_commit_no_other_node_is_asked() {
        let useless: [fn() -> CoordinatorIn; 4] = [
            || CoordinatorIn::Commit(node(ATTIC), Err(lost())),
            || CoordinatorIn::Commit(node(ATTIC), Ok(CommitReply::Pending)),
            || CoordinatorIn::Commit(node(ATTIC), Ok(CommitReply::Committed(placed_on(CELLAR)))),
            // The one before may have arrived all the same.
            || CoordinatorIn::NoCommit(node(ATTIC), lost()),
        ];
        for first in &useless[..3] {
            for later in &useless {
                let mut coordinator = committing();
                let mut out = coordinator.step(START, first());
                let mut now = START;
                for _ in 0..COMMIT_LOOKS {
                    assert_eq!(asked(&out), [&commit(ATTIC)]);
                    assert_eq!(coordinator.step(now, later()), []);
                    now = now.saturating_add(COMMIT_INTERVAL);
                    out = coordinator.step(now, CoordinatorIn::Tick);
                }
                let unknown = PlacementOutcome::OutcomeUnknown(node(ATTIC));
                assert_eq!(*finished(&out), unknown);
            }
        }
    }

    /// It could not tell a commit that never got to the node from the end of the matter.
    #[test]
    fn no_commit_is_sent_while_nobody_knows_what_became_of_the_last() {
        let mut coordinator = committing();
        let mut now = START.saturating_add(REPLY_DEADLINE);
        for _ in 0..COMMIT_LOOKS {
            let out = coordinator.step(now, CoordinatorIn::Tick);
            assert!(asked(&out).is_empty(), "{out:?}");
            now = now.saturating_add(COMMIT_INTERVAL);
        }
        let mut never_sent = coordinator.clone();
        let out = coordinator.step(now, CoordinatorIn::Tick);
        let unknown = PlacementOutcome::OutcomeUnknown(node(ATTIC));
        assert_eq!(*finished(&out), unknown);

        let out = never_sent.step(now, CoordinatorIn::NoCommit(node(ATTIC), lost()));
        let next = CoordinatorOut::Reserve(node(CELLAR));
        assert_eq!(asked(&out), [&CoordinatorOut::NotMade(node(ATTIC)), &next]);
    }

    #[test]
    fn a_doubt_ends_with_what_the_node_says_to_the_same_commit() {
        let answer = |reply| {
            let mut coordinator = committing();
            let out = coordinator.step(START, CoordinatorIn::Commit(node(ATTIC), Err(lost())));
            assert_eq!(asked(&out), [&commit(ATTIC)]);
            let other = CoordinatorIn::Commit(node(CELLAR), Ok(CommitReply::Expired));
            assert_eq!(coordinator.step(START, other), []);
            coordinator.step(START, reply)
        };
        let to_commit = |reply| answer(CoordinatorIn::Commit(node(ATTIC), Ok(reply)));
        let out = to_commit(CommitReply::Committed(placed_on(ATTIC)));
        assert!(matches!(finished(&out), PlacementOutcome::Placed(..)));
        for no in [
            CommitReply::Expired,
            CommitReply::Refuse(refusal(RefusalClass::Busy)),
        ] {
            let next = CoordinatorOut::Reserve(node(CELLAR));
            let not_made = CoordinatorOut::NotMade(node(ATTIC));
            assert_eq!(asked(&to_commit(no)), [&not_made, &next]);
        }
        let out = answer(CoordinatorIn::Deleted(node(ATTIC)));
        assert_eq!(*finished(&out), PlacementOutcome::Deleted(node(ATTIC)));
        assert_eq!(answer(CoordinatorIn::Deleted(node(CELLAR))), []);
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

    /// A node with room for a few VMs of one vCPU, which does what the protocol asks of it. What it
    /// has reserved is only in its memory.
    #[derive(Debug)]
    struct Model {
        key: u8,
        room: usize,
        is_off: bool,
        reserved: BTreeMap<u8, ReservationId>,
        /// Committed, and not on the disk yet.
        storing: BTreeMap<u8, ReservationId>,
        vms: BTreeMap<u8, Signed<VmRecord>>,
        deleted: Vec<u8>,
        /// Every VM that it ever made.
        made: Vec<u8>,
        issued: u8,
    }

    impl Model {
        fn new(key: u8, room: usize) -> Self {
            Self {
                key,
                room,
                is_off: false,
                reserved: BTreeMap::new(),
                storing: BTreeMap::new(),
                vms: BTreeMap::new(),
                deleted: Vec::new(),
                made: Vec::new(),
                issued: 0,
            }
        }

        fn free(&self) -> usize {
            self.room - self.reserved.len() - self.storing.len() - self.vms.len()
        }

        fn store_all(&mut self) {
            for number in std::mem::take(&mut self.storing).into_keys() {
                let record = vm_record(number, self.key, &format!("vm-{number}"));
                self.vms.insert(number, sign(self.key, &record));
                self.made.push(number);
            }
        }

        fn dies(&mut self) {
            self.is_off = true;
            self.reserved.clear();
            self.storing.clear();
        }

        fn delete(&mut self, number: u8) {
            if self.vms.remove(&number).is_some() {
                self.deleted.push(number);
            }
        }

        fn has(&self, number: u8) -> bool {
            self.vms.contains_key(&number) || self.storing.contains_key(&number)
        }

        fn answer(&mut self, number: u8, request: &CoordinatorOut) -> Option<CoordinatorIn> {
            let me = node(self.key);
            let known = self.vms.get(&number).cloned();
            Some(match request {
                CoordinatorOut::Quote(_) => match known {
                    Some(record) => CoordinatorIn::Quote(me, Ok(QuoteReply::Existing(record))),
                    None => offer(self.key, u32::try_from(self.free()).unwrap()),
                },
                CoordinatorOut::Reserve(_) => {
                    let held = (self.reserved.get(&number)).or_else(|| self.storing.get(&number));
                    let held = held.copied();
                    let reply = if let Some(record) = known {
                        ReserveReply::Existing(record)
                    } else if self.deleted.contains(&number) {
                        ReserveReply::Conflict
                    } else if held.is_none() && self.free() == 0 {
                        ReserveReply::Refuse(refusal(RefusalClass::Capacity))
                    } else {
                        let id = held.unwrap_or_else(|| {
                            self.issued += 1;
                            let id = ReservationId::new(NOW, [self.issued; 10]);
                            self.reserved.insert(number, id);
                            id
                        });
                        let reservation = Reservation {
                            id,
                            vm: vm(number),
                            ..reservation(self.key)
                        };
                        ReserveReply::Reserved(sign(self.key, &reservation))
                    };
                    CoordinatorIn::Reserve(me, Ok(reply))
                }
                CoordinatorOut::Commit(_, reservation) => {
                    let id = reservation.peek_unverified().unwrap().id;
                    let reply = if let Some(record) = known {
                        CommitReply::Committed(record)
                    } else if self.deleted.contains(&number) {
                        return Some(CoordinatorIn::Deleted(me));
                    } else if self.storing.get(&number) == Some(&id) {
                        CommitReply::Pending
                    } else if self.reserved.get(&number) == Some(&id) {
                        self.reserved.remove(&number);
                        self.storing.insert(number, id);
                        return None;
                    } else {
                        CommitReply::Expired
                    };
                    CoordinatorIn::Commit(me, Ok(reply))
                }
                CoordinatorOut::Release(_, id) => {
                    self.reserved.retain(|_, held| held != id);
                    return None;
                }
                _ => return None,
            })
        }

        /// Waits until the VM of a commit is on the disk.
        fn answer_in_full(
            &mut self,
            number: u8,
            request: &CoordinatorOut,
        ) -> Option<CoordinatorIn> {
            self.answer(number, request).or_else(|| {
                self.store_all();
                let is_commit = matches!(request, CoordinatorOut::Commit(..));
                is_commit.then(|| self.answer(number, request)).flatten()
            })
        }
    }

    fn receiver(out: &CoordinatorOut) -> Option<NodeId> {
        match out {
            CoordinatorOut::Quote(node)
            | CoordinatorOut::Reserve(node)
            | CoordinatorOut::Commit(node, _)
            | CoordinatorOut::Release(node, _) => Some(*node),
            _ => None,
        }
    }

    /// The caller only learns that no answer came, whether the node got the request or not.
    fn no_answer(request: &CoordinatorOut) -> Option<CoordinatorIn> {
        match request {
            CoordinatorOut::Quote(node) => Some(CoordinatorIn::Quote(*node, Err(lost()))),
            CoordinatorOut::Reserve(node) => Some(CoordinatorIn::Reserve(*node, Err(lost()))),
            CoordinatorOut::Commit(node, _) => Some(CoordinatorIn::Commit(*node, Err(lost()))),
            _ => None,
        }
    }

    fn unsent(request: &CoordinatorOut) -> Option<CoordinatorIn> {
        match request {
            CoordinatorOut::Commit(node, _) => Some(CoordinatorIn::NoCommit(*node, lost())),
            other => no_answer(other),
        }
    }

    /// Who asked, and for which of its creates.
    type From = (usize, u32);

    const NOBODY_WAITS: u32 = u32::MAX;

    enum Mail {
        Request(From, CoordinatorOut),
        Reply(From, CoordinatorIn),
    }

    /// The numbers choose among the messages that are on their way, the nodes or the callers.
    #[derive(Clone, Copy, Debug)]
    enum Event {
        Arrives(u8),
        /// So does a request, and once more later: it was sent on two connections.
        Twice(u8),
        /// A request does not get there, and the caller may or may not know that.
        Lost(u8),
        Unsent(u8),
        /// A request has its effect, and the answer does not get back.
        Unanswered(u8),
        /// So does a commit, but later: see [`Event::Stored`].
        Slow(u8),
        Stored(u8),
        TimeIsUp,
        /// Nobody hears of it, and requests wait until the node is back or until they are lost.
        Dies(u8),
        ComesBack(u8),
        /// A request reaches the node, which dies of it and starts again at once.
        DiesOf(u8),
        Deletes(u8),
        /// A caller that has an answer sends the same request again.
        Repeats(u8),
    }

    fn events() -> impl Strategy<Value = Vec<Event>> {
        let any = any::<u8>;
        let event = prop_oneof![
            8 => any().prop_map(Event::Arrives),
            1 => any().prop_map(Event::Twice),
            1 => any().prop_map(Event::Lost),
            1 => any().prop_map(Event::Unsent),
            2 => any().prop_map(Event::Unanswered),
            2 => any().prop_map(Event::Slow),
            1 => any().prop_map(Event::Stored),
            3 => Just(Event::TimeIsUp),
            1 => any().prop_map(Event::Dies),
            2 => any().prop_map(Event::ComesBack),
            1 => any().prop_map(Event::DiesOf),
            2 => any().prop_map(Event::Deletes),
            1 => any().prop_map(Event::Repeats),
        ];
        prop::collection::vec(event, 0..120)
    }

    struct Caller {
        coordinator: Coordinator,
        wake: Option<Millis>,
        outcome: Option<PlacementOutcome>,
        /// What it has stored about the node that may have its VM.
        commit: Option<NodeId>,
        creates: u32,
    }

    /// Callers that want one VM each, who number them from 1.
    struct Play {
        nodes: Vec<Model>,
        callers: Vec<Caller>,
        mail: Vec<Mail>,
        now: Millis,
    }

    impl Play {
        fn new(rooms: [usize; 2], callers: u8) -> Self {
            let nodes = [ATTIC, CELLAR].into_iter().zip(rooms);
            let callers = (1..=callers).map(|n| Caller {
                coordinator: Coordinator::new(ask(n, &[ATTIC, CELLAR]), roster()),
                wake: Some(START),
                outcome: None,
                commit: None,
                creates: 0,
            });
            Self {
                nodes: nodes.map(|(key, room)| Model::new(key, room)).collect(),
                callers: callers.collect(),
                mail: Vec::new(),
                now: START,
            }
        }

        fn run(rooms: [usize; 2], callers: u8, events: &[Event]) -> Self {
            let mut play = Self::new(rooms, callers);
            for event in events {
                play.happens(*event);
            }
            play.end()
        }

        /// Nothing is lost but what some nodes have in memory when they die of a request, and every
        /// answer comes in time. A node that dies whenever it hears of the VM would be another matter.
        fn with_deaths(
            rooms: [usize; 2],
            callers: u8,
            deaths: &[(u8, bool)],
            mortal: &[u8],
        ) -> Self {
            let mut play = Self::new(rooms, callers);
            let mut left = COMMIT_LOOKS;
            for (at, dies) in deaths {
                if play.mail.is_empty() {
                    play.happens(Event::TimeIsUp);
                    continue;
                }
                let to = match &play.mail[usize::from(*at) % play.mail.len()] {
                    Mail::Request(_, request) => receiver(request),
                    Mail::Reply(..) => None,
                };
                let is_mortal = mortal.iter().any(|key| Some(node(*key)) == to);
                if *dies && is_mortal && left > 0 {
                    left -= 1;
                    play.happens(Event::DiesOf(*at));
                } else {
                    play.happens(Event::Arrives(*at));
                }
            }
            play.end()
        }

        /// Everything that is still on its way arrives, and at nodes that are on.
        fn end(mut self) -> Self {
            for at in [0, 1] {
                self.happens(Event::ComesBack(at));
                self.happens(Event::Stored(at));
            }
            for _ in 0..1_000 {
                if !self.mail.is_empty() {
                    self.happens(Event::Arrives(0));
                } else if self.callers.iter().any(|caller| caller.wake.is_some()) {
                    self.happens(Event::TimeIsUp);
                } else {
                    return self;
                }
            }
            panic!("it does not end");
        }

        /// However it goes on, one request has made one VM at most, and whoever placed it knows where.
        fn check(&self) {
            for node in &self.nodes {
                assert!(node.reserved.len() + node.storing.len() + node.vms.len() <= node.room);
            }
            for (n, caller) in (1..).zip(&self.callers) {
                let made = self.nodes.iter().flat_map(|node| &node.made);
                assert!(
                    made.filter(|vm| **vm == n).count() <= 1,
                    "{n} was made twice"
                );
                let mut here = self.nodes.iter().filter(|node| node.has(n));
                assert!(here.all(|its| caller.commit == Some(node(its.key))));
            }
        }

        fn happens(&mut self, event: Event) {
            let nodes = self.nodes.len();
            match event {
                Event::TimeIsUp => {
                    let callers = self.callers.iter().enumerate();
                    let next = callers.filter_map(|(n, caller)| Some((caller.wake?, n)));
                    if let Some((at, n)) = next.min() {
                        self.now = self.now.max(at);
                        self.step(n, CoordinatorIn::Tick);
                    }
                }
                Event::Stored(at) => self.nodes[usize::from(at) % nodes].store_all(),
                Event::Dies(at) => self.nodes[usize::from(at) % nodes].dies(),
                Event::ComesBack(at) => self.nodes[usize::from(at) % nodes].is_off = false,
                Event::Deletes(n) => {
                    let number = n % u8::try_from(self.callers.len()).unwrap() + 1;
                    self.nodes.iter_mut().for_each(|node| node.delete(number));
                }
                Event::Repeats(n) => self.repeat(usize::from(n) % self.callers.len()),
                Event::Arrives(at)
                | Event::Twice(at)
                | Event::Lost(at)
                | Event::Unsent(at)
                | Event::Unanswered(at)
                | Event::Slow(at)
                | Event::DiesOf(at) => {
                    if !self.mail.is_empty() {
                        let mail = self.mail.remove(usize::from(at) % self.mail.len());
                        self.moves(mail, event);
                    }
                }
            }
            self.check();
        }

        fn moves(&mut self, mail: Mail, event: Event) {
            let (from, request) = match mail {
                Mail::Request(from, request) => (from, request),
                Mail::Reply((to, create), reply) => {
                    // Nobody listens any more to what comes for an earlier one.
                    if create == self.callers[to].creates {
                        self.step(to, reply);
                    }
                    return;
                }
            };
            let to = receiver(&request).unwrap();
            let to = self.nodes.iter_mut().find(|n| node(n.key) == to).unwrap();
            let number = u8::try_from(from.0).unwrap() + 1;
            let reply = match event {
                Event::Lost(_) => no_answer(&request),
                Event::Unsent(_) => unsent(&request),
                _ if to.is_off => return self.mail.push(Mail::Request(from, request)),
                Event::Slow(_) => (to.answer(number, &request)).or_else(|| no_answer(&request)),
                Event::Unanswered(_) => {
                    to.answer_in_full(number, &request);
                    no_answer(&request)
                }
                Event::DiesOf(at) => {
                    to.answer(number, &request);
                    if at % 2 == 0 {
                        to.store_all();
                    }
                    to.dies();
                    to.is_off = false;
                    no_answer(&request)
                }
                _ => to.answer_in_full(number, &request),
            };
            if matches!(event, Event::Twice(_)) {
                self.mail
                    .push(Mail::Request((from.0, NOBODY_WAITS), request));
            }
            self.mail
                .extend(reply.map(|reply| Mail::Reply(from, reply)));
        }

        fn step(&mut self, to: usize, input: CoordinatorIn) {
            let caller = &mut self.callers[to];
            for out in caller.coordinator.step(self.now, input) {
                match out {
                    CoordinatorOut::WakeAt(at) => caller.wake = Some(at),
                    CoordinatorOut::Finished(outcome) => {
                        assert!(caller.outcome.replace(outcome).is_none());
                        caller.wake = None;
                    }
                    CoordinatorOut::NotMade(node) => {
                        assert_eq!(caller.commit.take(), Some(node));
                    }
                    request => {
                        if let CoordinatorOut::Commit(node, _) = &request {
                            caller.commit = Some(*node);
                        }
                        (self.mail).push(Mail::Request((to, caller.creates), request));
                    }
                }
            }
        }

        /// Whoever may have a VM already looks for that one first, and begins anew only once the
        /// node has never made it and nothing is on its way there any more.
        fn repeat(&mut self, n: usize) {
            let number = u8::try_from(n).unwrap() + 1;
            let is_its_commit = |mail: &Mail| match mail {
                Mail::Request((from, _), CoordinatorOut::Commit(..)) => *from == n,
                _ => false,
            };
            let caller = &mut self.callers[n];
            if let Some(on) = caller.commit {
                let its = self.nodes.iter().find(|its| node(its.key) == on).unwrap();
                let is_known = its.has(number) || its.deleted.contains(&number);
                let is_held = its.reserved.contains_key(&number);
                if its.is_off || is_known || is_held || self.mail.iter().any(is_its_commit) {
                    return;
                }
            }
            if caller.outcome.is_some() {
                *caller = Caller {
                    coordinator: Coordinator::new(caller.coordinator.ask.clone(), roster()),
                    wake: Some(self.now),
                    outcome: None,
                    commit: None,
                    creates: caller.creates + 1,
                };
            }
        }

        fn made(&self, n: u8) -> Vec<NodeId> {
            let nodes = self.nodes.iter().filter(|node| node.made.contains(&n));
            nodes.map(|its| node(its.key)).collect()
        }
    }

    #[test]
    fn without_losses_every_vm_that_fits_is_placed() {
        for rooms in (0..9).map(|n| [n / 3, n % 3]) {
            let play = Play::run(rooms, 3, &[]);
            let is_placed =
                |caller: &&Caller| matches!(caller.outcome, Some(PlacementOutcome::Placed(..)));
            let placed = play.callers.iter().filter(is_placed).count();
            assert_eq!(placed, rooms.iter().sum::<usize>().min(3));
            assert!(play.nodes.iter().all(|node| node.reserved.is_empty()));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn coordinators_never_overcommit_or_create_a_vm_twice(
            rooms in [0..3usize, 0..3usize],
            callers in 1..3u8,
            events in events(),
        ) {
            let play = Play::run(rooms, callers, &events);
            for (n, caller) in (1..).zip(&play.callers) {
                let made = play.made(n);
                match caller.outcome.as_ref().unwrap() {
                    PlacementOutcome::Placed(record, decision) => {
                        let on = record.peek_unverified().unwrap().node;
                        prop_assert_eq!(made, [on]);
                        let chosen = decision.chosen.first();
                        prop_assert!(chosen.is_none_or(|chosen| chosen.node == on));
                    }
                    PlacementOutcome::OutcomeUnknown(on) => {
                        prop_assert!(made.iter().all(|node| node == on));
                    }
                    PlacementOutcome::Deleted(on) => prop_assert_eq!(made, [*on]),
                    other => prop_assert!(made.is_empty(), "{other:?}"),
                }
            }
        }

        /// A node that is back knows whether it has the VM, so nobody is left with a riddle.
        #[test]
        fn a_node_that_dies_and_comes_back_leaves_no_doubt(
            rooms in [0..3usize, 0..3usize],
            deaths in prop::collection::vec((any::<u8>(), any::<bool>()), 0..60),
        ) {
            let is_unknown = |caller: &Caller| {
                matches!(caller.outcome, Some(PlacementOutcome::OutcomeUnknown(_)))
            };
            let play = Play::with_deaths(rooms, 3, &deaths, &[ATTIC, CELLAR]);
            prop_assert!(!play.callers.iter().any(is_unknown));

            // As long as one node stays on and has room, there is a VM.
            let play = Play::with_deaths([3, 1], 1, &deaths, &[ATTIC]);
            let outcome = play.callers[0].outcome.as_ref().unwrap();
            prop_assert!(matches!(outcome, PlacementOutcome::Placed(..)), "{outcome:?}");
            prop_assert_eq!(play.made(1).len(), 1);
        }
    }
}
