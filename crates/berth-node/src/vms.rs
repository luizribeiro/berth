use async_trait::async_trait;
use berth_api::{
    Applied, CloneVm, Event, EventQuery, LocateReply, LocateRequest, Operation, PatchVm, Problem,
    PutVm, Vm, VmCreated,
};
use berth_auth::{Permit, Principal, Signed, Target};
use berth_fleet_core::VmRecord;
use berth_service::{
    DeleteOptions, PowerOptions, PowerVerb, StreamRequest, VmService, VmStream, WriteOptions,
};
use berth_types::{Name, OperationId, VmRef};
use tokio::sync::mpsc;

use crate::Node;

#[async_trait]
impl VmService for Node {
    async fn list(&self, _principal: &Principal) -> Result<Vec<Vm>, Problem> {
        Err(Problem::not_implemented("vm.list"))
    }

    async fn target(&self, _vm: &VmRef, _project: &Name) -> Result<Target, Problem> {
        Err(Problem::not_implemented("vm.target"))
    }

    async fn get(&self, permit: &Permit) -> Result<Vm, Problem> {
        permit.require("vm.get")?;
        Err(Problem::not_implemented("vm.get"))
    }

    async fn put(
        &self,
        permit: &Permit,
        _vm: PutVm,
        _options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem> {
        permit.require("vm.put")?;
        Err(Problem::not_implemented("vm.put"))
    }

    async fn patch(
        &self,
        permit: &Permit,
        _patch: PatchVm,
        _options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem> {
        permit.require("vm.patch")?;
        Err(Problem::not_implemented("vm.patch"))
    }

    async fn delete(&self, permit: &Permit, _options: DeleteOptions) -> Result<Operation, Problem> {
        permit.require("vm.delete")?;
        Err(Problem::not_implemented("vm.delete"))
    }

    async fn power(
        &self,
        permit: &Permit,
        verb: PowerVerb,
        _options: PowerOptions,
    ) -> Result<Operation, Problem> {
        permit.require(verb.op())?;
        Err(Problem::not_implemented("vm.power"))
    }

    async fn unlock(&self, permit: &Permit) -> Result<Vm, Problem> {
        permit.require("vm.unlock")?;
        Err(Problem::not_implemented("vm.unlock"))
    }

    async fn clone_vm(&self, permit: &Permit, _clone: CloneVm) -> Result<VmCreated, Problem> {
        permit.require("vm.clone")?;
        Err(Problem::not_implemented("vm.clone_vm"))
    }

    async fn stream(&self, permit: &Permit, request: StreamRequest) -> Result<VmStream, Problem> {
        permit.require(request.op())?;
        Err(Problem::not_implemented("vm.stream"))
    }

    async fn operations(&self, _principal: &Principal) -> Result<Vec<Operation>, Problem> {
        Err(Problem::not_implemented("vm.operations"))
    }

    async fn operation_target(&self, _operation: OperationId) -> Result<Target, Problem> {
        Err(Problem::not_implemented("vm.operation_target"))
    }

    async fn operation(&self, permit: &Permit) -> Result<Operation, Problem> {
        permit.require("operation.get")?;
        Err(Problem::not_implemented("vm.operation"))
    }

    async fn events(
        &self,
        _principal: &Principal,
        _query: EventQuery,
    ) -> Result<mpsc::Receiver<Event>, Problem> {
        Err(Problem::not_implemented("vm.events"))
    }

    async fn records(&self) -> Result<Vec<Signed<VmRecord>>, Problem> {
        Err(Problem::not_implemented("vm.records"))
    }

    async fn held(&self, permit: &Permit, _request: LocateRequest) -> Result<LocateReply, Problem> {
        permit.require("noderpc.locate")?;
        Err(Problem::not_implemented("vm.held"))
    }
}
