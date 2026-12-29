use std::{collections::BTreeSet, fmt};

use roost_types::DeviceSlot;
use serde::{Deserialize, Serialize};

use crate::{Hint, StopMode, StreamKind, VmmCommand, wire};

/// The state of one VMM process. A restarted VM is a new one, with a new incarnation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum RunState {
    /// The VMM is up and the guest has not run yet.
    Created,
    Running,
    Paused {
        reason: PauseReason,
    },
    Stopping {
        mode: StopMode,
    },
    Exited {
        cause: StopCause,
    },
    /// Control was lost. Only an `Observed` or `Exited` event leaves this state.
    #[serde(other, deserialize_with = "wire::ignored")]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RunClass {
    Created,
    Running,
    Paused,
    Stopping,
    Exited,
    #[serde(other)]
    Unknown,
}

impl fmt::Display for RunClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Created => "created",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Stopping => "stopping",
            Self::Exited => "exited",
            Self::Unknown => "unknown",
        })
    }
}

/// What a state means for a command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Run,
    /// The VM already is where the command would bring it.
    NoChange,
    Conflict {
        valid_in: BTreeSet<RunClass>,
    },
    /// Nobody knows the state, so the command must wait for an `Observed`.
    Wait,
}

impl RunState {
    pub const fn class(&self) -> RunClass {
        match self {
            Self::Created => RunClass::Created,
            Self::Running => RunClass::Running,
            Self::Paused { .. } => RunClass::Paused,
            Self::Stopping { .. } => RunClass::Stopping,
            Self::Exited { .. } => RunClass::Exited,
            Self::Unknown => RunClass::Unknown,
        }
    }

    /// The one table of which command is legal when. Endpoints, backends and the model share it.
    pub fn verdict(&self, command: &VmmCommand) -> Verdict {
        use Verdict::{NoChange, Run};

        let conflict = |valid_in: &[RunClass]| Verdict::Conflict {
            valid_in: valid_in.iter().copied().collect(),
        };
        if matches!(
            command,
            VmmCommand::Cancel { .. } | VmmCommand::CloseStream { .. }
        ) {
            return Run;
        }
        if *self == Self::Unknown {
            return Verdict::Wait;
        }
        let exited = matches!(self, Self::Exited { .. });
        match command {
            VmmCommand::Bringup => match self {
                Self::Created => Run,
                Self::Running | Self::Paused { .. } => NoChange,
                _ => conflict(&[RunClass::Created]),
            },
            VmmCommand::SetPaused { paused, .. } => match self {
                Self::Running if *paused => Run,
                Self::Paused {
                    reason: PauseReason::User,
                } if !paused => Run,
                Self::Running
                | Self::Paused {
                    reason: PauseReason::User,
                } => NoChange,
                Self::Paused { .. } => conflict(&[]),
                _ => conflict(&[RunClass::Running, RunClass::Paused]),
            },
            VmmCommand::RetryDisk { disk, .. } => match self {
                Self::Paused {
                    reason: PauseReason::IoError(slot),
                } if slot == disk => Run,
                Self::Paused { .. } => conflict(&[]),
                _ => conflict(&[RunClass::Paused]),
            },
            VmmCommand::Pause => match self {
                Self::Running => Run,
                Self::Paused { .. } => NoChange,
                _ => conflict(&[RunClass::Running]),
            },
            VmmCommand::Resume => match self {
                Self::Created => Run,
                Self::Running => NoChange,
                Self::Paused {
                    reason: PauseReason::NeedsReset,
                } => conflict(&[]),
                Self::Paused { .. } => Run,
                _ => conflict(&[RunClass::Created, RunClass::Paused]),
            },
            VmmCommand::Reset => match self {
                Self::Running
                | Self::Paused { .. }
                | Self::Stopping {
                    mode: StopMode::Acpi,
                } => Run,
                _ => conflict(&[RunClass::Running, RunClass::Paused]),
            },
            VmmCommand::Stop(StopMode::Acpi) => match self {
                // A guest that is still booting misses the first press, so a second one is real.
                Self::Running
                | Self::Stopping {
                    mode: StopMode::Acpi,
                }
                | Self::Paused {
                    reason: PauseReason::GuestSuspended,
                } => Run,
                Self::Stopping { .. } | Self::Exited { .. } => NoChange,
                _ => conflict(&[RunClass::Running]),
            },
            VmmCommand::Stop(StopMode::Quit) => match self {
                Self::Stopping {
                    mode: StopMode::Quit,
                }
                | Self::Exited { .. } => NoChange,
                _ => Run,
            },
            VmmCommand::OpenStream {
                kind: StreamKind::Serial { .. },
                ..
            }
            | VmmCommand::QueryStats
            | VmmCommand::GrowDisk { .. }
                if exited =>
            {
                conflict(&[
                    RunClass::Created,
                    RunClass::Running,
                    RunClass::Paused,
                    RunClass::Stopping,
                ])
            }
            command if command.is_for_agent() => match self {
                Self::Running | Self::Stopping { .. } => Run,
                _ => conflict(&[RunClass::Running, RunClass::Stopping]),
            },
            _ => Run,
        }
    }

    /// Where the VMM is once the command succeeded in this state. `None`: where it was.
    pub const fn after(&self, command: &VmmCommand) -> Option<Self> {
        match command {
            VmmCommand::Bringup
            | VmmCommand::Resume
            | VmmCommand::Reset
            | VmmCommand::SetPaused { paused: false, .. }
            | VmmCommand::RetryDisk { .. } => Some(Self::Running),
            VmmCommand::Pause | VmmCommand::SetPaused { paused: true, .. } => Some(Self::Paused {
                reason: PauseReason::User,
            }),
            VmmCommand::Stop(mode) => Some(Self::Stopping { mode: *mode }),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum PauseReason {
    User,
    IoError(DeviceSlot),
    Watchdog,
    GuestSuspended,
    /// The VMM lives but the guest is dead until a reset.
    NeedsReset,
    #[serde(other, deserialize_with = "wire::ignored")]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum StopCause {
    GuestPoweroff,
    GuestReset,
    GuestPanic {
        #[serde(default, deserialize_with = "wire::optional_text")]
        info: Option<String>,
    },
    WatchdogFired,
    HostRequested {
        mode: StopMode,
    },
    #[doc(alias = "stop.cause.killed")]
    Killed {
        signal: i32,
    },
    VmmCrashed {
        code: Option<i32>,
        signal: Option<i32>,
    },
    OomKilled,
    LaunchFailed {
        stage: LaunchStage,
    },
    HostShutdown,
    VmmFault {
        #[serde(default, deserialize_with = "wire::optional_text")]
        detail: Option<String>,
    },
    SidecarExited {
        #[serde(deserialize_with = "wire::text")]
        role: String,
    },
    /// The backend cannot tell these apart, and says so.
    Indistinguishable(BTreeSet<StopCauseKind>),
    #[serde(other, deserialize_with = "wire::ignored")]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum StopCauseKind {
    GuestPoweroff,
    GuestReset,
    GuestPanic,
    WatchdogFired,
    HostRequested,
    Killed,
    VmmCrashed,
    OomKilled,
    LaunchFailed,
    HostShutdown,
    VmmFault,
    SidecarExited,
    Indistinguishable,
    #[serde(other)]
    Unknown,
}

impl StopCause {
    pub const fn kind(&self) -> StopCauseKind {
        match self {
            Self::GuestPoweroff => StopCauseKind::GuestPoweroff,
            Self::GuestReset => StopCauseKind::GuestReset,
            Self::GuestPanic { .. } => StopCauseKind::GuestPanic,
            Self::WatchdogFired => StopCauseKind::WatchdogFired,
            Self::HostRequested { .. } => StopCauseKind::HostRequested,
            Self::Killed { .. } => StopCauseKind::Killed,
            Self::VmmCrashed { .. } => StopCauseKind::VmmCrashed,
            Self::OomKilled => StopCauseKind::OomKilled,
            Self::LaunchFailed { .. } => StopCauseKind::LaunchFailed,
            Self::HostShutdown => StopCauseKind::HostShutdown,
            Self::VmmFault { .. } => StopCauseKind::VmmFault,
            Self::SidecarExited { .. } => StopCauseKind::SidecarExited,
            Self::Indistinguishable(_) => StopCauseKind::Indistinguishable,
            Self::Unknown => StopCauseKind::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchStage {
    Launcher,
    Exec,
    Bringup,
    #[serde(other)]
    Unknown,
}

/// How the VMM's process ended, as systemd saw it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExitInfo {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub oom: bool,
}

impl ExitInfo {
    /// The cause when the exit alone tells it. `None`: ask the backend, which knows its hints.
    pub const fn cause(&self) -> Option<StopCause> {
        const SIGINT: i32 = 2;
        const SIGKILL: i32 = 9;
        const SIGTERM: i32 = 15;
        if self.oom {
            return Some(StopCause::OomKilled);
        }
        match self.signal {
            Some(signal @ (SIGINT | SIGKILL | SIGTERM)) => Some(StopCause::Killed { signal }),
            Some(_) => Some(StopCause::VmmCrashed {
                code: self.code,
                signal: self.signal,
            }),
            None => None,
        }
    }

    /// The cause as far as the exit and the hints before it tell, the last one first.
    pub fn explain(&self, hints: &[Hint]) -> StopCause {
        self.cause()
            .or_else(|| hints.iter().rev().find_map(Hint::cause))
            .unwrap_or_else(|| match self.code {
                Some(0) => StopCause::Indistinguishable(
                    [
                        StopCauseKind::GuestPoweroff,
                        StopCauseKind::GuestReset,
                        StopCauseKind::GuestPanic,
                        StopCauseKind::HostRequested,
                    ]
                    .into(),
                ),
                code => StopCause::VmmCrashed { code, signal: None },
            })
    }
}

#[cfg(test)]
mod tests {
    use roost_types::GiB;

    use super::*;
    use crate::{AgentCommand, CmdId, StreamId};

    fn states() -> Vec<RunState> {
        vec![
            RunState::Created,
            RunState::Running,
            RunState::Paused {
                reason: PauseReason::User,
            },
            RunState::Paused {
                reason: PauseReason::NeedsReset,
            },
            RunState::Paused {
                reason: PauseReason::GuestSuspended,
            },
            RunState::Stopping {
                mode: StopMode::Acpi,
            },
            RunState::Stopping {
                mode: StopMode::Quit,
            },
            RunState::Exited {
                cause: StopCause::GuestPoweroff,
            },
            RunState::Unknown,
        ]
    }

    fn row(command: &VmmCommand) -> String {
        states()
            .iter()
            .map(|state| match state.verdict(command) {
                Verdict::Run => 'R',
                Verdict::NoChange => '=',
                Verdict::Conflict { valid_in } => {
                    assert!(!valid_in.contains(&state.class()), "{state:?} {command:?}");
                    '-'
                }
                Verdict::Wait => '?',
            })
            .collect()
    }

    #[test]
    fn fault_and_user_pauses_cannot_clear_each_other() {
        let incarnation = roost_types::Incarnation::new(roost_types::UnixMillis(1), [2; 10]);
        let disk = "disk-root".parse::<roost_types::DeviceSlot>().unwrap();
        let fault = RunState::Paused {
            reason: PauseReason::IoError(disk.clone()),
        };
        for paused in [false, true] {
            assert!(matches!(
                fault.verdict(&VmmCommand::SetPaused {
                    incarnation,
                    paused
                }),
                Verdict::Conflict { .. }
            ));
        }
        let retry = VmmCommand::RetryDisk { incarnation, disk };
        assert_eq!(fault.verdict(&retry), Verdict::Run);
        let other = RunState::Paused {
            reason: PauseReason::IoError("disk-data".parse().unwrap()),
        };
        assert!(matches!(other.verdict(&retry), Verdict::Conflict { .. }));
    }

    #[test]
    fn the_table_of_legal_commands() {
        let incarnation = roost_types::Incarnation::new(roost_types::UnixMillis(1), [2; 10]);
        let stream = StreamId(1);
        let serial = StreamKind::Serial { port: 0, replay: 0 };
        // Created, Running, Paused: User, NeedsReset, GuestSuspended, Stopping: Acpi, Quit, Exited,
        // Unknown.
        for (command, expected) in [
            (VmmCommand::Bringup, "R====---?"),
            (VmmCommand::Probe, "RRRRRRRR?"),
            (
                VmmCommand::SetPaused {
                    incarnation,
                    paused: true,
                },
                "-R=-----?",
            ),
            (
                VmmCommand::SetPaused {
                    incarnation,
                    paused: false,
                },
                "-=R-----?",
            ),
            (
                VmmCommand::RetryDisk {
                    incarnation,
                    disk: "disk-root".parse().unwrap(),
                },
                "--------?",
            ),
            (VmmCommand::Pause, "-R===---?"),
            (VmmCommand::Resume, "R=R-R---?"),
            (VmmCommand::Reset, "-RRRRR--?"),
            (VmmCommand::Stop(StopMode::Acpi), "-R--RR==?"),
            (VmmCommand::Stop(StopMode::Quit), "RRRRRR==?"),
            (VmmCommand::QueryStats, "RRRRRRR-?"),
            (
                VmmCommand::GrowDisk {
                    disk: "disk-root".parse().unwrap(),
                    size: GiB(20),
                },
                "RRRRRRR-?",
            ),
            (
                VmmCommand::OpenStream {
                    stream,
                    kind: serial,
                },
                "RRRRRRR-?",
            ),
            (
                VmmCommand::OpenStream {
                    stream,
                    kind: StreamKind::Connect { port: 22 },
                },
                "-R---RR-?",
            ),
            (VmmCommand::Agent(AgentCommand::Report), "-R---RR-?"),
            (VmmCommand::CloseStream { stream }, "RRRRRRRRR"),
            (VmmCommand::Cancel { cmd: CmdId(1) }, "RRRRRRRRR"),
        ] {
            assert_eq!(row(&command), expected, "{command:?}");
        }
    }

    #[test]
    fn a_command_that_succeeded_would_change_nothing_again() {
        let commands = [
            VmmCommand::Bringup,
            VmmCommand::Pause,
            VmmCommand::Resume,
            VmmCommand::Stop(StopMode::Quit),
        ];
        for command in commands {
            for state in states() {
                if state.verdict(&command) == Verdict::Run {
                    let next = state.after(&command).unwrap();
                    assert_eq!(next.verdict(&command), Verdict::NoChange, "{command:?}");
                }
            }
        }
    }

    #[test]
    fn an_exit_names_its_cause_only_when_it_is_certain() {
        let exit = |code, signal, oom| ExitInfo { code, signal, oom }.cause();
        assert_eq!(exit(Some(0), None, false), None);
        assert_eq!(exit(Some(1), None, false), None);
        assert_eq!(
            exit(None, Some(9), false),
            Some(StopCause::Killed { signal: 9 })
        );
        assert_eq!(exit(None, Some(9), true), Some(StopCause::OomKilled));
        assert_eq!(
            exit(None, Some(11), false).map(|cause| cause.kind()),
            Some(StopCauseKind::VmmCrashed)
        );
    }

    #[test]
    fn the_last_hint_that_explains_an_exit_counts() {
        let exit = |code| ExitInfo {
            code: Some(code),
            ..ExitInfo::default()
        };
        let quit = Hint::HostStop {
            mode: StopMode::Quit,
        };
        let poweroff = Hint::GuestShutdown {
            guest_initiated: true,
            reason: None,
        };
        let pressed = Hint::HostStop {
            mode: StopMode::Acpi,
        };
        let explain = |hints: &[Hint]| exit(0).explain(hints).kind();
        assert_eq!(
            explain(&[poweroff.clone(), quit.clone()]),
            StopCauseKind::HostRequested
        );
        assert_eq!(
            explain(&[quit, poweroff, pressed.clone()]),
            StopCauseKind::GuestPoweroff
        );
        assert_eq!(explain(&[pressed]), StopCauseKind::Indistinguishable);
        assert_eq!(exit(1).explain(&[]).kind(), StopCauseKind::VmmCrashed);
        let killed = ExitInfo {
            signal: Some(9),
            ..ExitInfo::default()
        };
        assert_eq!(
            killed.explain(&[Hint::Watchdog]).kind(),
            StopCauseKind::Killed
        );
    }
}
