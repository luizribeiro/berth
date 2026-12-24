use async_trait::async_trait;
use berth_api::{Applied, CloneVm, Operation, PatchVm, Problem, PutVm, Vm, VmCreated};
use berth_auth::{Permit, Principal, Target};
use berth_types::{Name, OperationId, VmId, VmRef};

use berth_service::{
    DeleteOptions, PowerOptions, PowerVerb, StreamRequest, VmService, VmStream, WriteOptions,
};

use crate::Node;

#[async_trait]
impl VmService for Node {
    async fn list(&self, _principal: &Principal) -> Result<Vec<Vm>, Problem> {
        Err(Problem::not_implemented("vm.list"))
    }

    async fn target(&self, _vm: &VmRef, _project: &Name) -> Result<Target, Problem> {
        Err(Problem::not_implemented("vm.target"))
    }

    async fn get(&self, _permit: &Permit, _vm: VmId) -> Result<Vm, Problem> {
        Err(Problem::not_implemented("vm.get"))
    }

    async fn put(
        &self,
        _permit: &Permit,
        _project: &Name,
        _name: &Name,
        _vm: PutVm,
        _options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem> {
        Err(Problem::not_implemented("vm.put"))
    }

    async fn patch(
        &self,
        _permit: &Permit,
        _vm: VmId,
        _patch: PatchVm,
        _options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem> {
        Err(Problem::not_implemented("vm.patch"))
    }

    async fn delete(
        &self,
        _permit: &Permit,
        _vm: VmId,
        _options: DeleteOptions,
    ) -> Result<Operation, Problem> {
        Err(Problem::not_implemented("vm.delete"))
    }

    async fn power(
        &self,
        _permit: &Permit,
        _vm: VmId,
        _verb: PowerVerb,
        _options: PowerOptions,
    ) -> Result<Operation, Problem> {
        Err(Problem::not_implemented("vm.power"))
    }

    async fn unlock(&self, _permit: &Permit, _vm: VmId) -> Result<Vm, Problem> {
        Err(Problem::not_implemented("vm.unlock"))
    }

    async fn clone_vm(
        &self,
        _permit: &Permit,
        _source: VmId,
        _clone: CloneVm,
    ) -> Result<VmCreated, Problem> {
        Err(Problem::not_implemented("vm.clone_vm"))
    }

    async fn stream(
        &self,
        _permit: &Permit,
        _vm: VmId,
        _request: StreamRequest,
    ) -> Result<VmStream, Problem> {
        Err(Problem::not_implemented("vm.stream"))
    }

    async fn operations(&self, _principal: &Principal) -> Result<Vec<Operation>, Problem> {
        Err(Problem::not_implemented("vm.operations"))
    }

    async fn operation(&self, _permit: &Permit, _id: OperationId) -> Result<Operation, Problem> {
        Err(Problem::not_implemented("vm.operation"))
    }
}
