use async_trait::async_trait;
use berth_api::{
    Applied, CloneVm, Operation, PatchVm, Problem, PutVm, StreamChannel, Vm, VmCreated,
};
use berth_auth::{Permit, Principal, Target};
use berth_types::{ExecRequest, Millis, Name, OperationId, VmId, VmRef};
use bytes::Bytes;
use tokio::sync::mpsc;

use crate::WriteOptions;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerVerb {
    Start,
    Stop,
    Restart,
    Reset,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PowerOptions {
    pub force: bool,
    /// Instead of the VM's own graceful timeout.
    pub graceful: Option<Millis>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeleteOptions {
    pub force: bool,
    pub keep_volumes: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamRequest {
    Console { replay_bytes: u32 },
    Exec(ExecRequest),
    Connect { port: u16 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamFrame {
    pub channel: StreamChannel,
    pub data: Bytes,
}

/// A stream into a guest. Dropping either half closes it.
pub struct VmStream {
    pub input: mpsc::Sender<StreamFrame>,
    pub output: mpsc::Receiver<StreamFrame>,
}

/// The VMs of this node.
#[async_trait]
pub trait VmService: Send + Sync {
    /// Every VM. The caller authorizes each item.
    async fn list(&self, principal: &Principal) -> Result<Vec<Vm>, Problem>;
    /// Resolves a reference before authorization. `NotFound` must not reach a caller that may not
    /// read the path.
    async fn target(&self, vm: &VmRef, project: &Name) -> Result<Target, Problem>;
    async fn get(&self, permit: &Permit, vm: VmId) -> Result<Vm, Problem>;
    async fn put(
        &self,
        permit: &Permit,
        project: &Name,
        name: &Name,
        vm: PutVm,
        options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem>;
    async fn patch(
        &self,
        permit: &Permit,
        vm: VmId,
        patch: PatchVm,
        options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem>;
    async fn delete(
        &self,
        permit: &Permit,
        vm: VmId,
        options: DeleteOptions,
    ) -> Result<Operation, Problem>;
    async fn power(
        &self,
        permit: &Permit,
        vm: VmId,
        verb: PowerVerb,
        options: PowerOptions,
    ) -> Result<Operation, Problem>;
    async fn unlock(&self, permit: &Permit, vm: VmId) -> Result<Vm, Problem>;
    async fn clone_vm(
        &self,
        permit: &Permit,
        source: VmId,
        clone: CloneVm,
    ) -> Result<VmCreated, Problem>;
    async fn stream(
        &self,
        permit: &Permit,
        vm: VmId,
        request: StreamRequest,
    ) -> Result<VmStream, Problem>;
    /// Every operation. The caller authorizes each item.
    async fn operations(&self, principal: &Principal) -> Result<Vec<Operation>, Problem>;
    async fn operation(&self, permit: &Permit, id: OperationId) -> Result<Operation, Problem>;
}
