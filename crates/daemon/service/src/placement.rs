use async_trait::async_trait;
use roost_api::{CreateVm, PlanReply, PlanRequest, Problem, VmCreated};
use roost_auth::{Permit, Principal, Signed};
use roost_fleet_core::{
    CallerEvidence, CommitReply, NodeAdvert, OutcomeReply, QuoteReply, QuoteRequest, Reservation,
    ReserveReply, ReserveRequest,
};
use roost_types::{Blake3, Manager, Name, NodeId, ReservationId, VmId};
use serde::{Deserialize, Serialize};

/// How a node takes VMs in. roost-node implements it for this node and roost-fleet for its peers,
/// so one create path serves both. The API checks `node.rpc` before it passes a peer's call on.
#[async_trait]
pub trait Admission: Send + Sync {
    async fn advert(&self) -> Result<Signed<NodeAdvert>, Problem>;
    /// `caller` is whom the evidence in the request speaks for. Whoever calls this has verified it.
    async fn quote(&self, caller: &Principal, request: QuoteRequest)
    -> Result<QuoteReply, Problem>;
    /// `permit` is for `vm.create`, from this node's own check of the evidence in the request.
    async fn reserve(
        &self,
        permit: &Permit,
        request: ReserveRequest,
    ) -> Result<ReserveReply, Problem>;
    async fn commit(&self, reservation: Signed<Reservation>) -> Result<CommitReply, Problem>;
    async fn release(&self, reservation: ReservationId, vm: VmId) -> Result<(), Problem>;
    async fn outcome(&self, vm: VmId) -> Result<OutcomeReply, Problem>;
    /// What the caller of [`PlacementService::create`] gets once this node committed to the VM.
    async fn created(&self, vm: VmId) -> Result<VmCreated, Problem>;
}

#[async_trait]
pub trait PlacementService: Send + Sync {
    async fn plan(
        &self,
        permit: &Permit,
        request: PlanRequest,
        manager: Option<Manager>,
    ) -> Result<PlanReply, Problem>;
    /// `request` has an id. `body` is the exact request body, which the evidence covers. With a
    /// manager, a repeated create returns the VM of the first one, see [`ManagedBinding`].
    async fn create(
        &self,
        permit: &Permit,
        request: CreateVm,
        body: Vec<u8>,
        evidence: CallerEvidence,
        manager: Option<Manager>,
    ) -> Result<VmCreated, Problem>;
    /// Whether an earlier request with this id has made its VM, as far as anybody can say.
    async fn may_have_made(&self, vm: VmId, project: &Name) -> Result<bool, Problem>;
    /// The node that runs the VM which `manager` calls by this name. When no such VM is known,
    /// every node is asked: `ExistsUnmanaged` if one has a VM with this name, `Unreachable` if one
    /// does not answer, and only then `NotFound`.
    async fn managed(
        &self,
        manager: &Manager,
        project: &Name,
        name: &Name,
    ) -> Result<NodeId, Problem>;
}

/// Which VM a declared name stands for. Stored before anything is reserved, so a create that is
/// repeated after a crash finds its first attempt and never makes a second VM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedBinding {
    pub manager: Manager,
    pub project: Name,
    pub name: Name,
    pub vm: VmId,
    /// Known once a node committed to the VM.
    pub node: Option<NodeId>,
    /// Digest of the body of the first create.
    pub body: Blake3,
}

impl ManagedBinding {
    /// No name contains a slash, so different bindings have different keys.
    pub fn key(manager: &Manager, project: &Name, name: &Name) -> String {
        format!("{manager}/{project}/{name}")
    }
}
