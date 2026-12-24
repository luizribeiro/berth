use berth_auth::{Signed, SignedPayload};
use berth_spec::VmPhase;
use berth_types::{Blake3, Millis, Name, NodeId, ReservationId, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{CallerEvidence, Decision, NodeAdvert, Requirements};

pub const QUOTE_DEADLINE: Millis = Millis(800);
pub const RESERVATION_TTL: Millis = Millis(15_000);
pub const MAX_ALTERNATES: usize = 3;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VmSummary {
    pub id: VmId,
    pub name: Name,
    pub project: Name,
    pub node: NodeId,
    pub phase: VmPhase,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuoteRequest {
    pub vm: VmId,
    pub requirements: Requirements,
    pub evidence: CallerEvidence,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum QuoteReply {
    Offer { advert: Box<NodeAdvert> },
    Refuse(Refusal),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReserveRequest {
    pub vm: VmId,
    /// The exact body of the create request, which the evidence covers.
    pub create: berth_types::Bytes64,
    pub evidence: CallerEvidence,
}

/// The clock starts at the node that issued it; other nodes only know the length.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reservation {
    pub id: ReservationId,
    pub vm: VmId,
    pub node: NodeId,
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
    /// The node already has this VM, so an earlier commit got through.
    Existing(VmSummary),
    Refuse(Refusal),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum CommitReply {
    Committed(VmSummary),
    Refuse(Refusal),
    Expired,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum OutcomeReply {
    Unknown,
    Reserved,
    Committed(VmSummary),
    Released,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, thiserror::Error)]
#[error("{reason}")]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Refusal {
    pub class: RefusalClass,
    pub reason: String,
    pub field: Option<String>,
}

/// Only `Capacity` and `Busy` make it worth asking another node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum RefusalClass {
    Capacity,
    Busy,
    Policy,
    Invalid,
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
    Tick,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoordinatorOut {
    Quote(NodeId),
    Reserve(NodeId),
    Commit(NodeId, Signed<Reservation>),
    Release(NodeId, ReservationId),
    AskOutcome(NodeId),
    WakeAt(Millis),
    Finished(PlacementOutcome),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlacementOutcome {
    Placed(VmSummary, Decision),
    NoCandidate(Decision),
    Refused(NodeId, Refusal),
    /// The commit's answer was lost. A pet is never created elsewhere after this.
    OutcomeUnknown(NodeId),
}

/// Quote, decide, reserve, commit, with fallback to the next best node. Sans-IO.
#[derive(Clone, Debug)]
pub struct Coordinator {
    vm: VmId,
    nodes: Vec<NodeId>,
}

impl Coordinator {
    pub fn new(vm: VmId, nodes: Vec<NodeId>) -> Self {
        Self { vm, nodes }
    }

    pub fn vm(&self) -> VmId {
        self.vm
    }

    pub fn nodes(&self) -> &[NodeId] {
        &self.nodes
    }

    pub fn step(&mut self, _now: Millis, _input: CoordinatorIn) -> Vec<CoordinatorOut> {
        todo!()
    }
}
