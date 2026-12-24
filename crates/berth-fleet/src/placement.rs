use async_trait::async_trait;
use berth_api::{CreateVm, PlanRequest, Problem, VmCreated};
use berth_auth::Permit;
use berth_fleet_core::{CallerEvidence, Decision};
use berth_service::PlacementService;

use crate::FleetNode;

#[async_trait]
impl PlacementService for FleetNode {
    async fn plan(&self, _permit: &Permit, _request: PlanRequest) -> Result<Decision, Problem> {
        Err(Problem::not_implemented("placement.plan"))
    }

    async fn create(
        &self,
        _permit: &Permit,
        _request: CreateVm,
        _body: Vec<u8>,
        _evidence: CallerEvidence,
    ) -> Result<VmCreated, Problem> {
        Err(Problem::not_implemented("placement.create"))
    }
}
