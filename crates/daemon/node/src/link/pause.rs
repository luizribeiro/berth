use std::sync::Arc;

use roost_api::{Operation, Problem, ProblemCode, ops};
use roost_auth::Permit;
use roost_caps::Cap;
use roost_host::ctl::CtlClient;
use roost_ops::VmOp;
use roost_privd_proto::ActiveState;
use roost_service::About;
use roost_spec::FieldError;
use roost_types::{Incarnation, VmId};
use roost_vmm_proto::{Ack, BackendError, PauseReason, RunState, VmmCommand};
use tokio::sync::watch;

use super::{ANSWER, PATIENCE};
use crate::{Node, operations::Change, vms::check_start};

fn no_control() -> Problem {
    Problem::new(
        ProblemCode::Unavailable,
        "cannot confirm the current run of the VM, wait for control to return and inspect the VM before retrying",
    )
}

fn target(paused: bool) -> RunState {
    if paused {
        RunState::Paused {
            reason: PauseReason::User,
        }
    } else {
        RunState::Running
    }
}

pub(super) fn explain_pause(reason: &PauseReason) -> &'static str {
    match reason {
        PauseReason::User => "a user paused this VM, use `roost vm resume` to continue",
        PauseReason::GuestSuspended => "the guest suspended itself, wait for it to wake",
        PauseReason::IoError(_) => {
            "the VM paused for a disk error, inspect the disks condition and correct the host storage issue"
        }
        PauseReason::Watchdog => {
            "the guest watchdog paused the VM, inspect the guest before resetting it"
        }
        PauseReason::NeedsReset => "the VM failed, inspect its logs before resetting it",
        _ => "the cause of this pause is unknown, inspect the VM and host logs",
    }
}

fn admissible(state: &RunState, paused: bool) -> Result<(), Problem> {
    let detail = match state {
        RunState::Running if paused => return Ok(()),
        RunState::Paused {
            reason: PauseReason::User,
        } => return Ok(()),
        RunState::Paused { reason } => explain_pause(reason),
        RunState::Running => "the VM is already running, only a user pause can be resumed",
        RunState::Unknown => return Err(no_control()),
        _ => "the VM must be running to pause, or paused by a user to resume",
    };
    Err(Problem::new(ProblemCode::Conflict, detail))
}

struct Live {
    incarnation: Incarnation,
    client: CtlClient,
    state: RunState,
    observations: watch::Receiver<()>,
}

impl Node {
    async fn live_pause(&self, vm: VmId) -> Result<Live, Problem> {
        let unit = self.unit(vm).await?.ok_or_else(|| {
            Problem::new(
                ProblemCode::Conflict,
                "the VM is stopped, use `roost vm start` to run it",
            )
        })?;
        if unit.vmm != ActiveState::Active || unit.damage.is_some() {
            return Err(no_control());
        }
        let state = self.state();
        let link = state
            .links
            .get(&vm)
            .filter(|link| link.is_of(&unit) && !link.lost && !link.waiting_for_observation)
            .ok_or_else(no_control)?;
        let client = link.client.borrow().clone().ok_or_else(no_control)?;
        let hello = client.hello();
        if hello.vm != vm || hello.incarnation != link.run || hello.generation != unit.generation {
            return Err(no_control());
        }
        if !hello.proto.guarded_pause() {
            return Err(Problem::unsupported(vec![FieldError::unsupported(
                "",
                "this VM runs an older proxy, stop and start it with this release before using pause or resume",
            )]));
        }
        if !hello.caps.contains(&Cap::Pause) {
            return Err(Problem::unsupported(vec![FieldError::unsupported(
                "",
                Cap::Pause.lack_on(&hello.backend, &hello.caps, None),
            )]));
        }
        Ok(Live {
            incarnation: link.run,
            client,
            state: link.run_state.clone(),
            observations: link.observations.subscribe(),
        })
    }

    pub(crate) async fn user_pause(
        self: &Arc<Self>,
        permit: &Permit,
        paused: bool,
    ) -> Result<Operation, Problem> {
        permit.require(if paused {
            ops::VM_PAUSE.spec.id
        } else {
            ops::VM_RESUME.spec.id
        })?;
        let vm = permit.vm_id()?;
        let stored = self.row(vm).await?;
        let live = self.live_pause(vm).await?;
        admissible(&live.state, paused)?;
        let incarnation = live.incarnation;
        let node = self.clone();
        let begun = self
            .begin(vm, Some(stored.version), move |row| {
                check_start(row, node.deps.clock.now())?;
                Ok(Change::from(VmOp::SetPaused {
                    vm,
                    incarnation,
                    paused,
                }))
            })
            .await?;
        Ok(begun.operation)
    }

    async fn probe_run(&self, vm: VmId, incarnation: Incarnation) -> Result<Live, BackendError> {
        let current = async || {
            let live = self
                .live_pause(vm)
                .await
                .map_err(|error| BackendError::indeterminate(error.detail))?;
            if live.incarnation != incarnation {
                return Err(BackendError::refused(
                    "the VM restarted, inspect its new run before retrying",
                ));
            }
            Ok(live)
        };
        let mut live = current().await?;
        live.client.command(VmmCommand::Probe, ANSWER).await?;
        // Replies and observations leave the control socket on different queues.
        tokio::time::timeout(PATIENCE, live.observations.changed())
            .await
            .map_err(|_| {
                BackendError::indeterminate(
                    "the proxy did not confirm the VM state, inspect the VM before retrying",
                )
            })?
            .map_err(|_| BackendError::control_lost())?;
        current().await
    }

    pub(crate) async fn change_pause(
        &self,
        vm: VmId,
        incarnation: Incarnation,
        paused: bool,
    ) -> Result<Ack, BackendError> {
        let before = self.probe_run(vm, incarnation).await?;
        // Recovery can repeat a step after the VMM acknowledged it.
        if before.state == target(paused) {
            return Ok(Ack::NoChange);
        }
        admissible(&before.state, paused).map_err(|error| BackendError::refused(error.detail))?;
        let ack = before
            .client
            .command(
                VmmCommand::SetPaused {
                    incarnation,
                    paused,
                },
                ANSWER,
            )
            .await?;
        if self.probe_run(vm, incarnation).await?.state != target(paused) {
            return Err(BackendError::indeterminate(
                "the proxy did not confirm the requested state, inspect the VM before retrying",
            ));
        }
        Ok(ack)
    }
}
