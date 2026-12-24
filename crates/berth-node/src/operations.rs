use std::{sync::Arc, time::Duration};

use berth_api::{
    EventAction, Kind, LockInfo, OpKind, OpState, Operation, Problem, ProblemCode, Step,
};
use berth_ops::{Effect, Saga, SagaIn, StepRecord, StepState, VmOp, VmSaga};
use berth_service::failpoint;
use berth_store::{Expect, NewEvent, StoreError, Tx, Version, Versioned};
use berth_types::{OperationId, UnixMillis, VmId};

use crate::{
    Node, internal,
    records::{OperationRow, VmRow},
};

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

impl Node {
    pub async fn row(&self, vm: VmId) -> Result<Versioned<VmRow>, Problem> {
        let key = vm.to_string();
        let row = self
            .deps
            .store
            .read(move |tx| tx.get::<VmRow>(&key))
            .await?;
        row.ok_or_else(no_vm)
    }

    /// An operation that has not begun, and the lock that keeps others away from the VM until it
    /// ends.
    pub fn operation(&self, row: &mut VmRow, op: VmOp) -> OperationRow {
        let now = self.deps.clock.now();
        let id = OperationId::new(now, rand::random());
        row.lock = Some(LockInfo {
            operation: id,
            since: now,
            reason: op.kind().to_string(),
        });
        OperationRow {
            operation: Operation {
                id,
                node: self.deps.node.id,
                vm: Some(row.id),
                kind: op.kind(),
                state: OpState::Running,
                error: None,
                steps: Vec::new(),
                created_at: now,
                finished_at: None,
            },
            op,
            journal: Vec::new(),
            project: row.project.clone(),
            chain: row.chain.clone(),
            sandbox: row.spec.class == berth_spec::VmClass::Sandbox,
        }
    }

    /// Changes the record of a VM and starts an operation on it, unless another one is running.
    pub async fn begin(
        self: &Arc<Self>,
        vm: VmId,
        if_match: Option<Version>,
        change: impl FnOnce(&mut VmRow) -> Result<VmOp, Problem> + Send + 'static,
    ) -> Result<Operation, Problem> {
        let node = self.clone();
        let row = self
            .deps
            .store
            .write(move |tx| {
                let stored = tx.get::<VmRow>(&vm.to_string())?.ok_or_else(no_vm)?;
                let mut row = stored.record;
                if let Some(lock) = &row.lock {
                    let detail = format!("the operation {} is running", lock.operation);
                    return Err(Problem::new(ProblemCode::Locked, detail).into());
                }
                let op = change(&mut row)?;
                let operation = node.operation(&mut row, op);
                let expected = if_match.unwrap_or(stored.version);
                tx.put(&row, Expect::Version(expected))?;
                tx.put(&operation, Expect::Absent)?;
                Ok(operation)
            })
            .await?;
        let operation = row.operation.clone();
        self.clone().run(row);
        Ok(operation)
    }

    /// Goes on without the caller. After a crash, the next berthd continues from the journal.
    pub fn run(self: Arc<Self>, row: OperationRow) {
        tokio::spawn(async move {
            let id = row.operation.id;
            if let Err(problem) = self.drive(row).await {
                // The operation stays open, so a restart tries again.
                tracing::error!(operation = %id, %problem, "cannot continue an operation");
            }
        });
    }

    async fn drive(&self, row: OperationRow) -> Result<(), Problem> {
        let (id, vm, kind) = (row.operation.id, row.op.vm(), row.op.kind());
        let mut saga = VmSaga::resume(&row.op, &row.journal);
        let mut input = SagaIn::Begin;
        loop {
            let effects = saga.step(self.deps.clock.monotonic(), input);
            let Some(effect) = effects.into_iter().next() else {
                return Err(internal("an operation waits for nothing"));
            };
            input = match effect {
                Effect::Host(request) => SagaIn::Host(self.deps.host.call(request).await),
                Effect::Journal(record) => {
                    self.journal(id, &record).await?;
                    reached(kind, &record).await;
                    SagaIn::Journaled
                }
                Effect::Render(_) => SagaIn::Rendered(self.render(vm).await),
                Effect::EnsureImage(_) => {
                    SagaIn::Image(Err(Problem::not_implemented("disks from images")))
                }
                Effect::Wait(time) => {
                    tokio::time::sleep(Duration::from_millis(time.0)).await;
                    SagaIn::Tick
                }
                Effect::Vmm(_) => return Err(internal("no VMM is connected")),
                Effect::Finish(result) => return self.finish(id, result).await,
            };
        }
    }

    async fn journal(&self, id: OperationId, record: &StepRecord) -> Result<(), Problem> {
        let (now, record) = (self.deps.clock.now(), record.clone());
        let write = move |tx: &mut Tx<'_>| {
            change(tx, id, |row| {
                let steps = &mut row.operation.steps;
                match &record.state {
                    StepState::Intent => {
                        steps.retain(|step| step.name != record.step);
                        steps.push(Step {
                            name: record.step.clone(),
                            state: OpState::Running,
                            started_at: now,
                            finished_at: None,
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

    async fn finish(&self, id: OperationId, result: Result<(), Problem>) -> Result<(), Problem> {
        let now = self.deps.clock.now();
        let gone = self
            .deps
            .store
            .write(move |tx| {
                let failed = result.is_err();
                let message = match &result {
                    Ok(()) => "succeeded".to_owned(),
                    Err(problem) => format!("failed: {}", problem.detail),
                };
                let done = change(tx, id, |row| {
                    row.operation.finished_at = Some(now);
                    row.operation.error = result.err();
                    row.operation.state = if failed {
                        OpState::Failed
                    } else {
                        OpState::Succeeded
                    };
                })?;
                let vm = done.op.vm();
                let Some(stored) = tx.get::<VmRow>(&vm.to_string())? else {
                    return Ok(None);
                };
                let mut row = stored.record;
                let kind = done.op.kind();
                let message = format!("{kind} {message}");
                let gone = match kind {
                    OpKind::Delete => !failed,
                    OpKind::Create => failed && left_nothing(&done.journal),
                    _ => false,
                };
                if gone {
                    tx.delete::<VmRow>(&vm.to_string(), Expect::Version(stored.version))?;
                    tx.append_event(event(&row, now, EventAction::Deleted, &message))?;
                    return Ok(Some(vm));
                }
                row.lock = None;
                tx.put(&row, Expect::Version(stored.version))?;
                tx.append_event(event(&row, now, EventAction::Status, &message))?;
                Ok(None)
            })
            .await?;
        if let Some(vm) = gone {
            self.state().ledger.release(&vm);
        }
        Ok(())
    }
}

fn change(
    tx: &mut Tx<'_>,
    id: OperationId,
    change: impl FnOnce(&mut OperationRow),
) -> Result<OperationRow, StoreError> {
    let stored = tx
        .get::<OperationRow>(&id.to_string())?
        .ok_or(StoreError::Missing)?;
    let mut row = stored.record;
    change(&mut row);
    tx.put(&row, Expect::Version(stored.version))?;
    Ok(row)
}

/// Whether a failed create was undone completely. Otherwise the VM stays, so that deleting it can
/// try again.
fn left_nothing(journal: &[StepRecord]) -> bool {
    let has = |step: &str, state: &StepState| {
        journal
            .iter()
            .any(|record| record.step == step && record.state == *state)
    };
    !has("apply", &StepState::Done)
        && (!has("volumes", &StepState::Intent) || has("volumes", &StepState::RolledBack))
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
        _ => {}
    }
}
