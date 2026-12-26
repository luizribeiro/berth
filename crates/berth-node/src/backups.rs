//! Backups of the VMs here.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use berth_api::{BackupVm, Operation, Problem, ProblemCode, StopReason};
use berth_auth::{Permit, Privilege};
use berth_backup_core::BackedUpVm;
use berth_ops::{Errand, Pause, VmOp};
use berth_service::{About, DiskToTake, TakeBackup, WantedBackup};
use berth_types::{BackupId, GiB, HowTaken, Millis, Name, VmId};

use crate::{
    Node,
    definition::graceful,
    internal,
    operations::{Change, locked},
    records::{OperationRow, VmRow},
    vms::check_start,
};

/// How often to look at most when a VM changes each time before its backup begins.
const ATTEMPTS: u32 = 5;

fn conflict(detail: impl Into<String>) -> Problem {
    Problem::new(ProblemCode::Conflict, detail)
}

/// How sure one can be of what the disks have, by how the last run ended.
fn how_left(row: &VmRow) -> HowTaken {
    match row.last_stop.as_ref().map(|stop| stop.reason) {
        // No guest has ever written to them.
        None if row.last_run.is_none() => HowTaken::Stopped,
        Some(StopReason::Guest | StopReason::Requested | StopReason::Expired) => HowTaken::Stopped,
        Some(
            StopReason::Forced
            | StopReason::GuestPanic
            | StopReason::OutOfMemory
            | StopReason::Crashed
            | StopReason::HostShutdown,
        ) => HowTaken::PowerCut,
        None | Some(StopReason::LaunchFailed | StopReason::Unknown) => HowTaken::Unknown,
    }
}

/// Its disks may not be what the record says, or nobody has made them yet.
fn check_settled(row: &VmRow, then: &str) -> Result<(), Problem> {
    if row.definition.applied {
        return Ok(());
    }
    let detail = format!("a change of the VM waits for its next start; start it once, then {then}");
    Err(conflict(detail))
}

fn backed_up(row: &VmRow) -> BackedUpVm {
    let mut spec = row.spec().clone().into_inner();
    if row.definition.seed.is_some() {
        // The guest looks for its disk again, and a VM with nothing but old disks gets one only if its
        // spec says so.
        spec.cloud_init.get_or_insert_default();
    }
    BackedUpVm {
        name: row.name.clone(),
        project: row.project.name.clone(),
        labels: row.labels.clone(),
        spec,
        origins: row.definition.origins.clone(),
        has: row.definition.has.clone(),
        identity: row.definition.identity.clone().into(),
        unknown: BTreeSet::new(),
    }
}

impl Node {
    pub async fn back_up(
        self: &Arc<Self>,
        permit: &Permit,
        wanted: BackupVm,
    ) -> Result<Operation, Problem> {
        permit.require("vm.backup")?;
        for _ in 1..ATTEMPTS {
            match self.try_back_up(permit, &wanted).await {
                Err(problem) if problem.code == ProblemCode::PreconditionFailed => {}
                result => return result,
            }
        }
        self.try_back_up(permit, &wanted).await
    }

    /// Fails if the VM changes after this has looked at it.
    async fn try_back_up(
        self: &Arc<Self>,
        permit: &Permit,
        wanted: &BackupVm,
    ) -> Result<Operation, Problem> {
        let vm = permit.vm_id()?;
        let stored = self.row(vm).await?;
        let row = &stored.record;
        if let Some(lock) = &row.lock {
            return Err(locked(lock, self.deps.clock.now()));
        }
        check_settled(row, "back it up")?;
        let unit = self.unit(vm).await?;
        let chosen = wanted.graceful_seconds;
        let chosen = chosen.map(|seconds| Millis(u64::from(seconds) * 1_000));
        let pause = chosen.unwrap_or_else(|| graceful(row.spec()));
        if let Some(unit) = &unit {
            if !wanted.stop {
                let detail = "the VM runs, and only one that is down can be backed up so far";
                let hint = "--stop shuts it down for as long as its disks are read, and starts it \
                            again";
                return Err(conflict(detail).with_hint(hint));
            }
            permit.require_also(Privilege::VmPower)?;
            check_start(row, self.deps.clock.now())?;
            self.check_restart(row)?;
            self.check_graceful(unit, pause)?;
        }
        let mut pools = vec![Name::default_storage()];
        pools.extend(row.spec().disks.values().map(|disk| disk.storage.clone()));
        let backups = self.deps.late.backups()?;
        let sizes = row.definition.disks.values().filter_map(|disk| disk.size);
        let root = backups.choose_root(WantedBackup {
            root: wanted.root.as_ref(),
            vm,
            project: &row.project,
            pools: &pools,
            size: sizes.fold(GiB(0), GiB::saturating_add),
            same_disk: wanted.same_disk,
        });
        let root = root.await?;
        let on_host = self.launch_on_host(vm).await?;
        let backup = BackupId::new(self.deps.clock.now(), rand::random());
        let node = self.clone();
        let begun = self.begin(vm, Some(stored.version), move |row| {
            let (pause, before) = if unit.is_some() {
                node.hold_all(row)?;
                let next = node.refreshed(row, false, on_host)?;
                let (define, before) = row.start_with(next, true);
                let graceful = pause;
                (Some(Pause { graceful, define }), before)
            } else {
                (None, None)
            };
            let op = VmOp::Backup {
                vm,
                backup,
                root,
                pause,
            };
            Ok(Change {
                before,
                ..Change::from(op)
            })
        });
        Ok(begun.await?.operation)
    }

    /// What another service does for an operation. `row` is the operation as it was when this
    /// process began to drive it.
    pub async fn errand(&self, row: &OperationRow, errand: Errand) -> Result<(), Problem> {
        let backups = self.deps.late.backups()?;
        let VmOp::Backup {
            vm, backup, root, ..
        } = &row.op
        else {
            return Err(internal("the operation needs no backups"));
        };
        match errand {
            // It was done before a restart.
            Errand::Take if row.is_done(VmOp::READ) => Ok(()),
            Errand::Take => {
                let taken = self.to_take(*vm, *backup, root).await?;
                backups.take(taken).await
            }
            Errand::Check => backups.finish(root, *vm, *backup).await,
            Errand::GiveUp => {
                backups.give_up(root, *vm, *backup).await;
                Ok(())
            }
        }
    }

    async fn to_take(&self, vm: VmId, id: BackupId, root: &Name) -> Result<TakeBackup, Problem> {
        let row = self.row(vm).await?.record;
        let mut disks = BTreeMap::new();
        for (name, disk) in &row.definition.disks {
            let size = disk.size;
            let size = size.ok_or_else(|| internal(format!("the disk {name} has no size")))?;
            let taken = DiskToTake {
                volume: disk.volume,
                size,
                image: disk.base.map(|base| base.digest),
            };
            disks.insert(name.clone(), taken);
        }
        Ok(TakeBackup {
            id,
            root: root.clone(),
            vm,
            project: row.project.clone(),
            how: how_left(&row),
            definition: backed_up(&row),
            disks,
            nvram: row.definition.nvram,
        })
    }
}
