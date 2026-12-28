use async_trait::async_trait;
use roost_api::{
    LeaseReply, LeaseRequest, Operation, Problem, Quota, SelfInfo, SelfMetadata, SettleRequest,
    UnleaseRequest,
};
use roost_auth::{Demand, Lease, Permit, Signed, Usage, WorkloadId};
use roost_fleet_core::VmRecord;
use roost_transport::BoxIo;
use roost_types::{Incarnation, Name, VmId};
use roost_vmm_proto::GuestRefusal;

/// Requests of one guest that its proxy turned away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestRefusals {
    pub vm: VmId,
    pub reason: GuestRefusal,
    /// Written by the guest. The proxy cut it to a few printable bytes.
    pub method: String,
    pub path_prefix: String,
    pub count: u32,
}

/// Guests as callers. A guest is known by the socket it speaks on.
#[cfg_attr(feature = "testing", roost_test_double::double(TestWorkload))]
#[async_trait]
pub trait WorkloadService: Send + Sync {
    /// Serves a connection the VM's proxy accepted. Ends when the incarnation does.
    async fn attach(&self, vm: VmId, incarnation: Incarnation, conn: BoxIo);
    async fn identity(&self, vm: VmId, incarnation: Incarnation) -> Result<WorkloadId, Problem>;
    /// Writes them to the audit log.
    async fn refused(&self, refusals: GuestRefusals) -> Result<(), Problem>;

    async fn self_info(&self, permit: &Permit) -> Result<SelfInfo, Problem>;
    async fn metadata(&self, permit: &Permit) -> Result<SelfMetadata, Problem>;
    async fn quota(&self, permit: &Permit) -> Result<Quota, Problem>;
    async fn ready(&self, permit: &Permit) -> Result<(), Problem>;
    async fn delete_self(&self, permit: &Permit) -> Result<Operation, Problem>;

    /// Gets capacity for a child from the home node, which also chooses the child's id. A guest with
    /// more than one grant has to name one.
    async fn lease(
        &self,
        who: &WorkloadId,
        grant: Option<&Name>,
        demand: &Demand,
    ) -> Result<Signed<Lease>, Problem>;
    /// Tells the home node where a child landed. Until then the child cannot use its own grants.
    async fn settle(&self, record: Signed<VmRecord>) -> Result<(), Problem>;
    /// Tells the home node that a child, or a VM that a grant names, is gone.
    async fn release(&self, vm: VmId) -> Result<(), Problem>;

    /// What the VMs created under a grant use now. `None` on every node but the home, which keeps the
    /// only ledger.
    async fn usage(&self, _grant: &Name) -> Result<Option<Usage>, Problem> {
        Ok(None)
    }

    /// The home node's side of `lease`, `settle` and `release`, for a request from a peer.
    async fn grant_lease(
        &self,
        permit: &Permit,
        request: LeaseRequest,
    ) -> Result<LeaseReply, Problem>;
    async fn settle_lease(&self, permit: &Permit, request: SettleRequest) -> Result<(), Problem>;
    async fn end_lease(&self, permit: &Permit, request: UnleaseRequest) -> Result<(), Problem>;
}

#[cfg(all(test, feature = "testing"))]
#[tokio::test]
async fn doubles_preserve_service_defaults_and_decline_unhandled_requests() {
    struct Guest;

    #[async_trait]
    impl TestWorkload for Guest {
        async fn attach(&self, _: VmId, _: Incarnation, _: BoxIo) {}
    }

    let service: &dyn WorkloadService = &Guest;
    let name = Name::default_storage();
    assert!(service.usage(&name).await.unwrap().is_none());
    let vm = VmId::new(roost_types::UnixMillis(1), [1; 10]);
    let error = service.release(vm).await.unwrap_err();
    assert_eq!(error.code, roost_api::ProblemCode::NotImplemented);
}
