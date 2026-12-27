use std::{collections::BTreeSet, sync::Arc, time::Duration};

use roost_api::{
    Condition, EventAction, Kind, LockInfo, OpKind, OpState, Operation, Problem, ProblemCode, Step,
};
use roost_fleet_core::{Capacity, ImageFacts};
use roost_ops::{Effect, OwnVolume, Saga, SagaIn, StepRecord, StepState, VmOp, VmSaga};
use roost_privd_proto::{ActiveState, CoreRequest, HostRequest, UnitState, UnitVerb};
use roost_service::{ImageSource, KeptVolume, failpoint};
use roost_spec::{DiskSource, ImageRef, mint_with_cards};
use roost_store::{Expect, NewEvent, Record, StoreError, Tx, Version, Versioned};
use roost_types::{Millis, OperationId, UnixMillis, VmId, VolumeId};
use roost_vmm_proto::VmmCommand;
use tokio::{sync::OwnedMutexGuard, task::JoinHandle};

use crate::{
    Node, internal,
    platform::is_up,
    records::{Before, Definition, DiskRow, Made, OperationRow, Ran, Tombstone, VmRow, holding_of},
};

/// How long an operation may take to notice that another one takes its place.
const NOTICE: Duration = Duration::from_secs(10);
const LOOK_AGAIN: Duration = Duration::from_millis(50);

/// Finished operations are for people who ask how something went, not a history.
const KEPT_OPERATIONS: usize = 500;

/// How long a start waits to hear why the run before it ended. The start is worth more.
const START_WAITS: Millis = Millis(60_000);
const POLL: Duration = Duration::from_millis(100);

pub fn no_vm() -> Problem {
    Problem::new(ProblemCode::NotFound, "there is no such VM")
}

pub fn event(row: &VmRow, at: UnixMillis, action: EventAction, message: &str) -> NewEvent {
    NewEvent {
        at,
        kind: Kind::Vm,
        action,
        id: row.id.to_string(),
        name: Some(row.name.clone()),
        project: Some(row.project.clone()),
        message: message.to_owned(),
    }
}

pub fn locked(lock: &LockInfo, now: UnixMillis) -> Problem {
    let LockInfo {
        operation, reason, ..
    } = lock;
    if reason == crate::depart::REASON {
        return Problem::new(
            ProblemCode::Locked,
            format!("move {operation} holds this VM"),
        )
        .with_hint("repeat the move to resume it, or add --cancel before ownership changes");
    }
    let since = now.0.saturating_sub(lock.since.0) / 1_000;
    let mut detail = format!(
        "a {reason} of the VM has been running for {since} s; `roost op wait {operation}` waits \
         for it"
    );
    let stops = [OpKind::Stop, OpKind::Restart, OpKind::Delete].map(OpKind::key);
    if stops.contains(&reason.as_str()) {
        detail += "; `roost vm stop --force` ends a wait for the guest";
    }
    Problem::new(ProblemCode::Locked, detail)
}

/// What somebody wants of an operation that waits for a guest to shut down.
#[derive(Clone, Debug)]
pub enum Hurry {
    /// The guest has only this long from now on.
    Sooner(Millis),
    /// Another operation wants the VM down as well, and something else after that.
    GiveWay(OpKind),
}

/// What became of a request to take a VM down that met another operation.
pub enum Met {
    /// This one does it already.
    Does(Box<Operation>),
    /// A new operation has to do it. Nothing but the end of one that gave way has changed the VM
    /// since the request looked at it, if it is still at this version.
    Nobody(Version),
}

/// The versions of a VM before and after an operation ended.
#[derive(Clone, Copy)]
pub struct Ended {
    before: Version,
    after: Version,
}

/// An operation must not give way to somebody who has stopped waiting for it.
struct AsksForWay<'a> {
    node: &'a Node,
    operation: OperationId,
}

impl Drop for AsksForWay<'_> {
    fn drop(&mut self) {
        let mut state = self.node.state();
        state.asked.remove(&self.operation);
        if let Some(Hurry::GiveWay(_)) = state.hurries.get(&self.operation) {
            state.hurries.remove(&self.operation);
        }
    }
}

/// An operation, and what it replaces.
pub struct Change {
    pub op: VmOp,
    pub before: Option<Before>,
    /// Disks that become volumes of their own at the same moment.
    pub kept: Vec<KeptVolume>,
}

impl From<VmOp> for Change {
    fn from(op: VmOp) -> Self {
        Self {
            op,
            before: None,
            kept: Vec::new(),
        }
    }
}

/// The sole right to drive an operation. Whoever drops it before the end leaves the operation to the
/// next look at the VMs.
pub struct Claim {
    node: Arc<Node>,
    operation: OperationId,
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut state = self.node.state();
        state.running.remove(&self.operation);
        state.hurries.remove(&self.operation);
    }
}

pub struct Begun {
    pub operation: Operation,
    /// Ends with the operation.
    pub done: JoinHandle<()>,
}

impl Node {
    pub async fn row(&self, vm: VmId) -> Result<Versioned<VmRow>, Problem> {
        let key = vm.to_string();
        let row = self.deps.store.read(move |tx| tx.get::<VmRow>(&key));
        row.await?.ok_or_else(no_vm)
    }

    /// Every VM whose record can be read. The others are for somebody to repair, and a request that
    /// names one says so.
    pub async fn rows(&self) -> Result<Vec<Versioned<VmRow>>, Problem> {
        self.readable().await
    }

    pub async fn readable<R: Record>(&self) -> Result<Vec<Versioned<R>>, Problem> {
        let read = self.deps.store.read(|tx| tx.list_readable::<R>());
        let (records, damaged) = read.await?;
        for error in damaged {
            let error = error.to_string();
            // Somebody reads them every few seconds.
            if self.state().damaged.insert(error.clone()) {
                tracing::error!(%error, "leaving out a damaged record");
            }
        }
        Ok(records)
    }

    /// `None` if somebody drives the operation already.
    pub fn claim(self: &Arc<Self>, operation: OperationId) -> Option<Claim> {
        let is_new = self.state().running.insert(operation);
        is_new.then(|| Claim {
            node: self.clone(),
            operation,
        })
    }

    /// An operation that has not begun, and the lock that keeps others away from the VM until it
    /// ends.
    pub fn operation(
        self: &Arc<Self>,
        row: &mut VmRow,
        change: Change,
    ) -> Result<(OperationRow, Claim), Problem> {
        let id = OperationId::new(self.deps.clock.now(), rand::random());
        let claim = self.claim(id);
        let claim = claim.ok_or_else(|| internal("the id of an operation is taken"))?;
        Ok((OperationRow::new(id, self.deps.node.id, row, change), claim))
    }

    /// Changes the record of a VM and starts an operation on it, unless another one is running.
    /// `change` may take from the ledger: if nothing comes of it, the VM holds what it held before.
    pub async fn begin(
        self: &Arc<Self>,
        vm: VmId,
        if_match: Option<Version>,
        change: impl FnOnce(&mut VmRow) -> Result<Change, Problem> + Send + 'static,
    ) -> Result<Begun, Problem> {
        let node = self.clone();
        let begun = self.deps.store.write(move |tx| {
            let stored = tx.get::<VmRow>(&vm.to_string())?.ok_or_else(no_vm)?;
            if if_match.is_some_and(|expected| expected != stored.version) {
                return Err(StoreError::Stale);
            }
            let mut row = stored.record;
            if let Some(lock) = &row.lock {
                return Err(locked(lock, node.deps.clock.now()).into());
            }
            if roost_service::moving::pending_release(tx, vm)?.is_some() {
                return Err(Problem::new(
                    ProblemCode::Locked,
                    "the host must finish releasing a move",
                )
                .into());
            }
            if roost_service::moving::current(tx, vm)?.is_some() {
                let roster = node.deps.late.fleet()?.roster();
                roost_service::moving::Moves {
                    node: &node.deps.node,
                    roster: &roster,
                }
                .may_start(tx, &row.signed)?;
            }
            let name = row.name.clone();
            let change = change(&mut row)?;
            if matches!(
                change.op,
                VmOp::Stop { .. } | VmOp::Delete { .. } | VmOp::SnapshotDelete { .. }
            ) {
                tx.use_reserve();
            }
            node.take_name(tx, &name, &row)?;
            node.keep_volumes(tx, &change.kept)?;
            let (operation, claim) = node.operation(&mut row, change)?;
            tx.put(&row, Expect::Version(stored.version))?;
            tx.put(&operation, Expect::Absent)?;
            Ok((operation, claim))
        });
        match begun.await {
            Ok((row, claim)) => Ok(Begun {
                operation: row.operation.clone(),
                done: self.clone().run(row, claim),
            }),
            Err(error) => {
                self.hold_as_recorded(vm).await;
                Err(error.into())
            }
        }
    }

    pub fn keep_volumes(&self, tx: &mut Tx<'_>, kept: &[KeptVolume]) -> Result<(), StoreError> {
        for volume in kept {
            self.deps.late.storage()?.keep_volume(tx, volume.clone())?;
        }
        Ok(())
    }

    /// Whoever writes a record tells the ledger before anybody can read the record. Otherwise a
    /// later change of the VM could be undone there.
    pub async fn hold_as_recorded(self: &Arc<Self>, vm: VmId) {
        let node = self.clone();
        let held = self.deps.store.write(move |tx| {
            if let Some(stored) = tx.get::<VmRow>(&vm.to_string())? {
                node.hold_as_in(tx, &stored.record);
            }
            Ok(())
        });
        if let Err(error) = held.await {
            tracing::warn!(%vm, %error, "cannot give back what a VM did not get");
        }
    }

    /// Tells the ledger what a VM has by its record.
    pub fn hold_as_in(&self, tx: &Tx<'_>, row: &VmRow) {
        let holding = holding_of(tx, row);
        self.state().ledger.adopt(row.id, holding);
    }

    /// Goes on without the caller. After a crash, the next roostd continues from the journal.
    pub fn run(self: Arc<Self>, row: OperationRow, claim: Claim) -> JoinHandle<()> {
        let id = row.operation.id;
        tokio::spawn(async move {
            let driven = self.drive(row).await;
            drop(claim);
            match driven {
                Ok(()) => self.changed.notify_one(),
                // The next look at the VM tries again, and an unlock gives it up.
                Err(problem) => {
                    tracing::error!(operation = %id, %problem, "cannot continue an operation");
                }
            }
        })
    }

    /// Continues an operation that nobody drives: roostd ended in the middle of it, or could not
    /// write down how it went.
    pub async fn pick_up(self: &Arc<Self>, id: OperationId) -> Result<(), Problem> {
        let Some(claim) = self.claim(id) else {
            return Ok(());
        };
        let row = self.operation_row(id).await?;
        if row.operation.state == OpState::Running {
            self.clone().run(row, claim);
        }
        Ok(())
    }

    // A host can have queued an independent start. The same durable host fence
    // used during moves spans every copy, including gaps between disks and restarts.
    async fn snapshot_fence(&self, row: &OperationRow, acquire: bool) -> Result<(), Problem> {
        if matches!(
            row.op,
            VmOp::SnapshotCreate { .. } | VmOp::SnapshotRestore { .. }
        ) {
            let vm = row.op.vm();
            let operation = row.operation.id;
            let request = if acquire {
                CoreRequest::BlockMove { vm, operation }
            } else {
                CoreRequest::ReleaseMove { vm, operation }
            };
            self.deps
                .host
                .call(request.into())
                .await
                .map_err(roost_ops::host_problem)?;
        }
        Ok(())
    }

    async fn drive(self: &Arc<Self>, row: OperationRow) -> Result<(), Problem> {
        let (id, vm, kind) = (row.operation.id, row.op.vm(), row.op.kind());
        if let Err(error) = self.snapshot_fence(&row, true).await {
            if !row.journal.is_empty() {
                return Err(error);
            }
            self.snapshot_fence(&row, false).await?;
            return self.finish(id, None, Err(error)).await;
        }
        let mut turn = self.turn_to_read(&row).await?;
        let is_new = row.makes_vm() && row.op.source().is_none();
        if !is_new {
            let settled = self.settle_before(&row).await;
            warn_of_unknown_stop(row.op.source().unwrap_or(vm), settled);
        }
        if let VmOp::Delete { volumes, .. } = &row.op
            && let Err(problem) = self.keep_disks(vm, volumes).await
        {
            return self.finish(id, None, Err(problem)).await;
        }
        // The operation may have stopped the VM before a crash, and not said why yet.
        let mut was_stopped = row.has_stopped();
        let mut has_started = row.reached("start", &StepState::Intent);
        let mut saga = VmSaga::resume(&row.op, &row.journal);
        let now = || self.deps.clock.monotonic();
        let mut effect = saga.step(now(), SagaIn::Begin).into_iter().next();
        loop {
            let next = effect.ok_or_else(|| internal("an operation waits for nothing"))?;
            let input = match next {
                Effect::Host(request) => {
                    if is_start(&request) {
                        // A new VM has no run that the host could forget.
                        if has_started || !row.makes_vm() {
                            let settled = self.settle_before_start(vm, was_stopped).await;
                            warn_of_unknown_stop(vm, settled);
                        }
                        has_started = true;
                    }
                    if is_stop(&request) {
                        self.will_stop(vm).await;
                    }
                    let switching = match &request {
                        HostRequest::Core(CoreRequest::Apply { .. })
                            if matches!(
                                row.op,
                                VmOp::SnapshotRestore { .. } | VmOp::Restore { exists: true, .. }
                            ) =>
                        {
                            row.before.as_ref()
                        }
                        HostRequest::Core(CoreRequest::Apply { launch, .. })
                            if matches!(row.op, VmOp::Reconfigure { .. }) =>
                        {
                            row.before.as_ref().filter(|before| {
                                before
                                    .definition
                                    .abi
                                    .as_ref()
                                    .is_some_and(|pin| pin.backend != launch.backend)
                            })
                        }
                        _ => None,
                    };
                    let outcome = self.deps.host.call(request).await;
                    if let (Err(error), Some(before)) = (&outcome, switching)
                        && self.launch_on_host(vm).await? != Some(before.definition.launch)
                    {
                        // The host can fail after publishing the generation. Replay Apply
                        // until confirmed, since rollback could unlink its live EFI store.
                        return Err(roost_ops::host_problem(error.clone()));
                    }
                    SagaIn::Host(outcome)
                }
                Effect::Journal(record) => {
                    self.journal(id, &record).await?;
                    if (record.step.as_str(), &record.state) == ("stop", &StepState::Done) {
                        was_stopped = true;
                        let settled = self.settle_stop(vm, true).await;
                        warn_of_unknown_stop(vm, settled);
                    }
                    if record.step == VmOp::READ && record.state != StepState::Intent {
                        drop(turn.take());
                    }
                    reached(kind, &record).await;
                    SagaIn::Journaled
                }
                Effect::Render(facts) => {
                    let result = self.render(&row, facts).await;
                    if let Err(problem) = &result
                        && matches!(
                            row.op,
                            VmOp::Reconfigure { .. }
                                | VmOp::SnapshotRestore { .. }
                                | VmOp::Restore { exists: true, .. }
                        )
                        && row.reached("apply", &StepState::Intent)
                        && let Some(before) = &row.before
                        && self.launch_on_host(vm).await? != Some(before.definition.launch)
                    {
                        // A resumed Apply may already have published the new launch.
                        return Err(problem.clone());
                    }
                    SagaIn::Rendered(result)
                }
                Effect::EnsureImage(image) => SagaIn::Image(self.ensure_image(vm, &image).await),
                Effect::Wait(time) => {
                    tokio::time::sleep(Duration::from_millis(time.0)).await;
                    let hurry = self.state().hurries.remove(&id);
                    match hurry.filter(|_| saga.is_stopping()) {
                        Some(Hurry::GiveWay(to)) => {
                            let detail = format!("a {to} took its place while the VM stopped");
                            let problem = Problem::new(ProblemCode::Conflict, detail);
                            let started = has_started.then_some(vm);
                            // Nothing went wrong with the VM, so its next restart need not wait.
                            return self.end(id, started, Err(problem)).await.map(drop);
                        }
                        Some(Hurry::Sooner(graceful)) => {
                            if let Some(sooner) = saga.hurry(now(), graceful) {
                                effect = Some(sooner);
                                continue;
                            }
                        }
                        None => {}
                    }
                    SagaIn::Tick
                }
                Effect::Vmm(VmmCommand::SetPaused {
                    incarnation,
                    paused,
                }) => SagaIn::VmmReply(self.change_pause(vm, incarnation, paused).await),
                Effect::Vmm(command) => SagaIn::VmmReply(self.command(vm, command).await),
                Effect::Errand(errand) => {
                    let result = self.errand(&row, errand).await;
                    if let Err(problem) = &result
                        && self.deps.late.is_leaving()
                    {
                        // Nothing went wrong but that roostd ends. The next one goes on.
                        return Err(problem.clone());
                    }
                    SagaIn::Errand(result)
                }
                Effect::Finish(result) => {
                    self.snapshot_fence(&row, false).await?;
                    let started = has_started.then_some(vm);
                    if let VmOp::Restore { door, .. } = &row.op {
                        self.deps.late.backups()?.forget_key(door);
                    }
                    return self.finish(id, started, result).await;
                }
            };
            effect = saga.step(now(), input).into_iter().next();
        }
    }

    /// The disks of one VM are read for a backup at a time, which can take hours. The next VM runs
    /// until it is its turn. After a crash nobody waits, because a VM may be down already.
    async fn turn_to_read(
        &self,
        row: &OperationRow,
    ) -> Result<Option<OwnedMutexGuard<()>>, Problem> {
        if row.op.kind() != OpKind::Backup || !row.journal.is_empty() {
            return Ok(None);
        }
        let turn = self.reading.clone().lock_owned().await;
        if self.deps.late.is_leaving() {
            return Err(Problem::new(ProblemCode::Unavailable, "roostd is ending"));
        }
        Ok(Some(turn))
    }

    /// Remembers which run is about to end because roostd wants it to.
    async fn will_stop(&self, vm: VmId) {
        let run = self.unit(vm).await.ok().flatten();
        if let Some(run) = run.and_then(|unit| unit.incarnation) {
            self.state().watches.entry(vm).or_default().stopping = Some(run);
        }
    }

    /// Notes why the VM that an operation finds down has ended. Nobody else notes it as long as the
    /// VM is locked.
    async fn settle_before(self: &Arc<Self>, row: &OperationRow) -> Result<(), Problem> {
        let vm = row.op.source().unwrap_or(row.op.vm());
        if self.unit(vm).await?.is_some() {
            return Ok(());
        }
        self.settle_stop(vm, row.has_stopped()).await
    }

    /// Notes why the last run ended while the host still knows it: the start replaces all of that.
    /// The run may have ended since the operation began, and its unit may still be busy with that.
    async fn settle_before_start(
        self: &Arc<Self>,
        vm: VmId,
        requested: bool,
    ) -> Result<(), Problem> {
        let since = self.deps.clock.monotonic();
        loop {
            let settled = match self.unit(vm).await {
                Ok(Some(unit)) if unit.vmm != ActiveState::Deactivating => return Ok(()),
                Ok(Some(_)) => Err(internal("the unit of the VM does not go down")),
                Ok(None) => self.settle_stop(vm, requested).await,
                Err(problem) => Err(problem),
            };
            // roost-privd may be restarting.
            let is_late = self.deps.clock.monotonic() > since.saturating_add(START_WAITS);
            if settled.is_ok() || is_late {
                return settled;
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// What becomes of a request to take a VM down while another operation waits for its guest.
    /// Whoever leaves the guest less time gets their way if they chose it themselves: the VM's usual
    /// time is no reason to cut off a guest that somebody gave longer. The request is refused later if
    /// the VM is still locked.
    pub async fn meet(
        self: &Arc<Self>,
        seen: &Versioned<VmRow>,
        wanted: &VmOp,
        chosen: bool,
    ) -> Result<Met, Problem> {
        let nobody = Met::Nobody(seen.version);
        let (Some(lock), Some(graceful)) = (&seen.record.lock, wanted.graceful()) else {
            return Ok(nobody);
        };
        if lock.reason == crate::depart::REASON {
            return Err(locked(lock, self.deps.clock.now()));
        }
        let id = lock.operation;
        let running = self.operation_row(id).await?;
        let Some(gives_up_at) = running.waits_for_guest() else {
            return Ok(nobody);
        };
        let is_sooner = chosen && self.deps.clock.now().after(graceful) < gives_up_at;
        let does_it = match (wanted, &running.op) {
            (VmOp::Stop { .. }, VmOp::Stop { .. })
            | (VmOp::Restart { .. }, VmOp::Restart { .. }) => true,
            (VmOp::Delete { volumes, .. }, VmOp::Delete { volumes: same, .. }) => volumes == same,
            // The VM is down for a moment at least.
            (VmOp::Stop { .. }, VmOp::Delete { .. }) => is_sooner,
            _ => false,
        };
        if does_it {
            if is_sooner {
                if graceful != Millis(0)
                    && let Some(unit) = self.unit(seen.record.id).await?
                {
                    self.check_graceful(&unit, &seen.record.definition, graceful)?;
                }
                self.hurry(id, graceful).await?;
            }
            let operation = self.operation_row(id).await?.operation;
            return Ok(Met::Does(Box::new(operation)));
        }
        // What a deletion began cannot be taken back.
        if is_sooner
            && running.op.kind() != OpKind::Delete
            && self.can_ask(&seen.record, graceful).await?
            && let Some(ended) = self.take_over(id, wanted.kind()).await?
            && ended.before == seen.version
        {
            return Ok(Met::Nobody(ended.after));
        }
        Ok(nobody)
    }

    /// If not, the request will be refused, and nothing may give way to it.
    async fn can_ask(&self, row: &VmRow, graceful: Millis) -> Result<bool, Problem> {
        let unit = self.unit(row.id).await?;
        Ok(unit.is_none_or(|unit| {
            self.check_graceful(&unit, &row.definition, graceful)
                .is_ok()
        }))
    }

    async fn hurry(&self, id: OperationId, graceful: Millis) -> Result<(), Problem> {
        let now = self.deps.clock.now();
        let write = move |tx: &mut Tx<'_>| {
            change(tx, id, |row| {
                row.op.set_graceful(graceful);
                let steps = row.operation.steps.iter_mut();
                for step in steps.filter(|step| step.gives_up_at.is_some()) {
                    step.gives_up_at = Some(now.after(graceful));
                }
            })
        };
        self.deps.store.write(write).await?;
        self.state().hurries.insert(id, Hurry::Sooner(graceful));
        Ok(())
    }

    /// Returns once the operation has ended, or does something else than to wait.
    async fn take_over(&self, id: OperationId, by: OpKind) -> Result<Option<Ended>, Problem> {
        {
            let mut state = self.state();
            state.asked.insert(id, None);
            state.hurries.insert(id, Hurry::GiveWay(by));
        }
        let _asks = AsksForWay {
            node: self,
            operation: id,
        };
        let gone = async {
            while self.operation_row(id).await?.waits_for_guest().is_some() {
                tokio::time::sleep(LOOK_AGAIN).await;
            }
            Ok::<_, Problem>(())
        };
        // Whatever is wrong, a lock that is still there says more.
        tokio::time::timeout(NOTICE, gone).await.unwrap_or(Ok(()))?;
        Ok(self.state().asked.get(&id).copied().flatten())
    }

    /// Makes volumes out of the disks that a deletion keeps, before it stops the VM.
    async fn keep_disks(&self, vm: VmId, volumes: &[OwnVolume]) -> Result<(), Problem> {
        let row = match self.row(vm).await {
            Ok(stored) => stored.record,
            // The deletion got that far before a crash.
            Err(problem) if problem.code == ProblemCode::NotFound => return Ok(()),
            Err(problem) => return Err(problem),
        };
        let kept: BTreeSet<_> = (volumes.iter())
            .filter(|volume| volume.keep)
            .map(|volume| volume.id)
            .collect();
        let ran = row.has_run();
        let becomes_volume =
            |disk: &DiskRow| disk.made != Made::Attached && kept.contains(&disk.volume);
        let disks = row.definition.disks.iter();
        for (name, _) in disks.filter(|(_, disk)| becomes_volume(disk)) {
            let volume = row.as_volume(name).ok_or_else(|| {
                let detail = format!("the disk {name} was never made, so it cannot be kept");
                Problem::new(ProblemCode::Conflict, detail)
            })?;
            self.hand_over(vm, volume).await?;
        }
        if let Some(ran) = &ran
            && let Some(system) = ran.system.filter(|system| kept.contains(system))
        {
            self.remember(system, ran, true).await?;
        }
        Ok(())
    }

    /// Lets the next VM that boots from the volume have the network cards that the system on it knows.
    pub async fn remember(
        &self,
        volume: VolumeId,
        ran: &Ran,
        for_deletion: bool,
    ) -> Result<(), Problem> {
        let (storage, identity) = (self.deps.late.storage()?, ran.identity.clone());
        if !ran.knows_cards && storage.remembered(volume).await?.is_some() {
            return Ok(());
        }
        let written = self.deps.store.write(move |tx| {
            if for_deletion {
                tx.use_reserve();
            }
            storage.remember(tx, volume, identity)
        });
        Ok(written.await?)
    }

    /// Gives the VM the network cards that its system knows from another one. `row` is the VM as it
    /// was, if there was one.
    pub async fn keep_cards(
        &self,
        row: Option<&VmRow>,
        new: &mut Definition,
    ) -> Result<(), Problem> {
        let Some(system) = new.system() else {
            return Ok(());
        };
        let has_cards = row.is_some_and(|row| !row.definition.identity.macs.is_empty());
        let before = row.and_then(|row| row.definition.system());
        let ran = row.and_then(VmRow::has_run);
        // Nobody else remembers what the system on a disk of its own knows, and the VM may boot from
        // that again. One that the VM had lost comes back as a volume, which remembers it.
        let stayed = |own: &VolumeId| {
            new.has_volume(own) && row.is_some_and(|row| row.definition.has_volume(own))
        };
        let own = (ran.iter().flat_map(|ran| &ran.own_systems))
            .filter(|(own, _)| stayed(own))
            .max_by_key(|(own, _)| **own == system.volume);
        let former = if system.made != Made::Attached || own.is_some() {
            own.filter(|_| !has_cards).map(|(_, known)| known.clone())
        } else {
            let is_stranger = (ran.as_ref())
                .is_some_and(|ran| ran.system == Some(system.volume) && !ran.knows_cards);
            let is_same = before.is_some_and(|before| before.volume == system.volume);
            if has_cards && is_same && !is_stranger {
                return Ok(());
            }
            self.deps.late.storage()?.remembered(system.volume).await?
        };
        if let Some(former) = former {
            new.identity = mint_with_cards(&former, &new.identity, &new.spec, &mut rand::rng());
        }
        Ok(())
    }

    /// From now on no deletion may remove the disk, however this one ends.
    async fn hand_over(&self, vm: VmId, volume: KeptVolume) -> Result<(), Problem> {
        let storage = self.deps.late.storage()?;
        let write = self.deps.store.write(move |tx| {
            tx.use_reserve();
            let stored = tx.get::<VmRow>(&vm.to_string())?.ok_or(StoreError::Stale)?;
            let mut row = stored.record;
            row.definition.hand_over(&[volume.id]);
            storage.keep_volume(tx, volume)?;
            tx.put(&row, Expect::Version(stored.version))
        });
        write.await?;
        Ok(())
    }

    /// Gets an image, if necessary from the node that asked for the VM.
    async fn ensure_image(&self, vm: VmId, image: &ImageRef) -> Result<ImageFacts, Problem> {
        let row = self.row(vm).await?.record;
        let pin = row.definition.pin(image).ok_or_else(|| {
            let detail = format!("the request does not say which content {image} stands for");
            Problem::new(ProblemCode::PinMismatch, detail)
        })?;
        let source = row
            .entry_node()
            .filter(|node| *node != self.deps.node.id)
            .map(ImageSource::Node);
        // Each pool has images of its own.
        let pools: BTreeSet<_> = (row.spec().disks.values())
            .filter(|disk| disk.source == DiskSource::Image(image.clone()))
            .map(|disk| &disk.storage)
            .collect();
        let storage = self.deps.late.storage()?;
        let mut found = None;
        for pool in pools {
            let facts = storage.ensure_image(image, pin, pool, source.as_slice());
            found = Some(facts.await?);
        }
        let facts = found.ok_or_else(|| internal("no disk needs the image"))?;
        if facts.digest != pin {
            let detail = format!("{image} is not the image that the request was made for");
            return Err(Problem::new(ProblemCode::PinMismatch, detail));
        }
        Ok(facts)
    }

    async fn journal(&self, id: OperationId, record: &StepRecord) -> Result<(), Problem> {
        let (now, record) = (self.deps.clock.now(), record.clone());
        let write = move |tx: &mut Tx<'_>| {
            change(tx, id, |row| {
                let graceful = row.op.graceful().filter(|_| record.step == "stop");
                let steps = &mut row.operation.steps;
                match &record.state {
                    StepState::Intent => {
                        steps.retain(|step| step.name != record.step);
                        steps.push(Step {
                            name: record.step.clone(),
                            state: OpState::Running,
                            started_at: now,
                            finished_at: None,
                            gives_up_at: graceful.map(|graceful| now.after(graceful)),
                            progress: None,
                        });
                    }
                    StepState::Done | StepState::Failed(_) => {
                        let step = steps.iter_mut().find(|step| step.name == record.step);
                        if let Some(step) = step {
                            step.finished_at = Some(now);
                            step.state = match record.state {
                                StepState::Done => OpState::Succeeded,
                                _ => OpState::Failed,
                            };
                        }
                    }
                    StepState::RolledBack => {}
                }
                row.journal.push(record);
            })
        };
        Ok(self.deps.store.write(write).await.map(|_| ())?)
    }

    /// `started` is the VM if the operation may have started it.
    async fn finish(
        self: &Arc<Self>,
        id: OperationId,
        started: Option<VmId>,
        result: Result<(), Problem>,
    ) -> Result<(), Problem> {
        let failed = result.is_err();
        if let Some((vm, kind)) = self.end(id, started, result).await? {
            let now = self.deps.clock.monotonic();
            let mut state = self.state();
            let watch = state.watches.entry(vm).or_default();
            watch.operation_ended(kind, failed, now);
        }
        Ok(())
    }

    /// Writes down how an operation ended. Returns what it did to which VM, if that still exists.
    async fn end(
        self: &Arc<Self>,
        id: OperationId,
        started: Option<VmId>,
        result: Result<(), Problem>,
    ) -> Result<Option<(VmId, OpKind)>, Problem> {
        // Written together with the end, so that the version of the VM then stays what it is.
        let units = self.units().await.ok();
        let is_down =
            |vm: &VmId| (units.iter().flatten()).all(|unit| unit.vm != *vm || !is_up(unit));
        if let Some(vm) = started.filter(|vm| units.is_some() && is_down(vm)) {
            // Nobody else knows yet that there was another run.
            warn_of_unknown_stop(vm, self.settle_stop(vm, false).await);
        }
        let node = self.clone();
        let written = self.deps.store.write(move |tx| {
            let units = units.as_deref();
            node.write_end(tx, id, result, units)
        });
        let Some((vm, kind, gone)) = written.await? else {
            return Ok(None);
        };
        if gone {
            let mut state = self.state();
            state.watches.remove(&vm);
            state.links.remove(&vm);
        }
        Ok((!gone).then_some((vm, kind)))
    }

    /// Returns the VM, what was done to it, and whether it is gone now.
    fn write_end(
        &self,
        tx: &mut Tx<'_>,
        id: OperationId,
        result: Result<(), Problem>,
        units: Option<&[UnitState]>,
    ) -> Result<Option<(VmId, OpKind, bool)>, StoreError> {
        let now = self.deps.clock.now();
        let problem = result.err();
        let done = change(tx, id, |row| row.end(now, problem.clone()))?;
        forget_old_operations(tx)?;
        if let Some(source) = done.op.source() {
            unlock(tx, source, id)?;
        }
        let (vm, kind) = (done.op.vm(), done.op.kind());
        let Some(stored) = tx.get::<VmRow>(&vm.to_string())? else {
            return Ok(None);
        };
        let mut row = stored.record;
        let message = match &problem {
            None => format!("{kind} succeeded"),
            Some(problem) => format!("{kind} failed: {}", problem.detail),
        };
        for volume in done.let_go() {
            self.deps.late.storage()?.let_go(tx, volume)?;
        }
        let gone = done.leaves_no_vm();
        if gone {
            bury(tx, &row, stored.version, now)?;
            tx.append_event(event(&row, now, EventAction::Deleted, &message))?;
            self.state().ledger.release(&vm);
        } else {
            row.settle(&done);
            for (volume, size) in row.definition.attached() {
                self.deps.late.storage()?.has_grown(tx, volume, size)?;
            }
            self.claim_again(&mut row);
            if let Some(units) = units {
                row.follow(units.iter().find(|unit| unit.vm == vm && is_up(unit)));
            }
            row.lock = None;
            row.failure = problem.map(|problem| failure(kind, &problem, now));
            let after = tx.put(&row, Expect::Version(stored.version))?;
            tx.append_event(event(&row, now, EventAction::Status, &message))?;
            self.hold_as_in(tx, &row);
            if let Some(asked) = self.state().asked.get_mut(&id) {
                let before = stored.version;
                *asked = Some(Ended { before, after });
            }
        }
        Ok(Some((vm, kind, gone)))
    }

    /// The definition that a failed change put back may need more than the new one, which is all that
    /// was reserved. Others may have the rest by now.
    fn claim_again(&self, row: &mut VmRow) {
        let needs = row.capacity();
        let ledger = &mut self.state().ledger;
        let held = ledger.holding(&row.id).map(|holding| holding.capacity);
        let is_more = |held: Capacity| needs.vcpus > held.vcpus || needs.memory > held.memory;
        if held.is_some_and(is_more) {
            row.must_claim = true;
            // Without the ports, because the host still has the launch file with the former ones.
            let _ = self.resize(ledger, row, None);
        }
    }

    /// Gives up an operation that nothing drives any more.
    pub async fn unlock(self: &Arc<Self>, vm: VmId) -> Result<Versioned<VmRow>, Problem> {
        let stored = self.row(vm).await?;
        let Some(lock) = &stored.record.lock else {
            return Ok(stored);
        };
        if lock.reason == crate::depart::REASON {
            return Err(locked(lock, self.deps.clock.now()));
        }
        let _claim = self
            .claim(lock.operation)
            .ok_or_else(|| locked(lock, self.deps.clock.now()))?;
        // It may have ended just now.
        let operation = self.operation_row(lock.operation).await?;
        if operation.operation.state == OpState::Running {
            self.snapshot_fence(&operation, false).await?;
            let given_up = Problem::new(ProblemCode::Conflict, "somebody released the lock");
            self.finish(lock.operation, None, Err(given_up)).await?;
        }
        self.row(vm).await
    }

    /// Tells the grants that the VMs counted against that these are gone. Repeated until it works,
    /// because a grant would lose capacity for good.
    pub async fn release_grants(&self) -> Result<(), Problem> {
        let buried = self.readable::<Tombstone>().await?;
        let buried = buried.into_iter().map(|stored| stored.record);
        let mut result = Ok(());
        for tombstone in buried.filter(|tombstone| !tombstone.released) {
            // The home of another grant may answer.
            let released = self.release_grant(tombstone).await;
            result = result.and(released);
        }
        result
    }

    async fn release_grant(&self, tombstone: Tombstone) -> Result<(), Problem> {
        self.deps.late.workload()?.release(tombstone.vm).await?;
        let released = Tombstone {
            released: true,
            ..tombstone
        };
        let write = move |tx: &mut Tx<'_>| tx.put(&released, Expect::Any);
        self.deps.store.write(write).await?;
        Ok(())
    }
}

fn is_start(request: &HostRequest) -> bool {
    matches!(
        request,
        HostRequest::Core(CoreRequest::Unit {
            verb: UnitVerb::Start,
            ..
        })
    )
}

fn is_stop(request: &HostRequest) -> bool {
    matches!(
        request,
        HostRequest::Core(CoreRequest::Unit {
            verb: UnitVerb::Stop { .. } | UnitVerb::Kill,
            ..
        })
    )
}

/// The operation does not fail for that.
fn warn_of_unknown_stop(vm: VmId, settled: Result<(), Problem>) {
    if let Err(problem) = settled {
        tracing::warn!(%vm, %problem, "cannot tell why a VM ended");
    }
}

/// What a VM shows for as long as nothing worked since.
pub fn failure(kind: OpKind, problem: &Problem, now: UnixMillis) -> Condition {
    Condition {
        kind: kind.to_string(),
        ok: false,
        message: problem.detail.clone(),
        since: now,
    }
}

fn change(
    tx: &mut Tx<'_>,
    id: OperationId,
    change: impl FnOnce(&mut OperationRow),
) -> Result<OperationRow, StoreError> {
    // One that cannot end keeps its VM locked.
    tx.use_reserve();
    let stored = tx
        .get::<OperationRow>(&id.to_string())?
        .ok_or(StoreError::Missing)?;
    let mut row = stored.record;
    change(&mut row);
    tx.put(&row, Expect::Version(stored.version))?;
    Ok(row)
}

fn unlock(tx: &mut Tx<'_>, vm: VmId, id: OperationId) -> Result<(), StoreError> {
    let Some(stored) = tx.get::<VmRow>(&vm.to_string())? else {
        return Ok(());
    };
    let mut row = stored.record;
    if row.lock.as_ref().is_some_and(|lock| lock.operation == id) {
        row.lock = None;
        tx.put(&row, Expect::Version(stored.version))?;
    }
    Ok(())
}

fn forget_old_operations(tx: &mut Tx<'_>) -> Result<(), StoreError> {
    let (operations, _) = tx.list_readable::<OperationRow>()?;
    let finished: Vec<_> = (operations.iter())
        .filter(|stored| stored.record.operation.state != OpState::Running)
        .collect();
    // The ids sort by time.
    for old in finished.iter().rev().skip(KEPT_OPERATIONS) {
        // A repeated create is answered with it.
        if old.record.makes_vm() && tx.get::<VmRow>(&old.record.op.vm().to_string())?.is_some() {
            continue;
        }
        let id = old.record.operation.id.to_string();
        tx.delete::<OperationRow>(&id, Expect::Version(old.version))?;
    }
    Ok(())
}

fn bury(tx: &mut Tx<'_>, row: &VmRow, version: Version, now: UnixMillis) -> Result<(), StoreError> {
    tx.delete::<VmRow>(&row.id.to_string(), Expect::Version(version))?;
    for old in tx.list_readable::<Tombstone>()?.0 {
        if old.record.released && old.record.at.after(Tombstone::KEPT) <= now {
            tx.delete::<Tombstone>(&old.record.vm.to_string(), Expect::Any)?;
        }
    }
    let tombstone = Tombstone {
        vm: row.id,
        at: now,
        released: false,
    };
    tx.put(&tombstone, Expect::Any).map(|_| ())
}

async fn reached(kind: OpKind, record: &StepRecord) {
    if record.state != StepState::Done {
        return;
    }
    match (kind, record.step.as_str()) {
        (OpKind::Create, "image") => failpoint!("create.after_image"),
        (OpKind::Create, "volumes") => failpoint!("create.after_volumes"),
        (OpKind::Create, "apply") => failpoint!("create.after_apply"),
        (OpKind::Create, "start") => failpoint!("create.after_start"),
        (OpKind::Stop, "stop") => failpoint!("stop.after_shutdown"),
        (OpKind::Backup, "stop") => failpoint!("backup.after_stop"),
        (OpKind::Backup, "read") => failpoint!("backup.after_read"),
        (OpKind::Backup, "start") => failpoint!("backup.after_start"),
        (OpKind::Backup, "check") => failpoint!("backup.after_check"),
        (OpKind::Restore, "volumes") => failpoint!("restore.after_volumes"),
        (OpKind::Restore, "write") => failpoint!("restore.after_write"),
        (OpKind::Restore, "apply") => failpoint!("restore.after_apply"),
        (OpKind::Restore, "keep") => failpoint!("restore.after_keep"),
        _ => {}
    }
}

/// The longest that a write waits for its operation. The operation goes on.
pub const PATIENCE: Millis = Millis(30_000);
