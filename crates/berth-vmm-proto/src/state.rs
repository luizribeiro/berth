use std::collections::BTreeSet;

use berth_types::DeviceSlot;
use serde::{Deserialize, Serialize};

use crate::StopMode;

/// The state of one VMM instance. A restarted VM is a new instance.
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
    /// Control was lost. Only an `Observed` event leaves this state.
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
    Unknown,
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
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum StopCause {
    GuestPoweroff,
    GuestReset,
    GuestPanic {
        info: Option<String>,
    },
    WatchdogFired,
    HostRequested {
        mode: StopMode,
    },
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
        detail: Option<String>,
    },
    SidecarExited {
        role: String,
    },
    /// The backend cannot tell these apart, and says so.
    Indistinguishable(BTreeSet<StopCause>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchStage {
    Launcher,
    Exec,
    Bringup,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExitInfo {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}
