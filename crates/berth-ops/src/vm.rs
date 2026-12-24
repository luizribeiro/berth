use berth_api::OpKind;
use berth_privd_proto::{CoreRequest, HostRequest, RenderedLaunch, UnitVerb, VolumeOp};
use berth_spec::ImageRef;
use berth_types::{Autostart, Millis, VmId, VolumeId};
use serde::{Deserialize, Serialize};

use crate::{
    Effect, Saga, SagaIn, StepRecord,
    runner::{Action, OnFailure, Runner, Step},
    task::{Calls, Down, Prepare, Task, Up},
};

/// A volume that a VM uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnVolume {
    pub id: VolumeId,
    /// Outlives the VM. Otherwise it was made for the VM and goes with it.
    pub keep: bool,
}

/// An operation on one VM. Stored with its journal, so it can continue after a restart.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum VmOp {
    /// Until the first start, a failure removes everything it made.
    Create {
        vm: VmId,
        images: Vec<ImageRef>,
        volumes: Vec<OwnVolume>,
        autostart: Option<Autostart>,
        start: bool,
    },
    Start {
        vm: VmId,
        change: Option<Change>,
    },
    /// Without a grace period the guest is not asked.
    Stop {
        vm: VmId,
        graceful: Millis,
    },
    /// A change takes effect while the VM is down.
    Restart {
        vm: VmId,
        graceful: Millis,
        change: Option<Change>,
    },
    /// May be repeated after a failure.
    Delete {
        vm: VmId,
        graceful: Millis,
        volumes: Vec<OwnVolume>,
    },
    /// Copies the volumes of a stopped VM. The copy's identity comes with its launch.
    Clone {
        vm: VmId,
        volumes: Vec<VolumeOp>,
        change: Change,
    },
    /// A running VM uses the next generation from its next start.
    Reconfigure {
        vm: VmId,
        volumes: Vec<VolumeOp>,
        change: Change,
    },
}

/// The next generation of a VM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    pub launch: Box<RenderedLaunch>,
    pub autostart: Option<Autostart>,
}

impl VmOp {
    pub const fn vm(&self) -> VmId {
        match self {
            Self::Create { vm, .. }
            | Self::Start { vm, .. }
            | Self::Stop { vm, .. }
            | Self::Restart { vm, .. }
            | Self::Delete { vm, .. }
            | Self::Clone { vm, .. }
            | Self::Reconfigure { vm, .. } => *vm,
        }
    }

    pub const fn kind(&self) -> OpKind {
        match self {
            Self::Create { .. } => OpKind::Create,
            Self::Start { .. } => OpKind::Start,
            Self::Stop { .. } => OpKind::Stop,
            Self::Restart { .. } => OpKind::Restart,
            Self::Delete { .. } => OpKind::Delete,
            Self::Clone { .. } => OpKind::Clone,
            Self::Reconfigure { .. } => OpKind::Reconfigure,
        }
    }

    fn steps(&self) -> Vec<Step> {
        match self {
            Self::Create {
                vm,
                images,
                volumes,
                autostart,
                start,
            } => {
                let own = volumes.clone();
                let mut steps = vec![
                    step("image", Task::Prepare(Prepare::new(images))),
                    Step {
                        action: Action::Volumes { vm: *vm, own },
                        undo: remove(*vm, volumes),
                        ..step("volumes", calls([]))
                    },
                    Step {
                        action: Action::Apply {
                            autostart: *autostart,
                        },
                        ..step("apply", calls([]))
                    },
                ];
                if *start {
                    steps.extend(start_steps(*vm));
                }
                steps
            }
            Self::Start { vm, change } => apply_step(change.as_ref())
                .into_iter()
                .chain(start_steps(*vm))
                .collect(),
            Self::Stop { vm, graceful } => vec![stop_step(*vm, *graceful)],
            Self::Restart {
                vm,
                graceful,
                change,
            } => std::iter::once(stop_step(*vm, *graceful))
                .chain(apply_step(change.as_ref()))
                .chain(start_steps(*vm))
                .collect(),
            Self::Delete {
                vm,
                graceful,
                volumes,
            } => vec![
                stop_step(*vm, *graceful),
                step("remove", calls(remove(*vm, volumes))),
            ],
            Self::Clone {
                vm,
                volumes,
                change,
            } => {
                let made = volumes.iter().filter_map(VolumeOp::creates);
                let made: Vec<_> = made.map(|id| OwnVolume { id, keep: false }).collect();
                let account = CoreRequest::AllocateUid { vm: *vm }.into();
                let copies = volumes.iter().cloned().map(HostRequest::from);
                vec![
                    Step {
                        undo: remove(*vm, &made),
                        ..step("volumes", calls(std::iter::once(account).chain(copies)))
                    },
                    step("apply", calls([apply(change)])),
                ]
            }
            Self::Reconfigure {
                volumes, change, ..
            } => vec![
                step("volumes", calls(volumes.iter().cloned().map(Into::into))),
                step("apply", calls([apply(change)])),
            ],
        }
    }
}

fn calls(requests: impl IntoIterator<Item = HostRequest>) -> Task {
    Task::Calls(Calls::new(requests))
}

fn step(name: &'static str, task: Task) -> Step {
    Step {
        name,
        action: Action::Run(task),
        undo: Vec::new(),
        on_failure: OnFailure::UndoAll,
    }
}

fn apply(change: &Change) -> HostRequest {
    CoreRequest::Apply {
        launch: change.launch.clone(),
        autostart: change.autostart,
    }
    .into()
}

fn apply_step(change: Option<&Change>) -> Option<Step> {
    change.map(|change| step("apply", calls([apply(change)])))
}

fn stop_step(vm: VmId, graceful: Millis) -> Step {
    step("stop", Task::Down(Down::new(vm, graceful)))
}

/// A VM that does not come up stays defined, so its owner can look at it and try again.
fn start_steps(vm: VmId) -> [Step; 2] {
    let unit = |verb| HostRequest::from(CoreRequest::Unit { vm, verb });
    [
        (
            "start",
            // A failure of the run before would look like one of this run.
            calls([UnitVerb::ResetFailed, UnitVerb::Start].map(unit)),
        ),
        ("bringup", Task::Up(Up::new(vm))),
    ]
    .map(|(name, task)| Step {
        undo: vec![unit(UnitVerb::Kill)],
        on_failure: OnFailure::UndoThis,
        ..step(name, task)
    })
}

/// Everything the host keeps about a VM. The account goes last, because it names the owner of the
/// rest.
fn remove(vm: VmId, volumes: &[OwnVolume]) -> Vec<HostRequest> {
    let volumes = volumes.iter().map(|&OwnVolume { id, keep }| {
        HostRequest::from(if keep {
            VolumeOp::Detach { id, vm }
        } else {
            VolumeOp::Remove { id }
        })
    });
    volumes.chain([CoreRequest::Forget { vm }.into()]).collect()
}

/// Has exactly one effect in flight until it finishes.
#[derive(Clone, Debug)]
pub struct VmSaga {
    kind: OpKind,
    runner: Runner,
}

impl VmSaga {
    pub fn new(op: &VmOp) -> Self {
        Self::resume(op, &[])
    }

    /// Continues, or rolls back, what the journal shows was in flight.
    pub fn resume(op: &VmOp, journal: &[StepRecord]) -> Self {
        Self {
            kind: op.kind(),
            runner: Runner::resume(op.steps(), journal),
        }
    }
}

impl Saga for VmSaga {
    fn kind(&self) -> OpKind {
        self.kind
    }

    fn step(&mut self, now: Millis, input: SagaIn) -> Vec<Effect> {
        self.runner.step(now, input).into_iter().collect()
    }
}
