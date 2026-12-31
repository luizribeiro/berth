use async_trait::async_trait;
use roost_api::{DesiredPower, EventAction, LockInfo, Problem, ProblemCode, ops};
use roost_auth::{Permit, Privilege, Signed, Target};
use roost_fleet_core::{Roster, VmRecord};
use roost_ops::host_problem;
use roost_privd_proto::{CoreRequest, RefusalKind, VolumeOp};
use roost_service::{
    About,
    moving::{
        self, Move, Moves, Phase, Ready,
        depart::{Departure, Outgoing, Source},
    },
    transfer::Volumes,
};
use roost_spec::Lifetime;
use roost_store::{Expect, StoreError, Tx};
use roost_types::{Blake3, Millis, NodeId, OperationId, VmId};

use crate::{
    Handle, Node, conflict,
    moving::{is_arrival, portable},
    operations::{event, no_vm},
    platform::{ask, remove_volume},
    reconfigure::version,
    records::{Made, VmRow},
    stopped::forget,
};

pub const REASON: &str = "move";
const KEEP: Millis = Millis(7 * 24 * 60 * 60 * 1_000);

fn restrictions(
    tx: &Tx<'_>,
    row: &VmRow,
    roster: &Roster,
    node: &Node,
    reset_to: Option<NodeId>,
) -> Result<Vec<String>, StoreError> {
    let mut reasons = Vec::new();
    let mut reject = |test, why: &str| {
        if test {
            reasons.push(why.to_owned());
        }
    };
    reject(
        row.desired_power != DesiredPower::Stopped,
        "stop the VM before moving it",
    );
    reject(
        row.running.is_some() || (!row.definition.applied && !is_arrival(row)),
        "the VM has pending changes, start and stop it first",
    );
    reject(
        row.lock.as_ref().is_some_and(|lock| lock.reason != REASON),
        "another operation holds the VM",
    );
    reject(
        row.manager.is_some(),
        "release the VM from its manager first",
    );
    reject(
        row.spec().delegate.is_some(),
        "a VM with delegated rights cannot move",
    );
    reject(
        row.spec().firmware.kind == roost_spec::FirmwareKind::Linux,
        "moves cannot transfer the node's Linux boot files and VZ machine identifier",
    );
    if let Some(reason) = super::platform::transfer_blocker(
        &node.deps.backends,
        node.deps.host.supports_portable_archive(),
        reset_to.is_some(),
        row.definition
            .disks
            .values()
            .any(|disk| disk.base.is_some()),
    ) {
        reject(true, reason);
    }
    reject(
        !row.snapshots.is_empty(),
        "delete local snapshots before moving the VM",
    );
    reject(row.chain.is_child(), "a child VM cannot move");
    let lifetime = row.spec().lifetime();
    reject(
        lifetime.is_ephemeral(),
        "an ephemeral VM cannot move; `roost vm set --persistent` makes it persistent",
    );
    let has_stop_time = matches!(
        lifetime,
        Lifetime::Persistent {
            stop_after: Some(_)
        }
    );
    reject(has_stop_time, "a VM with a stop time cannot move");
    reject(
        roster
            .policy()
            .grants
            .values()
            .any(|grant| grant.resolved.bound.contains_key(&row.id)),
        "a grant is bound to this VM",
    );
    reject(
        tx.list::<VmRow>()?.iter().any(|other| {
            other
                .record
                .chain
                .is_strict_ancestor(&row.id, &row.chain.this().node)
        }),
        "the VM has children",
    );
    reject(
        row.definition
            .disks
            .values()
            .any(|disk| disk.made == Made::Attached),
        "the VM uses an independently owned volume",
    );
    reject(
        row.definition
            .disks
            .values()
            .any(|disk| disk.size.is_none()),
        "the size of a disk is unknown",
    );
    reject(
        row.unused.iter().any(|v| v.keep) || !row.drop.is_empty(),
        "the VM has volumes waiting to be released",
    );
    if let Some(to) = reset_to {
        let target = roster.node(&to).map(|target| target.arch);
        let hosts = std::iter::once(node.platform.arch).chain(target);
        if let Err(problem) = super::switch::check_reset(row.spec(), hosts) {
            reasons.push(problem.detail);
        }
    }
    Ok(reasons)
}

impl Node {
    fn revalidate_departure(
        &self,
        tx: &Tx<'_>,
        row: &VmRow,
        roster: &Roster,
        plan: &Move,
    ) -> Result<(), StoreError> {
        if self.signed(row)? != plan.source {
            return Err(StoreError::Stale);
        }
        let reset_to = plan.switch_backend.is_some().then_some(plan.to);
        let blockers = restrictions(tx, row, roster, self, reset_to)?;
        if let Some(reason) = blockers.first() {
            return Err(conflict(reason).into());
        }
        Ok(())
    }

    async fn decide<T: Send + 'static>(
        &self,
        change: impl FnOnce(&mut Tx<'_>, Moves<'_>) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, Problem> {
        let fleet = self.deps.late.fleet()?;
        let node = self.deps.node.clone();
        Ok(self
            .deps
            .store
            .write(move |tx| {
                let roster = fleet.roster();
                change(
                    tx,
                    Moves {
                        node: &node,
                        roster: &roster,
                    },
                )
            })
            .await?)
    }
}

fn departure(tx: &Tx<'_>, operation: OperationId) -> Result<Departure, StoreError> {
    let saved = tx
        .get::<Departure>(&operation.to_string())?
        .ok_or(StoreError::Missing)?
        .record;
    if saved.operation != operation {
        return Err(StoreError::Corrupt("wrong departure record".into()));
    }
    Ok(saved)
}

fn require_locked(row: &VmRow, plan: &Move) -> Result<(), StoreError> {
    if row.id != plan.vm || row.lock.as_ref().map(|lock| lock.operation) != Some(plan.operation) {
        return Err(StoreError::Stale);
    }
    Ok(())
}

#[async_trait]
impl Source for Handle {
    async fn inspect(
        &self,
        permit: &Permit,
        to: NodeId,
        seen: &str,
        switch_backend: Option<roost_api::SwitchBackend>,
    ) -> Result<Outgoing, Problem> {
        permit.require(ops::VM_MOVE.spec.id)?;
        permit.require_also(Privilege::VmPower)?;
        // Whoever gives a move up has a permit for the same operation, but not for this.
        let there = Target::new_vm(permit.project_name()?.clone(), to);
        permit.require_use(Privilege::VmCreate, &there)?;
        if switch_backend.is_some() {
            permit.require_also(Privilege::VmCredentials)?;
        }
        let vm = permit.vm_id()?;
        let expected = version(seen)?;
        let fleet = self.deps.late.fleet()?;
        let local = self.0.clone();
        let mut result = self
            .deps
            .store
            .read(move |tx| {
                let stored = tx.get::<VmRow>(&vm.to_string())?.ok_or_else(no_vm)?;
                if stored.version != expected {
                    return Err(StoreError::Stale);
                }
                let row = stored.record;
                let roster = fleet.roster();
                let reset_to = switch_backend.is_some().then_some(to);
                let mut blockers = restrictions(tx, &row, &roster, &local, reset_to)?;
                let mut plan = Move {
                    switch_backend,
                    operation: OperationId::new(local.deps.clock.now(), rand::random()),
                    vm,
                    from: local.deps.node.id,
                    to,
                    source: local.signed(&row)?,
                };
                if let Some((saved, Phase::Blocked | Phase::Intent)) = moving::current(tx, vm)? {
                    require_locked(&row, &saved)?;
                    if saved.to != to
                        || saved.source != plan.source
                        || saved.switch_backend != plan.switch_backend
                    {
                        return Err(conflict(
                            "resume or cancel the pending move to its original destination and backend",
                        )
                        .into());
                    }
                    departure(tx, saved.operation)?;
                    plan = saved;
                } else if moving::pending_release(tx, vm)?.is_some() {
                    blockers.push("the host must release the previous move".into());
                }
                let definition = match portable(&row) {
                    Ok(value) => Some(value),
                    Err(problem) if problem.code == ProblemCode::Conflict => {
                        blockers.push(problem.detail);
                        None
                    }
                    Err(problem) => return Err(problem.into()),
                };
                let disks = row
                    .definition
                    .disks
                    .into_iter()
                    .filter_map(|(name, disk)| Some((name, (disk.volume, disk.size?))))
                    .collect();
                let volumes = Volumes {
                    vm,
                    disks,
                    nvram: row.definition.nvram,
                    fresh_efi_for: plan.switch_backend.as_ref().map(|switch| switch.to.clone()),
                };
                Ok(Outgoing {
                    plan,
                    definition,
                    volumes,
                    blockers,
                })
            })
            .await?;
        if self.unit(vm).await?.is_some() {
            result.blockers.push("the VM is still running".into());
        }
        Ok(result)
    }

    async fn block(&self, plan: Move, seen: &str) -> Result<(), Problem> {
        let (vm, operation) = (plan.vm, plan.operation);
        let expected = version(seen)?;
        let local = self.0.clone();
        let now = self.deps.clock.now();
        self.decide(move |tx, moves| {
            let stored = tx.get::<VmRow>(&vm.to_string())?.ok_or_else(no_vm)?;
            let mut row = stored.record;
            if stored.version != expected {
                return Err(StoreError::Stale);
            }
            local.revalidate_departure(tx, &row, moves.roster, &plan)?;
            moves.begin(tx, plan.clone())?;
            if row.lock.is_some() {
                return require_locked(&row, &plan);
            }
            let volumes = row.volumes().into_iter().map(|own| own.id).collect();
            tx.put(
                &Departure {
                    operation,
                    content: None,
                    volumes,
                },
                Expect::Absent,
            )?;
            row.lock = Some(LockInfo {
                operation,
                since: now,
                reason: REASON.into(),
            });
            tx.put(&row, Expect::Version(expected))?;
            tx.append_event(event(&row, now, EventAction::Updated, "moving"))?;
            Ok(())
        })
        .await?;
        ask(&self.deps, CoreRequest::BlockMove { vm, operation }).await?;
        self.decide(move |tx, moves| moves.blocked(tx, vm, operation))
            .await
    }

    async fn copied(&self, operation: OperationId, content: Blake3) -> Result<(), Problem> {
        self.decide(move |tx, _| {
            if !matches!(moving::lookup(tx, operation)?, Some((_, Phase::Blocked))) {
                return Err(StoreError::Stale);
            }
            let mut saved = departure(tx, operation)?;
            saved.content = Some(content);
            tx.put(&saved, Expect::Any)?;
            Ok(())
        })
        .await
    }

    async fn surrender(&self, plan: Move, ready: Signed<Ready>) -> Result<(), Problem> {
        let (vm, operation) = (plan.vm, plan.operation);
        let now = self.deps.clock.now();
        let local = self.0.clone();
        self.decide(move |tx, moves| {
            let key = vm.to_string();
            let stored = tx.get::<VmRow>(&key)?.ok_or_else(no_vm)?;
            let row = stored.record;
            require_locked(&row, &plan)?;
            local.revalidate_departure(tx, &row, moves.roster, &plan)?;
            let content = departure(tx, operation)?
                .content
                .ok_or(StoreError::Missing)?;
            tx.use_reserve();
            moves.surrender(tx, operation, content, ready, now)?;
            tx.delete::<VmRow>(&key, Expect::Version(stored.version))?;
            forget(tx, vm)?;
            tx.append_event(event(&row, now, EventAction::Updated, "handed over"))?;
            Ok(())
        })
        .await?;
        let mut state = self.state();
        state.ledger.release(&vm);
        state.watches.remove(&vm);
        state.links.remove(&vm);
        Ok(())
    }

    async fn cancel(&self, vm: VmId, operation: OperationId) -> Result<Move, Problem> {
        self.decide(move |tx, moves| {
            let Some((plan, Phase::Intent | Phase::Blocked)) = moving::current(tx, vm)? else {
                return Err(conflict("there is no move left to cancel").into());
            };
            if plan.operation != operation {
                return Err(StoreError::Stale);
            }
            let stored = tx.get::<VmRow>(&vm.to_string())?.ok_or_else(no_vm)?;
            let mut row = stored.record;
            require_locked(&row, &plan)?;
            tx.use_reserve();
            moves.cancel(tx, plan.operation)?;
            row.lock = None;
            tx.put(&row, Expect::Version(stored.version))?;
            Ok(plan)
        })
        .await
    }

    async fn release(&self, vm: VmId, operation: OperationId) -> Result<(), Problem> {
        let pending = self
            .deps
            .store
            .read(move |tx| moving::pending_release(tx, vm))
            .await?;
        if pending != Some(operation) {
            return Ok(());
        }
        ask(&self.deps, CoreRequest::ReleaseMove { vm, operation }).await?;
        self.decide(move |tx, _| {
            tx.use_reserve();
            moving::released(tx, vm, operation)
        })
        .await
    }

    async fn retire(&self, plan: Move) -> Result<(), Problem> {
        let (vm, operation) = (plan.vm, plan.operation);
        let volumes = self
            .deps
            .store
            .read(move |tx| {
                let Some((
                    saved,
                    Phase::Surrendered {
                        confirmed: None, ..
                    },
                )) = moving::current(tx, vm)?
                else {
                    return Err(StoreError::Stale);
                };
                if saved != plan {
                    return Err(StoreError::Stale);
                }
                Ok(departure(tx, operation)?.volumes)
            })
            .await?;
        ask(&self.deps, CoreRequest::RetireMove { vm, operation }).await?;
        for id in volumes {
            let detached = self
                .deps
                .host
                .call(VolumeOp::Detach { id, vm }.into())
                .await;
            if let Err(error) = detached
                && error.kind != RefusalKind::Missing
            {
                return Err(host_problem(error));
            }
        }
        Ok(())
    }

    async fn delivered(
        &self,
        operation: OperationId,
        receipt: Option<Signed<VmRecord>>,
    ) -> Result<(), Problem> {
        let now = self.deps.clock.now();
        self.decide(move |tx, moves| {
            tx.use_reserve();
            match receipt {
                Some(record) => moves.confirm(tx, operation, &record, now),
                None if matches!(
                    moving::lookup(tx, operation)?,
                    Some((_, Phase::Cancelled(_)))
                ) =>
                {
                    tx.delete::<Departure>(&operation.to_string(), Expect::Any)
                }
                None => Err(StoreError::Stale),
            }
        })
        .await
    }

    async fn expire(&self, operation: OperationId) -> Result<(), Problem> {
        let now = self.deps.clock.now();
        let volumes = self
            .deps
            .store
            .read(move |tx| {
                let Some((
                    _,
                    Phase::Surrendered {
                        confirmed: Some(at),
                        ..
                    },
                )) = moving::lookup(tx, operation)?
                else {
                    return Err(StoreError::Stale);
                };
                Ok(if at.after(KEEP) <= now {
                    Some(departure(tx, operation)?.volumes)
                } else {
                    None
                })
            })
            .await?;
        let Some(volumes) = volumes else {
            return Ok(());
        };
        for id in volumes {
            remove_volume(&self.deps, id).await?;
        }
        self.decide(move |tx, _| {
            tx.use_reserve();
            tx.delete::<Departure>(&operation.to_string(), Expect::Any)
        })
        .await
    }
}
