use std::collections::BTreeMap;

use berth_caps::CapSet;
use berth_types::{DeviceSlot, GuestReport, MachineType, SemVer};
use serde::{Deserialize, Serialize};

use crate::{InstanceId, RunState, StopCause, StreamId};

/// Events are hints; [`Observed`] is the truth, and always comes first after a connect.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum VmmEvent {
    Observed(Observed),
    State(RunState),
    Hint(Hint),
    /// Sent exactly once per instance.
    Exited {
        cause: StopCause,
    },
    StreamClosed {
        stream: StreamId,
        reason: CloseReason,
    },
    ControlLost {
        reason: CloseReason,
    },
    Agent(AgentEvent),
}

/// Rebuilt by the proxy from what the guest sent, with every string cut to
/// [`MAX_AGENT_STRING`] bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum AgentEvent {
    Ready { version: String, boot_id: String },
    Report(Box<GuestReport>),
    Lost { reason: String },
}

pub const MAX_AGENT_STRING: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observed {
    pub run: RunState,
    pub instance: InstanceId,
    pub vmm_version: SemVer,
    pub machine: Option<MachineType>,
    pub devices: Vec<DeviceSlot>,
    pub instance_caps: CapSet,
    /// Console bytes dropped because a reader was too slow.
    pub console_lost_bytes: BTreeMap<StreamId, u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Hint {
    GuestShutdown {
        guest_initiated: bool,
        reason: Option<String>,
    },
    Reset {
        guest_initiated: bool,
    },
    GuestPanicked {
        info: Option<String>,
    },
    Watchdog,
    BlockIoError {
        slot: DeviceSlot,
        no_space: bool,
    },
    VmmFault {
        detail: Option<String>,
    },
    SidecarExited {
        role: String,
        code: Option<i32>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum CloseReason {
    Requested,
    PeerClosed,
    Refused,
    TooSlow,
    Io(String),
    Protocol(String),
}
