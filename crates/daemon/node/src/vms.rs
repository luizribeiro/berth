use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use roost_api::{
    Applied, BackupAccess, BackupVm, CloneVm, DesiredPower, Event, EventQuery, LocateReply,
    LocateRequest, Operation, PatchVm, Problem, ProblemCode, PutVm, RestoreBackup, Vm, VmCreated,
    VmLog, ops,
};
use roost_auth::{AllowReason, Permit, Principal, Signed, SystemTask, Target};
use roost_caps::Cap;
use roost_fleet_core::VmRecord;
use roost_ops::{Define, VmOp};
use roost_service::{
    About, DeleteOptions, Growth, InUse, PowerOptions, PowerVerb, StreamRequest, VmService,
    VmStream, WriteOptions, projects::ProjectsAfterJoin, settings,
};
use roost_spec::{RunStrategy, SpecChange};
use roost_store::{Expect, StoreError, Tx, Version, Versioned};
use roost_types::{Millis, Name, OperationId, UnixMillis, VmId, VmRef, VmUse};
use tokio::sync::mpsc;

use crate::{
    Handle, Node,
    definition::graceful,
    operations::{Begun, Change, Met, no_vm},
    platform::is_up,
    reconfigure::{check_manager, version},
    records::{Definition, OperationRow, VmRow},
};

impl Node {
    /// Why an operation failed, if it did.
    pub async fn failure(&self, id: OperationId) -> Result<Option<Problem>, Problem> {
        Ok(self.operation_row(id).await?.operation.error)
    }

    pub async fn operation_row(&self, id: OperationId) -> Result<OperationRow, Problem> {
        let key = id.to_string();
        let row = self.deps.store.read(move |tx| tx.get::<OperationRow>(&key));
        let row = row
            .await?
            .ok_or_else(|| Problem::new(ProblemCode::NotFound, "there is no such operation"))?;
        Ok(row.record)
    }

    pub async fn power(
        self: &Arc<Self>,
        permit: &Permit,
        verb: PowerVerb,
        options: PowerOptions,
        if_match: Option<Version>,
    ) -> Result<Operation, Problem> {
        permit.require(verb.op())?;
        let vm = permit.vm_id()?;
        let is_system = permit.principal().is_none();
        if !is_system {
            // Also if the node is about to start the VM by itself, and this only waits for that.
            self.saw_use(vm, VmUse::Change);
            if matches!(verb, PowerVerb::Start | PowerVerb::Restart) {
                self.start_is_asked(vm).await?;
            }
        }
        let stored = self.row(vm).await?;
        let row = &stored.record;
        if verb == PowerVerb::Start
            && let Some(running) = self.running_start(row).await?
        {
            return Ok(running);
        }
        // Nothing may give way to a request that is refused after that.
        check_power(row, verb, true, self.deps.clock.now())?;
        if verb == PowerVerb::Restart {
            self.check_restart(row)?;
        }
        let graceful = patience(row, &options, self.deps.clock.now());
        let wanted = power_op(vm, verb, graceful, None);
        let is_chosen = options.force || options.graceful.is_some();
        if let Met::Does(running) = self.meet(&stored, &wanted, is_chosen).await? {
            return Ok(*running);
        }
        let unit = self.unit(vm).await?;
        if verb == PowerVerb::Start && unit.is_none() {
            self.wait_for_ports(vm).await?;
        }
        let on_host = self.launch_on_host(vm).await?;
        let node = self.clone();
        // A start that ran meanwhile is over, and the VM may be up with the ports that this one
        // would find taken.
        let seen = (verb == PowerVerb::Start).then_some(stored.version);
        let begun = self.begin(vm, if_match.or(seen), move |row| {
            let is_up = unit.is_some();
            check_power(row, verb, is_up, node.deps.clock.now())?;
            // Also if it is up, because its guest may be shutting down.
            if matches!(verb, PowerVerb::Start | PowerVerb::Restart) {
                node.hold_all(row)?;
            }
            let graceful = patience(row, &options, node.deps.clock.now());
            match (verb, &unit) {
                (PowerVerb::Reset, Some(unit)) => {
                    node.check_command(unit, &row.definition, Cap::Reset)?
                }
                // Nobody is there to say that the VM may be cut off when its time is over.
                (PowerVerb::Stop | PowerVerb::Restart, Some(unit)) if !is_system => {
                    node.check_graceful(unit, &row.definition, graceful)?;
                }
                _ => {}
            }
            let next = match verb {
                PowerVerb::Start if !is_up => node.refreshed(row, true, on_host)?,
                PowerVerb::Restart => node.refreshed(row, false, on_host)?,
                _ => None,
            };
            let change = plan_power(row, verb, graceful, next, is_up);
            if verb == PowerVerb::Stop && !is_system && !is_up {
                row.is_to_stay_down();
                // One that nobody used gave its room away, and others may have it by now.
                let _ = node.resize(&mut node.state().ledger, row, None);
            }
            Ok(Change {
                is_own: is_system,
                ..change
            })
        });
        match begun.await {
            // Another start can have begun while this one looked at the host.
            Err(problem) if verb == PowerVerb::Start && problem.code == ProblemCode::Locked => {
                let row = self.row(vm).await?.record;
                self.running_start(&row).await?.ok_or(problem)
            }
            Err(problem)
                if verb == PowerVerb::Start
                    && if_match.is_none()
                    && problem.code == ProblemCode::PreconditionFailed =>
            {
                Box::pin(self.power(permit, verb, options, None)).await
            }
            begun => begun.map(|begun| begun.operation),
        }
    }

    async fn running_start(&self, row: &VmRow) -> Result<Option<Operation>, Problem> {
        let Some(lock) = &row.lock else {
            return Ok(None);
        };
        if lock.reason == crate::depart::REASON {
            return Err(crate::operations::locked(lock, self.deps.clock.now()));
        }
        let running = self.operation_row(lock.operation).await?;
        Ok(matches!(running.op, VmOp::Start { .. }).then_some(running.operation))
    }

    pub async fn delete(
        self: &Arc<Self>,
        permit: &Permit,
        options: DeleteOptions,
    ) -> Result<Operation, Problem> {
        // The permit names the VM, so a guest that may delete itself reaches no other one.
        let is_itself = permit.require(ops::VM_DELETE.spec.id).is_err();
        if is_itself {
            permit.require(ops::SELF_DELETE.spec.id)?;
        }
        let DeleteOptions {
            power_off,
            keep_volumes,
            write,
        } = options;
        if write.dry_run {
            return Err(Problem::not_implemented("a dry run of a deletion"));
        }
        let write = write.permitted_by(permit);
        let vm = permit.vm_id()?;
        let principal = permit.principal().cloned();
        let is_system = principal.is_none();
        if !is_system {
            // Before an idle stop gives way to this, or the next one could begin first.
            self.saw_use(vm, VmUse::Change);
        }
        let mut expected = write.if_match.as_deref().map(version).transpose()?;
        let clock = self.deps.clock.clone();
        let graceful = move |row: &VmRow| match power_off {
            true => Millis(0),
            false => row.patience(graceful(row.spec()), clock.now()),
        };
        let deletion = move |row: &VmRow, graceful| {
            let mut volumes = row.volumes();
            for volume in &mut volumes {
                let mut disks = row.definition.disks.values();
                volume.keep |= keep_volumes && disks.any(|disk| disk.volume == volume.id);
            }
            VmOp::Delete {
                vm,
                graceful,
                volumes,
            }
        };
        let stored = self.row(vm).await?;
        check_manager(&stored.record, &write)?;
        check_protection(&stored.record, principal.as_ref())?;
        check_temporary(&stored.record, is_itself)?;
        if expected.is_none_or(|expected| expected == stored.version) {
            let wanted = deletion(&stored.record, graceful(&stored.record));
            match self.meet(&stored, &wanted, power_off).await? {
                Met::Does(running) => return Ok(*running),
                // The end of the operation that gave way is a change of its own.
                Met::Nobody(now) => expected = expected.map(|_| now),
            }
        }
        let unit = self.unit(vm).await?;
        let was_stopped = *permit.reason() == AllowReason::System(SystemTask::StoppedReaper);
        let node = self.clone();
        let begun: Begun = self
            .begin(vm, expected, move |row| {
                check_manager(row, &write)?;
                check_protection(row, principal.as_ref())?;
                check_temporary(row, is_itself)?;
                // The host or somebody on it may have started the VM, and a start that failed for lack
                // of room counts as well. The record says nothing of either.
                if was_stopped && (unit.is_some() || !node.is_left(row)) {
                    let detail = "somebody wants the VM again";
                    return Err(Problem::new(ProblemCode::PreconditionFailed, detail));
                }
                if !row.snapshots.is_empty() {
                    return Err(Problem::new(
                        ProblemCode::Conflict,
                        "delete local snapshots before deleting this VM",
                    ));
                }
                let graceful = graceful(row);
                // Nobody is there to say that the VM may be cut off when its time is over.
                if let Some(unit) = unit.filter(|_| !is_system) {
                    node.check_graceful(&unit, &row.definition, graceful)?;
                }
                Ok(Change {
                    is_own: is_system,
                    ..Change::from(deletion(row, graceful))
                })
            })
            .await?;
        Ok(begun.operation)
    }
}

/// Nobody gets around it with force. Only for the manifest of the node there is no second command:
/// to remove the entry of a VM is the decision, unless the entry itself asked for the protection.
fn check_protection(row: &VmRow, by: Option<&Principal>) -> Result<(), Problem> {
    let manifest = by.and_then(Principal::manifest);
    let is_removed_entry = manifest.is_some() && manifest == row.manager;
    let is_chosen = row.definition.completed().is_protected_by_choice();
    if !row.spec().protected() || (is_removed_entry && !is_chosen) {
        return Ok(());
    }
    let detail = "the VM is protected from being deleted; set protected to false first";
    Err(Problem::new(ProblemCode::Conflict, detail))
}

/// The guest was allowed to delete its VM because the VM is ephemeral, and whoever owns it may have
/// decided to keep it since then.
fn check_temporary(row: &VmRow, is_itself: bool) -> Result<(), Problem> {
    if !is_itself || row.spec().lifetime().is_ephemeral() {
        return Ok(());
    }
    let detail = "the VM is a persistent one by now, so it may not delete itself";
    Err(Problem::new(ProblemCode::Conflict, detail))
}

fn check_power(row: &VmRow, verb: PowerVerb, is_up: bool, now: UnixMillis) -> Result<(), Problem> {
    match verb {
        PowerVerb::Start | PowerVerb::Restart => check_start(row, now),
        PowerVerb::Reset if !is_up => {
            Err(Problem::new(ProblemCode::Conflict, "the VM does not run"))
        }
        PowerVerb::Reset | PowerVerb::Stop => Ok(()),
    }
}

/// Whether the VM may run at all.
pub fn check_start(row: &VmRow, now: UnixMillis) -> Result<(), Problem> {
    let detail = if row.spec().run_strategy() == RunStrategy::Halted {
        "the run strategy of the VM is halted"
    } else if row.is_over(now) {
        row.time_is_over()
    } else {
        return Ok(());
    };
    Err(Problem::new(ProblemCode::Conflict, detail))
}

/// How long the guest may take to shut down. Without any time nobody asks it.
fn patience(row: &VmRow, options: &PowerOptions, now: UnixMillis) -> Millis {
    if options.force {
        return Millis(0);
    }
    let wanted = options.graceful.unwrap_or_else(|| graceful(row.spec()));
    row.patience(wanted, now)
}

fn power_op(vm: VmId, verb: PowerVerb, graceful: Millis, define: Option<Define>) -> VmOp {
    match verb {
        PowerVerb::Start => VmOp::Start { vm, define },
        PowerVerb::Stop => VmOp::Stop { vm, graceful },
        PowerVerb::Restart => VmOp::Restart {
            vm,
            graceful,
            define,
        },
        PowerVerb::Reset => VmOp::Reset { vm },
    }
}

/// Changes the record to what the verb wants. `next` is the definition to start with, if that is
/// another one.
fn plan_power(
    row: &mut VmRow,
    verb: PowerVerb,
    graceful: Millis,
    next: Option<Definition>,
    is_up: bool,
) -> Change {
    let vm = row.id;
    let is_down_for_it = match verb {
        PowerVerb::Start => !is_up,
        PowerVerb::Restart => true,
        PowerVerb::Stop | PowerVerb::Reset => false,
    };
    let (define, before) = row.start_with(next, is_down_for_it);
    let op = power_op(vm, verb, graceful, define);
    // Whatever ends the run from now on, it is not that nobody uses the VM.
    let idled = row.idled.take().filter(|run| row.last_run == Some(*run));
    row.desired_power = match verb {
        PowerVerb::Start | PowerVerb::Restart => DesiredPower::Running,
        PowerVerb::Stop => DesiredPower::Stopped,
        // Its guest did not shut down, and somebody wants to go on with it.
        PowerVerb::Reset if idled.is_some() => DesiredPower::Running,
        PowerVerb::Reset => row.desired_power,
    };
    Change {
        before,
        ..Change::from(op)
    }
}

#[async_trait]
impl VmService for Handle {
    fn destination(&self) -> Result<&dyn roost_service::moving::Destination, Problem> {
        Ok(self)
    }

    async fn incoming_in(&self, project: &roost_types::UniqueName) -> Result<u64, Problem> {
        let project = project.clone();
        let count = self
            .deps
            .store
            .read(move |tx| {
                let incoming = tx.list::<crate::moving::Incoming>()?;
                Ok(incoming
                    .iter()
                    .filter(|saved| saved.record.row.project == project)
                    .count() as u64)
            })
            .await?;
        Ok(count)
    }

    fn join_fleet(
        &self,
        tx: &mut Tx<'_>,
        projects: &mut ProjectsAfterJoin<'_>,
    ) -> Result<(), StoreError> {
        if !tx.list::<crate::moving::Incoming>()?.is_empty() {
            return Err(Problem::new(ProblemCode::Conflict, "a VM is moving to this node").into());
        }
        for Versioned { mut record, .. } in tx.list::<VmRow>()? {
            record.project = projects.of("VM", &record.name, &record.project);
            tx.put(&record, Expect::Any)?;
        }
        for Versioned { mut record, .. } in tx.list::<OperationRow>()? {
            record.project = projects.of_history(&record.project);
            tx.put(&record, Expect::Any)?;
        }
        Ok(())
    }

    async fn snapshots(&self, permit: &Permit) -> Result<roost_api::VmSnapshots, Problem> {
        self.0.snapshots(permit).await
    }

    async fn snapshot(
        &self,
        permit: &Permit,
        request: roost_api::SnapshotVm,
        seen: &str,
    ) -> Result<roost_api::Operation, Problem> {
        self.0.snapshot(permit, request.name, seen).await
    }

    fn source(&self) -> Result<&dyn roost_service::moving::depart::Source, Problem> {
        Ok(self)
    }

    async fn list(&self, _principal: &Principal) -> Result<Vec<Vm>, Problem> {
        let rows = self.rows().await?;
        let units = self.units().await?;
        let mut vms = Vec::with_capacity(rows.len());
        for row in rows {
            vms.push(self.view(row, &units).await?);
        }
        Ok(vms)
    }

    async fn target(&self, vm: &VmRef, project: &Name) -> Result<Target, Problem> {
        let row = self.find(vm, project).await?.ok_or_else(no_vm)?;
        let units = self.units().await?;
        let mut units = units.iter().filter(|unit| is_up(unit));
        let unit = units.find(|unit| unit.vm == row.id);
        Ok(row.target(self.deps.node.id, unit.and_then(|unit| unit.incarnation)))
    }

    async fn targets(&self) -> Result<BTreeMap<VmId, Target>, Problem> {
        let rows = self.rows().await?.into_iter().map(|stored| stored.record);
        let targets = rows.map(|row| (row.id, row.target(self.deps.node.id, None)));
        Ok(targets.collect())
    }

    async fn get(&self, permit: &Permit) -> Result<Vm, Problem> {
        permit.require(ops::VM_GET.spec.id)?;
        let row = self.row(permit.vm_id()?).await?;
        self.view(row, &self.units().await?).await
    }

    async fn put(
        &self,
        permit: &Permit,
        vm: PutVm,
        options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem> {
        permit.require(ops::VM_PUT.spec.id)?;
        let PutVm { labels, spec } = vm;
        let change = settings::put(&spec, &options);
        self.write(permit, Some(labels), change, options).await
    }

    async fn patch(
        &self,
        permit: &Permit,
        patch: PatchVm,
        options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem> {
        permit.require(ops::VM_PATCH.spec.id)?;
        let PatchVm {
            labels,
            spec,
            switch_backend,
        } = patch;
        if let Some(switch) = switch_backend {
            if labels.is_some() || spec.is_some() || options.release || options.adopt {
                return Err(Problem::new(
                    ProblemCode::Invalid,
                    "a backend switch cannot be combined with other changes",
                ));
            }
            return self.switch_backend(permit, switch, options).await;
        }
        let spec = spec.unwrap_or_else(|| serde_json::json!({}));
        self.write(permit, labels, SpecChange::Patch(&spec), options)
            .await
    }

    async fn delete(&self, permit: &Permit, options: DeleteOptions) -> Result<Operation, Problem> {
        self.0.delete(permit, options).await
    }

    async fn power(
        &self,
        permit: &Permit,
        verb: PowerVerb,
        options: PowerOptions,
    ) -> Result<Operation, Problem> {
        self.0.power(permit, verb, options, None).await
    }

    async fn set_paused(&self, permit: &Permit, paused: bool) -> Result<Operation, Problem> {
        self.0.user_pause(permit, paused).await
    }
    async fn unlock(&self, permit: &Permit) -> Result<Vm, Problem> {
        permit.require(ops::VM_UNLOCK.spec.id)?;
        let vm = permit.vm_id()?;
        let row = self.0.unlock(vm).await?;
        let node = self.0.clone();
        let write = self.deps.store.write(move |tx| node.saw_change(tx, vm));
        write.await?;
        self.view(row, &self.units().await?).await
    }

    async fn rename(&self, permit: &Permit, name: Name) -> Result<Vm, Problem> {
        permit.require(ops::VM_RENAME.spec.id)?;
        let row = self.0.rename(permit, name).await?;
        self.view(row, &self.units().await?).await
    }

    async fn clone_vm(
        &self,
        permit: &Permit,
        clone: CloneVm,
        seen: &str,
    ) -> Result<VmCreated, Problem> {
        permit.require(ops::VM_CLONE.spec.id)?;
        self.copy(permit, clone, seen).await
    }

    async fn back_up(&self, permit: &Permit, backup: BackupVm) -> Result<Operation, Problem> {
        self.0.back_up(permit, backup).await
    }

    async fn restore_over(
        &self,
        permit: &Permit,
        opens: &Permit,
        access: BackupAccess,
    ) -> Result<Operation, Problem> {
        self.0.restore_over(permit, opens, access).await
    }

    async fn restore_beside(
        &self,
        permit: &Permit,
        new: RestoreBackup,
    ) -> Result<VmCreated, Problem> {
        self.0.restore_beside(permit, new).await
    }

    async fn stream(&self, permit: &Permit, request: StreamRequest) -> Result<VmStream, Problem> {
        permit.require(request.op())?;
        self.open(permit.vm_id()?, request).await
    }

    fn guest_asks(&self, vm: VmId) -> InUse {
        self.opened(vm, VmUse::Grant)
    }

    async fn processes(&self, permit: &Permit) -> Result<roost_api::VmProcesses, Problem> {
        permit.require(ops::VM_PROCESSES.spec.id)?;
        let run = permit
            .target()
            .incarnation
            .ok_or_else(|| Problem::new(ProblemCode::Conflict, "the VM is not running"))?;
        self.0.processes(permit.vm_id()?, run).await
    }

    async fn log(&self, permit: &Permit, previous: bool) -> Result<VmLog, Problem> {
        permit.require(ops::VM_LOG.spec.id)?;
        self.0.log(permit.vm_id()?, previous).await
    }

    async fn grow_volume(&self, growth: Growth, dry_run: bool) -> Result<(), Problem> {
        self.0.grow_volume(growth, dry_run).await
    }

    async fn operations(&self, _principal: &Principal) -> Result<Vec<Operation>, Problem> {
        let rows = self.readable::<OperationRow>().await?.into_iter();
        Ok(rows.map(|row| row.record.operation).collect())
    }

    async fn operation_target(&self, operation: OperationId) -> Result<Target, Problem> {
        Ok(self.operation_row(operation).await?.target())
    }

    async fn operation(&self, permit: &Permit) -> Result<Operation, Problem> {
        permit.require(ops::OPERATION_GET.spec.id)?;
        let id = permit.operation_id()?;
        Ok(self.operation_row(id).await?.operation)
    }

    async fn events(
        &self,
        _principal: &Principal,
        query: EventQuery,
    ) -> Result<mpsc::Receiver<Event>, Problem> {
        self.follow(query).await
    }

    async fn records(&self) -> Result<Vec<Signed<VmRecord>>, Problem> {
        // Whoever asks for all of them may give up what the missing one needs.
        let rows = self.deps.store.read(|tx| tx.list::<VmRow>()).await?;
        rows.iter().map(|row| self.signed(&row.record)).collect()
    }

    async fn held(&self, permit: &Permit, request: LocateRequest) -> Result<LocateReply, Problem> {
        permit.require(ops::NODERPC_LOCATE.spec.id)?;
        let row = self.find(&request.vm, &request.project).await?;
        let record = row.map(|row| self.signed(&row)).transpose()?;
        Ok(LocateReply {
            records: record.into_iter().collect(),
        })
    }
}

impl Node {
    async fn find(&self, vm: &VmRef, project: &Name) -> Result<Option<VmRow>, Problem> {
        let name = match vm {
            VmRef::Name(name) => name,
            VmRef::Id(id) => {
                let key = id.to_string();
                let row = self.deps.store.read(move |tx| tx.get::<VmRow>(&key));
                return Ok(row.await?.map(|row| row.record));
            }
        };
        let rows = self.rows().await?.into_iter().map(|row| row.record);
        let roster = self.deps.late.fleet()?.roster();
        let is_meant =
            |row: &VmRow| row.name == *name && roster.policy().is_in(&row.project, project);
        let mut meant = rows.filter(is_meant);
        let (vm, another) = (meant.next(), meant.next());
        if another.is_some() {
            let detail = format!("there are two VMs {name}, of earlier projects {project}");
            return Err(Problem::new(ProblemCode::Conflict, detail).with_hint("name it by its id"));
        }
        Ok(vm)
    }
}
