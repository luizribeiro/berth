use async_trait::async_trait;
use berth_api::{
    CreateVm, LeaseReply, LeaseRequest, Operation, Problem, Quota, RunSandbox, SelfInfo,
    SelfMetadata,
};
use berth_auth::{Demand, Lease, Permit, Signed, WorkloadId};
use berth_transport::BoxIo;
use berth_types::{Incarnation, VmId};

/// Guests as callers. A guest is known by the socket it speaks on.
#[async_trait]
pub trait WorkloadService: Send + Sync {
    /// Serves a connection the VM's proxy accepted. Ends when the incarnation does.
    async fn attach(&self, vm: VmId, incarnation: Incarnation, conn: BoxIo);
    async fn identity(&self, vm: VmId, incarnation: Incarnation) -> Result<WorkloadId, Problem>;
    async fn self_info(&self, permit: &Permit) -> Result<SelfInfo, Problem>;
    async fn metadata(&self, permit: &Permit) -> Result<SelfMetadata, Problem>;
    async fn quota(&self, permit: &Permit) -> Result<Quota, Problem>;
    async fn ready(&self, permit: &Permit) -> Result<(), Problem>;
    async fn delete_self(&self, permit: &Permit) -> Result<Operation, Problem>;
    /// Gets capacity for a child from the home node's ledger.
    async fn lease(
        &self,
        who: &WorkloadId,
        child: VmId,
        demand: &Demand,
    ) -> Result<Signed<Lease>, Problem>;
    async fn release(&self, child: VmId) -> Result<(), Problem>;
    /// The home node's side of [`WorkloadService::lease`], for a request from a peer.
    async fn grant_lease(
        &self,
        permit: &Permit,
        request: LeaseRequest,
    ) -> Result<LeaseReply, Problem>;
    /// Turns a sandbox request into the VM that placement will create.
    async fn sandbox(&self, request: RunSandbox) -> Result<CreateVm, Problem>;
}
