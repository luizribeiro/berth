//! What a guest may do: by default, only ask about itself.
#![allow(clippy::todo)]

use std::sync::Arc;

use async_trait::async_trait;
use berth_api::{
    LeaseReply, LeaseRequest, Operation, Problem, Quota, SelfInfo, SelfMetadata, SettleRequest,
    UnleaseRequest,
};
use berth_auth::{Demand, Lease, Permit, Signed, WorkloadId};
use berth_fleet_core::VmRecord;
use berth_service::{Deps, GuestRefusals, WorkloadService};
use berth_transport::BoxIo;
use berth_types::{Incarnation, Name, VmId};

struct Workload {
    _deps: Deps,
}

pub fn new(deps: Deps) -> Arc<dyn WorkloadService> {
    Arc::new(Workload { _deps: deps })
}

#[async_trait]
impl WorkloadService for Workload {
    async fn attach(&self, _vm: VmId, _incarnation: Incarnation, _conn: BoxIo) {
        todo!()
    }

    async fn identity(&self, _vm: VmId, _incarnation: Incarnation) -> Result<WorkloadId, Problem> {
        Err(Problem::not_implemented("workload.identity"))
    }

    async fn refused(&self, _refusals: GuestRefusals) -> Result<(), Problem> {
        Err(Problem::not_implemented("workload.refused"))
    }

    async fn self_info(&self, permit: &Permit) -> Result<SelfInfo, Problem> {
        permit.require("self.get")?;
        Err(Problem::not_implemented("workload.self_info"))
    }

    async fn metadata(&self, permit: &Permit) -> Result<SelfMetadata, Problem> {
        permit.require("self.metadata")?;
        Err(Problem::not_implemented("workload.metadata"))
    }

    async fn quota(&self, permit: &Permit) -> Result<Quota, Problem> {
        permit.require("self.quota")?;
        Err(Problem::not_implemented("workload.quota"))
    }

    async fn ready(&self, permit: &Permit) -> Result<(), Problem> {
        permit.require("self.ready")?;
        Err(Problem::not_implemented("workload.ready"))
    }

    async fn delete_self(&self, permit: &Permit) -> Result<Operation, Problem> {
        permit.require("self.delete")?;
        Err(Problem::not_implemented("workload.delete_self"))
    }

    async fn lease(
        &self,
        _who: &WorkloadId,
        _grant: Option<&Name>,
        _demand: &Demand,
    ) -> Result<Signed<Lease>, Problem> {
        Err(Problem::not_implemented("workload.lease"))
    }

    async fn settle(&self, _record: Signed<VmRecord>) -> Result<(), Problem> {
        Err(Problem::not_implemented("workload.settle"))
    }

    async fn release(&self, _vm: VmId) -> Result<(), Problem> {
        Err(Problem::not_implemented("workload.release"))
    }

    async fn grant_lease(
        &self,
        permit: &Permit,
        _request: LeaseRequest,
    ) -> Result<LeaseReply, Problem> {
        permit.require("noderpc.lease")?;
        Err(Problem::not_implemented("workload.grant_lease"))
    }

    async fn settle_lease(&self, permit: &Permit, _request: SettleRequest) -> Result<(), Problem> {
        permit.require("noderpc.settle")?;
        Err(Problem::not_implemented("workload.settle_lease"))
    }

    async fn end_lease(&self, permit: &Permit, _request: UnleaseRequest) -> Result<(), Problem> {
        permit.require("noderpc.unlease")?;
        Err(Problem::not_implemented("workload.end_lease"))
    }
}
