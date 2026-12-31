use roost_api::{DesiredPower, OpKind};
use roost_privd_proto::{CoreRequest, HostRequest, PoolId, VolumeOp};
use roost_spec::ImageRef;
use roost_types::{Autostart, BackupId, Incarnation, Millis, Name, VmId, VolumeId};
use roost_vmm_proto::VmmCommand;
use serde::{Deserialize, Serialize};

use crate::{
    Errand,
    runner::{Action, OnFailure, Step},
    task::{Abandon, Ask, Calls, Down, Leave, Prepare, Start, Task, Up},
};

/// A volume that a VM uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnVolume {
    pub id: VolumeId,
    /// Outlives the VM. Otherwise it was made for the VM and goes with it.
    pub keep: bool,
}

/// Brings the host to what the VM's record says. The volumes and the launch file depend on images
/// that may have to be pulled first, so they are worked out when the operation runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Define {
    pub images: Vec<ImageRef>,
    /// What it makes or attaches. A new VM takes them back when it fails.
    pub volumes: Vec<OwnVolume>,
    /// Whether a VM that exists takes them back too. The host takes nothing from a VM that runs.
    pub undo: bool,
    /// Volumes that no definition uses any more. Only for a VM that is down.
    pub drop: Vec<OwnVolume>,
    pub autostart: Option<Autostart>,
}

/// A VM that runs is down for as long as its disks are read. Then it starts again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pause {
    pub graceful: Millis,
    /// What it starts with, if that is another definition.
    pub define: Option<Define>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotCopy {
    pub from: VolumeId,
    pub id: VolumeId,
    pub pool: PoolId,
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
        define: Define,
        start: bool,
    },
    /// Copies the volumes of `source`, which is stopped. The rest is a create.
    Clone {
        vm: VmId,
        source: VmId,
        define: Define,
        start: bool,
    },
    /// Does nothing to a VM that runs.
    Start { vm: VmId, define: Option<Define> },
    /// Without a grace period the guest is not asked.
    Stop { vm: VmId, graceful: Millis },
    /// Nobody uses the VM, so its guest is asked to shut down. That is a guess, so the power is never
    /// cut.
    StopIdle {
        vm: VmId,
        /// The one that nobody uses.
        run: Incarnation,
        /// How long somebody who waits for the guest has to wait at most.
        graceful: Millis,
        /// What was wanted of the VM before. It holds again if the guest says no.
        before: DesiredPower,
        /// The guest was asked before in this run. Whatever it says now, it may still go down for that.
        again: bool,
        /// Whether somebody wanted the run to go on. They still do if the guest says no.
        is_to_go_on: bool,
    },
    /// A new definition takes effect while the VM is down.
    Restart {
        vm: VmId,
        graceful: Millis,
        define: Option<Define>,
    },
    /// Like the reset button: the guest is not asked, and the VMM goes on.
    Reset { vm: VmId },
    SetPaused {
        vm: VmId,
        incarnation: Incarnation,
        paused: bool,
    },
    /// May be repeated after a failure.
    Delete {
        vm: VmId,
        graceful: Millis,
        volumes: Vec<OwnVolume>,
    },
    /// A running VM uses the next generation from its next start.
    Reconfigure { vm: VmId, define: Define },
    /// Only whether the VM starts with its host.
    Autostart {
        vm: VmId,
        autostart: Option<Autostart>,
    },
    SnapshotCreate {
        vm: VmId,
        name: Name,
        copies: Vec<SnapshotCopy>,
    },
    SnapshotDelete {
        vm: VmId,
        name: Name,
        volumes: Vec<VolumeId>,
    },
    SnapshotRestore {
        vm: VmId,
        name: Name,
        define: Define,
    },
    /// Without a pause, for a VM that is down.
    Backup {
        vm: VmId,
        backup: BackupId,
        /// Which of the node's `backupRoots` gets it.
        root: Name,
        pause: Option<Pause>,
    },
    /// Fills the new volumes of `define` from a backup. A VM that exists gets them in the place of
    /// its disks and has to be down.
    Restore {
        vm: VmId,
        backup: BackupId,
        /// The public half of the key that this node made for the way back. The other half is
        /// nowhere but in its memory, so nobody continues a restore after a restart.
        door: String,
        define: Define,
        exists: bool,
    },
}

impl VmOp {
    /// The only step of [`Self::Autostart`].
    pub const AUTOSTART: &'static str = "autostart";
    /// In a stop of a VM that nobody uses.
    pub const ASK: &'static str = "ask";
    /// In a backup.
    pub const READ: &'static str = "read";
    /// In a restore.
    pub const WRITE: &'static str = "write";

    pub const fn vm(&self) -> VmId {
        match self {
            Self::Create { vm, .. }
            | Self::Clone { vm, .. }
            | Self::Start { vm, .. }
            | Self::Stop { vm, .. }
            | Self::StopIdle { vm, .. }
            | Self::Restart { vm, .. }
            | Self::Reset { vm }
            | Self::SetPaused { vm, .. }
            | Self::Delete { vm, .. }
            | Self::Reconfigure { vm, .. }
            | Self::Autostart { vm, .. }
            | Self::SnapshotCreate { vm, .. }
            | Self::SnapshotDelete { vm, .. }
            | Self::SnapshotRestore { vm, .. }
            | Self::Backup { vm, .. }
            | Self::Restore { vm, .. } => *vm,
        }
    }

    /// Whether somebody wants the VM after it, whatever becomes of the operation.
    pub const fn brings_back(&self) -> bool {
        match self {
            Self::Start { .. }
            | Self::Restart { .. }
            | Self::Backup { pause: Some(_), .. }
            | Self::Restore { .. }
            | Self::SnapshotRestore { .. } => true,
            Self::Create { .. }
            | Self::Clone { .. }
            | Self::Stop { .. }
            | Self::StopIdle { .. }
            | Self::Reset { .. }
            | Self::SetPaused { .. }
            | Self::Delete { .. }
            | Self::Reconfigure { .. }
            | Self::Autostart { .. }
            | Self::SnapshotCreate { .. }
            | Self::SnapshotDelete { .. }
            | Self::Backup { pause: None, .. } => false,
        }
    }

    pub const fn is_idle_stop(&self) -> bool {
        matches!(self, Self::StopIdle { .. })
    }

    pub const fn kind(&self) -> OpKind {
        match self {
            Self::Create { .. } => OpKind::Create,
            Self::Clone { .. } => OpKind::Clone,
            Self::Start { .. } => OpKind::Start,
            Self::Stop { .. } | Self::StopIdle { .. } => OpKind::Stop,
            Self::Restart { .. } => OpKind::Restart,
            Self::Reset { .. } => OpKind::Reset,
            Self::SetPaused { paused: true, .. } => OpKind::Pause,
            Self::SetPaused { paused: false, .. } => OpKind::Resume,
            Self::Delete { .. } => OpKind::Delete,
            Self::Reconfigure { .. } | Self::Autostart { .. } => OpKind::Reconfigure,
            Self::SnapshotCreate { .. } => OpKind::SnapshotCreate,
            Self::SnapshotDelete { .. } => OpKind::SnapshotDelete,
            Self::SnapshotRestore { .. } => OpKind::SnapshotRestore,
            Self::Backup { .. } => OpKind::Backup,
            Self::Restore { .. } => OpKind::Restore,
        }
    }

    /// The backup that it makes or restores.
    pub const fn backup(&self) -> Option<BackupId> {
        match self {
            Self::Backup { backup, .. } | Self::Restore { backup, .. } => Some(*backup),
            _ => None,
        }
    }

    /// Whether there was no such VM before.
    pub const fn makes_vm(&self) -> bool {
        matches!(
            self,
            Self::Create { .. } | Self::Clone { .. } | Self::Restore { exists: false, .. }
        )
    }

    /// The new definition that the operation brings to the host.
    pub const fn define(&self) -> Option<&Define> {
        match self {
            Self::Create { define, .. }
            | Self::Clone { define, .. }
            | Self::Reconfigure { define, .. }
            | Self::SnapshotRestore { define, .. }
            | Self::Restore { define, .. } => Some(define),
            Self::Start { define, .. }
            | Self::Restart { define, .. }
            | Self::Backup {
                pause: Some(Pause { define, .. }),
                ..
            } => define.as_ref(),
            Self::SnapshotCreate { .. }
            | Self::SnapshotDelete { .. }
            | Self::Backup { pause: None, .. }
            | Self::Stop { .. }
            | Self::StopIdle { .. }
            | Self::Reset { .. }
            | Self::SetPaused { .. }
            | Self::Delete { .. }
            | Self::Autostart { .. } => None,
        }
    }

    /// How long the guest may take in the step `stop`, before its power is cut.
    pub const fn graceful(&self) -> Option<Millis> {
        match self {
            Self::Stop { graceful, .. }
            | Self::Restart { graceful, .. }
            | Self::Delete { graceful, .. }
            | Self::Backup {
                pause: Some(Pause { graceful, .. }),
                ..
            } => Some(*graceful),
            _ => None,
        }
    }

    pub const fn set_graceful(&mut self, time: Millis) {
        if let Self::Stop { graceful, .. }
        | Self::Restart { graceful, .. }
        | Self::Delete { graceful, .. }
        | Self::Backup {
            pause: Some(Pause { graceful, .. }),
            ..
        } = self
        {
            *graceful = time;
        }
    }

    /// The host is not to start the VM when it boots, whatever its spec says.
    pub const fn forget_autostart(&mut self) {
        match self {
            Self::Reconfigure { define, .. } => define.autostart = None,
            Self::Autostart { autostart, .. } => *autostart = None,
            _ => {}
        }
    }

    /// Another VM that must not change while the operation runs.
    pub const fn source(&self) -> Option<VmId> {
        match self {
            Self::Clone { source, .. } => Some(*source),
            _ => None,
        }
    }

    pub(crate) fn steps(&self) -> Vec<Step> {
        match self {
            Self::Create { vm, define, start }
            | Self::Clone {
                vm, define, start, ..
            } => {
                let undo = calls(remove(*vm, &define.volumes));
                let mut steps = define_steps(*vm, define, Some(undo), false);
                if *start {
                    steps.extend(start_steps(*vm));
                }
                steps
            }
            Self::Start { vm, define } => redefine(*vm, define.as_ref())
                .into_iter()
                .chain(start_steps(*vm))
                .collect(),
            Self::Stop { vm, graceful } => vec![stop_step(*vm, *graceful)],
            Self::StopIdle { vm, graceful, .. } => vec![
                step(Self::ASK, Task::Ask(Ask::default())),
                step("stop", Task::Leave(Leave::new(*vm, *graceful))),
            ],
            Self::Restart {
                vm,
                graceful,
                define,
            } => std::iter::once(stop_step(*vm, *graceful))
                .chain(redefine(*vm, define.as_ref()))
                .chain(start_steps(*vm))
                .collect(),
            Self::SetPaused {
                incarnation,
                paused,
                ..
            } => vec![step(
                if *paused { "pause" } else { "resume" },
                Task::Vmm(VmmCommand::SetPaused {
                    incarnation: *incarnation,
                    paused: *paused,
                }),
            )],
            Self::Reset { .. } => vec![step("reset", Task::Vmm(VmmCommand::Reset))],
            Self::Delete {
                vm,
                graceful,
                volumes,
            } => vec![
                stop_step(*vm, *graceful),
                step("remove", calls(remove(*vm, volumes))),
            ],
            Self::Reconfigure { vm, define } | Self::SnapshotRestore { vm, define, .. } => {
                redefine(*vm, Some(define))
            }
            Self::SnapshotCreate { vm, copies, .. } => {
                let copy = copies.iter().map(|disk| {
                    VolumeOp::Copy {
                        vm: *vm,
                        id: disk.id,
                        from: disk.from,
                        pool: disk.pool.clone(),
                    }
                    .into()
                });
                let undo = copies
                    .iter()
                    .map(|disk| VolumeOp::Remove { id: disk.id }.into());
                let detach = copies.iter().map(|disk| {
                    VolumeOp::Detach {
                        vm: *vm,
                        id: disk.id,
                    }
                    .into()
                });
                // Retrying a copy expects the new file to belong to the VM. Seal the
                // snapshot under the host account only after every copy is journaled.
                vec![
                    Step {
                        undo: Some(calls(undo)),
                        ..step("volumes", calls(copy))
                    },
                    step("detach", calls(detach)),
                ]
            }
            Self::SnapshotDelete { volumes, .. } => {
                let remove = volumes.iter().map(|&id| VolumeOp::Remove { id }.into());
                vec![step("remove", calls(remove))]
            }
            Self::Autostart { vm, autostart } => {
                let (vm, autostart) = (*vm, *autostart);
                let set = CoreRequest::SetAutostart { vm, autostart };
                vec![step(Self::AUTOSTART, calls([set.into()]))]
            }
            Self::Backup { vm, pause, .. } => backup_steps(*vm, pause.as_ref()),
            Self::Restore {
                vm, define, exists, ..
            } => restore_steps(*vm, define, *exists),
        }
    }
}

/// The VM exists, so a failure takes back at most what is new.
fn redefine(vm: VmId, define: Option<&Define>) -> Vec<Step> {
    define.map_or_else(Vec::new, |define| {
        let undo = define.undo && !define.volumes.is_empty();
        let undo = undo.then(|| calls(take_back(vm, &define.volumes)));
        define_steps(vm, define, undo, true)
    })
}

/// The VM is down for no longer than it takes to read its disks: what was stored is checked while it
/// runs again.
fn backup_steps(vm: VmId, pause: Option<&Pause>) -> Vec<Step> {
    let mut steps = Vec::new();
    if let Some(Pause { graceful, .. }) = pause {
        steps.push(Step {
            // A backup that fails must not leave a VM down that ran.
            undo: Some(Task::Start(Start::new(vm))),
            undone_late: true,
            ..stop_step(vm, *graceful)
        });
    }
    let give_up = || Some(Task::Errand(Errand::GiveUp));
    steps.push(Step {
        undo: give_up(),
        undone_late: true,
        ..step(VmOp::READ, Task::Errand(Errand::Take))
    });
    let check = Step {
        undo: give_up(),
        on_failure: OnFailure::UndoThis,
        ..step("check", Task::Errand(Errand::Check))
    };
    if let Some(Pause { define, .. }) = pause {
        steps.extend(redefine(vm, define.as_ref()).into_iter().map(|step| Step {
            // The VM ran, and its next start gives up what this one could not.
            on_failure: match step.name {
                "drop" => OnFailure::GoOn,
                _ => step.on_failure,
            },
            ..step
        }));
        let [start, bring_up] = start_steps(vm);
        steps.extend([start, check, bring_up]);
    } else {
        steps.push(check);
    }
    steps
}

fn restore_steps(vm: VmId, define: &Define, exists: bool) -> Vec<Step> {
    let mut steps = if exists {
        redefine(vm, Some(define))
    } else {
        let undo = calls(remove(vm, &define.volumes));
        define_steps(vm, define, Some(undo), false)
    };
    let apply = steps.iter().position(|step| step.name == "apply");
    let apply = apply.unwrap_or(steps.len());
    let write = step(VmOp::WRITE, Task::Errand(Errand::Fill));
    steps.insert(apply, write);
    if exists {
        // They belong to the project before the VM lets go of them.
        let keep = Step {
            on_failure: OnFailure::UndoThis,
            ..step("keep", Task::Errand(Errand::Keep))
        };
        steps.insert(apply + 2, keep);
    }
    steps
}

/// `undo` removes a new VM altogether. One that `exists` goes on with its new launch file.
fn define_steps(vm: VmId, define: &Define, undo: Option<Task>, exists: bool) -> Vec<Step> {
    let own = define.volumes.clone();
    let mut steps = vec![
        step("image", Task::Prepare(Prepare::new(&define.images))),
        Step {
            action: Action::Volumes { vm, own },
            undo,
            ..step("volumes", calls([]))
        },
        Step {
            action: Action::Apply {
                autostart: define.autostart,
            },
            commits: exists,
            ..step("apply", calls([]))
        },
    ];
    if !define.drop.is_empty() {
        steps.push(Step {
            on_failure: OnFailure::UndoThis,
            ..step("drop", calls(take_back(vm, &define.drop)))
        });
    }
    steps
}

fn calls(requests: impl IntoIterator<Item = HostRequest>) -> Task {
    Task::Calls(Calls::new(requests))
}

fn step(name: &'static str, task: Task) -> Step {
    Step {
        name,
        action: Action::Run(task),
        undo: None,
        on_failure: OnFailure::UndoAll,
        commits: false,
        undone_late: false,
    }
}

fn stop_step(vm: VmId, graceful: Millis) -> Step {
    step("stop", Task::Down(Down::new(vm, graceful)))
}

/// A VM that does not come up stays defined, so its owner can look at it and try again.
fn start_steps(vm: VmId) -> [Step; 2] {
    [
        ("start", Task::Start(Start::new(vm))),
        ("bringup", Task::Up(Up::new(vm))),
    ]
    .map(|(name, task)| Step {
        undo: Some(Task::Abandon(Abandon::new(vm))),
        on_failure: OnFailure::UndoThis,
        ..step(name, task)
    })
}

fn take_back(vm: VmId, volumes: &[OwnVolume]) -> impl Iterator<Item = HostRequest> {
    volumes.iter().map(move |&OwnVolume { id, keep }| {
        HostRequest::from(if keep {
            VolumeOp::Detach { id, vm }
        } else {
            VolumeOp::Remove { id }
        })
    })
}

/// Everything the host keeps about a VM. The account goes last, because it names the owner of the
/// rest.
fn remove(vm: VmId, volumes: &[OwnVolume]) -> Vec<HostRequest> {
    take_back(vm, volumes)
        .chain([CoreRequest::Forget { vm }.into()])
        .collect()
}
