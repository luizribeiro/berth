use async_trait::async_trait;
use berth_api::{Problem, VmCreated};
use berth_auth::{Permit, Signed};
use berth_fleet_core::{
    CommitReply, NodeAdvert, OutcomeReply, QuoteReply, QuoteRequest, Reservation, ReserveReply,
    ReserveRequest,
};
use berth_service::Admission;
use berth_types::{ReservationId, VmId};

use crate::Node;

#[async_trait]
impl Admission for Node {
    async fn advert(&self) -> Result<Signed<NodeAdvert>, Problem> {
        Err(Problem::not_implemented("admission.advert"))
    }

    async fn quote(&self, _request: QuoteRequest) -> Result<QuoteReply, Problem> {
        Err(Problem::not_implemented("admission.quote"))
    }

    async fn reserve(
        &self,
        permit: &Permit,
        _request: ReserveRequest,
    ) -> Result<ReserveReply, Problem> {
        permit.require("vm.create")?;
        Err(Problem::not_implemented("admission.reserve"))
    }

    async fn commit(&self, _reservation: Signed<Reservation>) -> Result<CommitReply, Problem> {
        Err(Problem::not_implemented("admission.commit"))
    }

    async fn release(&self, _reservation: ReservationId, _vm: VmId) -> Result<(), Problem> {
        Err(Problem::not_implemented("admission.release"))
    }

    async fn outcome(&self, _vm: VmId) -> Result<OutcomeReply, Problem> {
        Err(Problem::not_implemented("admission.outcome"))
    }

    async fn created(&self, _vm: VmId) -> Result<VmCreated, Problem> {
        Err(Problem::not_implemented("admission.created"))
    }
}
