use async_trait::async_trait;
use berth_api::{CreateVm, PlanRequest, Problem, VmCreated};
use berth_auth::{Permit, Signed};
use berth_fleet_core::{
    CallerEvidence, CommitReply, Decision, NodeAdvert, OutcomeReply, QuoteReply, QuoteRequest,
    Reservation, ReserveReply, ReserveRequest,
};
use berth_types::{ReservationId, VmId};

/// How a node takes VMs in. berth-node implements it for this node and berth-fleet for its peers,
/// so one create path serves both.
#[async_trait]
pub trait Admission: Send + Sync {
    async fn advert(&self) -> Result<NodeAdvert, Problem>;
    async fn quote(&self, request: QuoteRequest) -> Result<QuoteReply, Problem>;
    /// `permit` comes from this node's own check of the evidence in the request.
    async fn reserve(
        &self,
        permit: &Permit,
        request: ReserveRequest,
    ) -> Result<ReserveReply, Problem>;
    async fn commit(&self, reservation: Signed<Reservation>) -> Result<CommitReply, Problem>;
    async fn release(&self, reservation: ReservationId, vm: VmId) -> Result<(), Problem>;
    async fn outcome(&self, vm: VmId) -> Result<OutcomeReply, Problem>;
}

#[async_trait]
pub trait PlacementService: Send + Sync {
    async fn plan(&self, permit: &Permit, request: PlanRequest) -> Result<Decision, Problem>;
    /// `body` is the exact request body, which the evidence covers.
    async fn create(
        &self,
        permit: &Permit,
        request: CreateVm,
        body: Vec<u8>,
        evidence: CallerEvidence,
    ) -> Result<VmCreated, Problem>;
}
