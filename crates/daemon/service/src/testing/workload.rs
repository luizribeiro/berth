use async_trait::async_trait;
use roost_api::{
    LeaseReply, LeaseRequest, Operation, Problem, Quota, SelfInfo, SelfMetadata, SettleRequest,
    UnleaseRequest,
};
use roost_auth::{Demand, Lease, Permit, Signed, WorkloadId};
use roost_fleet_core::VmRecord;
use roost_transport::BoxIo;
use roost_types::{Incarnation, Name, VmId};

use crate::{GuestRefusals, WorkloadService};

/// Node and fleet tests can observe guest activity but have no guest API or grant ledger.
pub trait TestWorkload: Send + Sync {
    fn unsupported<T>() -> Result<T, Problem>;
    fn on_attach(&self, vm: VmId, incarnation: Incarnation, conn: BoxIo);
    fn on_refused(&self, _: GuestRefusals) -> Result<(), Problem> {
        Self::unsupported()
    }
    fn on_settle(&self, _: Signed<VmRecord>) -> Result<(), Problem> {
        Self::unsupported()
    }
    fn on_release(&self, vm: VmId) -> Result<(), Problem>;
}

#[async_trait]
impl<T: TestWorkload> WorkloadService for T {
    async fn attach(&self, vm: VmId, incarnation: Incarnation, conn: BoxIo) {
        self.on_attach(vm, incarnation, conn)
    }

    async fn identity(&self, _vm: VmId, _incarnation: Incarnation) -> Result<WorkloadId, Problem> {
        T::unsupported()
    }

    async fn refused(&self, refusals: GuestRefusals) -> Result<(), Problem> {
        self.on_refused(refusals)
    }

    async fn self_info(&self, _permit: &Permit) -> Result<SelfInfo, Problem> {
        T::unsupported()
    }

    async fn metadata(&self, _permit: &Permit) -> Result<SelfMetadata, Problem> {
        T::unsupported()
    }

    async fn quota(&self, _permit: &Permit) -> Result<Quota, Problem> {
        T::unsupported()
    }

    async fn ready(&self, _permit: &Permit) -> Result<(), Problem> {
        T::unsupported()
    }

    async fn delete_self(&self, _permit: &Permit) -> Result<Operation, Problem> {
        T::unsupported()
    }

    async fn lease(
        &self,
        _who: &WorkloadId,
        _grant: Option<&Name>,
        _demand: &Demand,
    ) -> Result<Signed<Lease>, Problem> {
        T::unsupported()
    }

    async fn settle(&self, record: Signed<VmRecord>) -> Result<(), Problem> {
        self.on_settle(record)
    }

    async fn release(&self, vm: VmId) -> Result<(), Problem> {
        self.on_release(vm)
    }

    async fn grant_lease(
        &self,
        _permit: &Permit,
        _request: LeaseRequest,
    ) -> Result<LeaseReply, Problem> {
        T::unsupported()
    }

    async fn settle_lease(&self, _permit: &Permit, _request: SettleRequest) -> Result<(), Problem> {
        T::unsupported()
    }

    async fn end_lease(&self, _permit: &Permit, _request: UnleaseRequest) -> Result<(), Problem> {
        T::unsupported()
    }
}
