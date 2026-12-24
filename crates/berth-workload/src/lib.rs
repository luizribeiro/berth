//! What a guest may do: by default, only ask about itself.
#![allow(clippy::todo)]

use std::sync::Arc;

use async_trait::async_trait;
use berth_api::{
    CreateVm, LeaseReply, LeaseRequest, Operation, Problem, Quota, RunSandbox, SelfInfo,
    SelfMetadata,
};
use berth_auth::{Demand, Lease, Permit, Signed, WorkloadId};
use berth_service::{Deps, WorkloadService};
use berth_transport::BoxIo;
use berth_types::{Incarnation, VmId};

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

    async fn self_info(&self, _permit: &Permit) -> Result<SelfInfo, Problem> {
        Err(Problem::not_implemented("workload.self_info"))
    }

    async fn metadata(&self, _permit: &Permit) -> Result<SelfMetadata, Problem> {
        Err(Problem::not_implemented("workload.metadata"))
    }

    async fn quota(&self, _permit: &Permit) -> Result<Quota, Problem> {
        Err(Problem::not_implemented("workload.quota"))
    }

    async fn ready(&self, _permit: &Permit) -> Result<(), Problem> {
        Err(Problem::not_implemented("workload.ready"))
    }

    async fn delete_self(&self, _permit: &Permit) -> Result<Operation, Problem> {
        Err(Problem::not_implemented("workload.delete_self"))
    }

    async fn lease(
        &self,
        _who: &WorkloadId,
        _child: VmId,
        _demand: &Demand,
    ) -> Result<Signed<Lease>, Problem> {
        Err(Problem::not_implemented("workload.lease"))
    }

    async fn release(&self, _child: VmId) -> Result<(), Problem> {
        Err(Problem::not_implemented("workload.release"))
    }

    async fn grant_lease(
        &self,
        _permit: &Permit,
        _request: LeaseRequest,
    ) -> Result<LeaseReply, Problem> {
        Err(Problem::not_implemented("workload.grant_lease"))
    }

    async fn sandbox(&self, _request: RunSandbox) -> Result<CreateVm, Problem> {
        Err(Problem::not_implemented("workload.sandbox"))
    }
}
