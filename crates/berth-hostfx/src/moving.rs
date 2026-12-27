use std::{
    fs::{self, File},
    io::ErrorKind,
};

use berth_privd_proto::HostRefusal;
use berth_types::{OperationId, VmId};

use crate::{Executor, HostError, Paths, UnitKind, UnitManager, accounts, error::Context, files};

pub(crate) fn pending(paths: &Paths, vm: &VmId) -> Result<Option<OperationId>, HostError> {
    let path = paths.move_block(vm);
    let damaged = || HostError::Invalid(format!("the move block of VM {vm} is damaged"));
    // An unreadable block, even a dangling link, must keep the VM down.
    let metadata = match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        metadata => metadata.context("reading", path.display())?,
    };
    if !metadata.is_file() {
        return Err(damaged());
    }
    let text = files::read_text(&path)?.ok_or_else(damaged)?;
    let operation = text.strip_suffix('\n').and_then(|id| id.parse().ok());
    operation.map(Some).ok_or_else(damaged)
}

fn blocked(vm: &VmId, operation: OperationId) -> HostError {
    HostError::Busy(format!("move {operation} blocks VM {vm}"))
}

pub(crate) fn check(paths: &Paths, vm: &VmId) -> Result<(), HostError> {
    if let Some(operation) = pending(paths, vm)? {
        return Err(blocked(vm, operation));
    }
    Ok(())
}

/// Systemd may have queued a start independently of the executor. The launcher keeps
/// this lock until the VMM's disks are open.
pub fn lock_for_start(paths: &Paths, vm: &VmId) -> Result<File, HostError> {
    let lock = accounts::lock_vm(paths, vm)?;
    check(paths, vm)?;
    Ok(lock)
}

impl<U: UnitManager> Executor<U> {
    /// The node may surrender ownership only after this succeeds.
    pub fn block_move(&self, vm: &VmId, operation: OperationId) -> Result<(), HostRefusal> {
        let paths = self.paths();
        let _lock = accounts::lock_vm(paths, vm)?;
        for kind in UnitKind::ALL {
            if !self.is_unit_down(vm, kind)? {
                return Err(HostError::Busy(format!("units of VM {vm} are still running")).into());
            }
        }
        match pending(paths, vm)? {
            Some(other) if other != operation => {
                return Err(blocked(vm, other).into());
            }
            // A retry may have seen the rename before the previous directory sync failed.
            Some(_) => files::sync_dir(&paths.vm_state(vm))?,
            None => {
                files::write_atomic(
                    &paths.move_block(vm),
                    format!("{operation}\n").as_bytes(),
                    0o600,
                )?;
            }
        }
        files::sync_dir(&paths.vms())?;
        files::sync_dir(paths.state())?;
        Ok(())
    }

    /// A return reuses the VM account, but brings a new set of volumes. The fence
    /// must outlive both the outgoing launch and the last boot-time start request.
    pub fn retire_move(&self, vm: &VmId, operation: OperationId) -> Result<(), HostRefusal> {
        let paths = self.paths();
        let _lock = accounts::lock_vm(paths, vm)?;
        if pending(paths, vm)? != Some(operation) {
            return Err(HostError::Busy(format!("wrong move for VM {vm}")).into());
        }
        files::remove_file(&paths.autostart_file(vm))?;
        files::remove_file(&paths.current(vm))?;
        files::sync_dir(&paths.vm_state(vm))?;
        files::remove_tree(&paths.generations(vm))?;
        files::sync_dir(&paths.vm_state(vm))?;
        Ok(())
    }

    /// Only after the node has durably cancelled the move or accepted a return.
    pub fn release_move(&self, vm: &VmId, operation: OperationId) -> Result<(), HostRefusal> {
        let paths = self.paths();
        let _lock = accounts::lock_vm(paths, vm)?;
        if let Some(other) = pending(paths, vm)? {
            if other != operation {
                return Err(blocked(vm, other).into());
            }
            files::remove_file(&paths.move_block(vm))?;
        }
        files::sync_dir(&paths.vm_state(vm))?;
        Ok(())
    }
}
