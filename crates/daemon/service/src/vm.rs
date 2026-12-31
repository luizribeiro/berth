use std::{collections::BTreeMap, net::SocketAddrV4, sync::Arc};

use async_trait::async_trait;
use bytes::Bytes;
use roost_api::{
    Applied, BackupAccess, BackupVm, CloneVm, Event, EventQuery, LocateReply, LocateRequest,
    Operation, PatchVm, Problem, PutVm, RestoreBackup, StreamChannel, Vm, VmCreated, VmLog, ops,
};
use roost_auth::{Permit, Principal, Signed, Target};
use roost_fleet_core::VmRecord;
use roost_store::{StoreError, Tx};
use roost_types::{ExecRequest, GiB, Millis, Name, OperationId, UniqueName, VmId, VmRef, VolumeId};
use tokio::sync::mpsc;

use crate::{WriteOptions, projects::ProjectsAfterJoin};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerVerb {
    Start,
    Stop,
    Restart,
    Reset,
}

impl PowerVerb {
    pub const fn op(self) -> &'static str {
        match self {
            Self::Start => ops::VM_START.spec.id,
            Self::Stop => ops::VM_STOP.spec.id,
            Self::Restart => ops::VM_RESTART.spec.id,
            Self::Reset => ops::VM_RESET.spec.id,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PowerOptions {
    pub force: bool,
    /// Instead of the VM's own graceful timeout.
    pub graceful: Option<Millis>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeleteOptions {
    /// Do not wait for the guest.
    pub power_off: bool,
    pub keep_volumes: bool,
    pub write: WriteOptions,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamRequest {
    Console { replay_bytes: u32 },
    Exec(ExecRequest),
    Connect { port: u16 },
}

impl StreamRequest {
    pub const fn op(&self) -> &'static str {
        match self {
            Self::Console { .. } => ops::VM_CONSOLE.spec.id,
            Self::Exec(_) => ops::VM_EXEC.spec.id,
            Self::Connect { .. } => ops::VM_CONNECT.spec.id,
        }
    }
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
    /// The port of the host that it takes, if it goes around the guest's agent.
    pub forward: Option<SocketAddrV4>,
}

/// Somebody uses a VM for as long as this exists.
#[derive(Debug)]
pub struct InUse {
    _counted: Arc<()>,
}

/// Those who use a VM in one way.
#[derive(Debug, Default)]
pub struct Users(Arc<()>);

impl Users {
    pub fn one_more(&self) -> InUse {
        InUse {
            _counted: self.0.clone(),
        }
    }

    pub fn is_any(&self) -> bool {
        Arc::strong_count(&self.0) > 1
    }
}

/// A volume of the storage service that is about to become larger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Growth {
    pub volume: VolumeId,
    pub size: GiB,
    pub is_on_image: bool,
}

/// The VMs of this node.
#[cfg_attr(feature = "testing", roost_test_double::double(TestVm))]
#[async_trait]
pub trait VmService: Send + Sync {
    async fn snapshots(&self, _permit: &Permit) -> Result<roost_api::VmSnapshots, Problem> {
        Err(Problem::not_implemented("listing disk snapshots"))
    }
    async fn snapshot(
        &self,
        _permit: &Permit,
        _request: roost_api::SnapshotVm,
        _seen: &str,
    ) -> Result<roost_api::Operation, Problem> {
        Err(Problem::not_implemented("changing disk snapshots"))
    }
    fn source(&self) -> Result<&dyn crate::moving::depart::Source, Problem> {
        Err(Problem::new(
            roost_api::ProblemCode::Unavailable,
            "this node cannot move VMs",
        ))
    }

    /// Finds the project of each VM again. Part of the step in which the node joins another fleet,
    /// which [`ProjectsAfterJoin::check`] can still refuse.
    fn join_fleet(
        &self,
        tx: &mut Tx<'_>,
        projects: &mut ProjectsAfterJoin<'_>,
    ) -> Result<(), StoreError>;
    fn destination(&self) -> Result<&dyn crate::moving::Destination, Problem> {
        Err(Problem::not_implemented("receiving a stopped VM"))
    }
    /// An incoming VM keeps its project alive before its signed ownership is published.
    async fn incoming_in(&self, _project: &UniqueName) -> Result<u64, Problem> {
        Ok(0)
    }
    /// Every VM. The caller authorizes each item.
    async fn list(&self, principal: &Principal) -> Result<Vec<Vm>, Problem>;
    /// Resolves a reference before authorization. `NotFound` must not reach a caller that may not
    /// read the path.
    async fn target(&self, vm: &VmRef, project: &Name) -> Result<Target, Problem>;
    /// The target of every VM, without the run that it is in. Each call of `target` waits for the
    /// host to say that one, and this never does.
    async fn targets(&self) -> Result<BTreeMap<VmId, Target>, Problem>;
    async fn get(&self, permit: &Permit) -> Result<Vm, Problem>;
    /// Replaces the spec. `NotFound` if there is no such VM, because a create needs a choice of node.
    async fn put(
        &self,
        permit: &Permit,
        vm: PutVm,
        options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem>;
    async fn patch(
        &self,
        permit: &Permit,
        patch: PatchVm,
        options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem>;
    async fn delete(&self, permit: &Permit, options: DeleteOptions) -> Result<Operation, Problem>;
    async fn power(
        &self,
        permit: &Permit,
        verb: PowerVerb,
        options: PowerOptions,
    ) -> Result<Operation, Problem>;
    async fn set_paused(&self, permit: &Permit, paused: bool) -> Result<Operation, Problem>;
    async fn unlock(&self, permit: &Permit) -> Result<Vm, Problem>;
    /// Fails if another VM of this node has the name. The caller has asked the other nodes, and whether
    /// somebody may take a new name in that project.
    async fn rename(&self, permit: &Permit, name: Name) -> Result<Vm, Problem>;
    /// `clone` has an id. `seen` is the version of the VM that the permit was given for: what the copy
    /// may have was decided by it.
    async fn clone_vm(
        &self,
        permit: &Permit,
        clone: CloneVm,
        seen: &str,
    ) -> Result<VmCreated, Problem>;
    /// Stores a backup of the VM in a directory of this node.
    async fn back_up(&self, permit: &Permit, backup: BackupVm) -> Result<Operation, Problem>;
    /// Gives the VM the disks of a backup of it, which `opens` is about. Its present ones stay as
    /// volumes.
    async fn restore_over(
        &self,
        permit: &Permit,
        opens: &Permit,
        access: BackupAccess,
    ) -> Result<Operation, Problem>;
    /// Makes a VM with the disks of a backup. `new` has an id, and repeating it makes no other VM.
    async fn restore_beside(
        &self,
        permit: &Permit,
        new: RestoreBackup,
    ) -> Result<VmCreated, Problem>;
    async fn stream(&self, permit: &Permit, request: StreamRequest) -> Result<VmStream, Problem>;
    /// A guest of this node got something under a grant, which counts as use of its own VM.
    fn guest_asks(&self, vm: VmId) -> InUse;
    /// What the serial console has shown, also of a VM that is stopped.
    async fn log(&self, permit: &Permit, previous: bool) -> Result<VmLog, Problem>;

    async fn processes(&self, permit: &Permit) -> Result<roost_api::VmProcesses, Problem>;
    /// Lets the VM that uses the volume have it in its new size. Without one, this only says whether
    /// the VMs of this node could ever. The caller has authorized the growth.
    async fn grow_volume(&self, growth: Growth, dry_run: bool) -> Result<(), Problem>;

    /// Every operation. The caller authorizes each item.
    async fn operations(&self, principal: &Principal) -> Result<Vec<Operation>, Problem>;
    async fn operation_target(&self, operation: OperationId) -> Result<Target, Problem>;
    async fn operation(&self, permit: &Permit) -> Result<Operation, Problem>;

    /// Everything that happens from now on, after what the query asks for from the past. The caller
    /// authorizes each item.
    async fn events(
        &self,
        principal: &Principal,
        query: EventQuery,
    ) -> Result<mpsc::Receiver<Event>, Problem>;

    /// Which VMs this node holds, signed by it.
    async fn records(&self) -> Result<Vec<Signed<VmRecord>>, Problem>;
    /// Answers another node that looks for a VM. An empty reply says that this node has none.
    async fn held(&self, permit: &Permit, request: LocateRequest) -> Result<LocateReply, Problem>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vm_is_in_use_until_the_last_one_is_gone() {
        let users = Users::default();
        assert!(!users.is_any());
        let (one, other) = (users.one_more(), users.one_more());
        drop(one);
        assert!(users.is_any());
        drop(other);
        assert!(!users.is_any());
    }

    #[test]
    fn every_verb_and_stream_is_an_operation() {
        let verbs = [
            (PowerVerb::Start, "vm.start"),
            (PowerVerb::Stop, "vm.stop"),
            (PowerVerb::Restart, "vm.restart"),
            (PowerVerb::Reset, "vm.reset"),
        ];
        for (verb, op) in verbs {
            assert_eq!(verb.op(), op);
        }
        let exec = ExecRequest {
            argv: vec!["true".to_owned()],
            env: BTreeMap::new(),
            cwd: None,
            user: None,
            pty: None,
        };
        let streams = [
            (StreamRequest::Console { replay_bytes: 0 }, "vm.console"),
            (StreamRequest::Exec(exec), "vm.exec"),
            (StreamRequest::Connect { port: 22 }, "vm.connect"),
        ];
        for (stream, op) in streams {
            assert_eq!(stream.op(), op);
        }
    }
}
