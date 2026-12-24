use async_trait::async_trait;
use berth_api::{CreateVm, PlanReply, PlanRequest, Problem, VmCreated};
use berth_auth::Permit;
use berth_fleet_core::CallerEvidence;
use berth_service::PlacementService;
use berth_types::Name;

use crate::FleetNode;

#[async_trait]
impl PlacementService for FleetNode {
    async fn plan(&self, permit: &Permit, _request: PlanRequest) -> Result<PlanReply, Problem> {
        permit.require("placement.plan")?;
        Err(Problem::not_implemented("placement.plan"))
    }

    async fn create(
        &self,
        _permit: &Permit,
        _request: CreateVm,
        _body: Vec<u8>,
        _evidence: CallerEvidence,
        _manager: Option<Name>,
    ) -> Result<VmCreated, Problem> {
        Err(Problem::not_implemented("placement.create"))
    }
}
