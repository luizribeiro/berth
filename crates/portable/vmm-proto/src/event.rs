use std::collections::BTreeMap;

use roost_caps::{CapSet, known};
use roost_types::{DeviceSlot, GuestReport, Incarnation, MachineType, SemVer};
use serde::{Deserialize, Serialize};

use crate::{MAX_AGENT_TEXT, RunState, StopCause, StopMode, StreamId, clean, wire};

/// Events are hints; [`Observed`] is the truth, and always comes first after a connect.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum VmmEvent {
    Observed(Observed),
    State(RunState),
    Hint(Hint),
    /// Sent at most once. A client that connects later learns it from `Observed`.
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
    Ports(PortEvent),
    #[serde(other, deserialize_with = "wire::ignored")]
    Unknown,
}

/// Rebuilt by the proxy from what the guest's agent sent. Reading one caps its text and lists again,
/// because the proxy runs as the VM's account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum AgentEvent {
    /// It answers, and the guest may still be starting.
    Connected {
        #[serde(deserialize_with = "wire::agent_text")]
        version: String,
    },
    Ready {
        #[serde(deserialize_with = "wire::agent_text")]
        version: String,
        #[serde(deserialize_with = "wire::agent_text")]
        boot_id: String,
    },
    #[serde(deserialize_with = "wire::report")]
    Report(Box<GuestReport>),
    Lost {
        #[serde(deserialize_with = "wire::agent_text")]
        reason: String,
    },
    #[serde(other, deserialize_with = "wire::ignored")]
    Unknown,
}

impl AgentEvent {
    pub fn connected(version: &str) -> Self {
        Self::Connected {
            version: clean(version, MAX_AGENT_TEXT),
        }
    }

    pub fn ready(version: &str, boot_id: &str) -> Self {
        Self::Ready {
            version: clean(version, MAX_AGENT_TEXT),
            boot_id: clean(boot_id, MAX_AGENT_TEXT),
        }
    }

    pub fn report(mut report: GuestReport) -> Self {
        wire::clean_report(&mut report);
        Self::Report(Box::new(report))
    }

    pub fn lost(reason: &str) -> Self {
        Self::Lost {
            reason: clean(reason, MAX_AGENT_TEXT),
        }
    }
}

/// What is known about the ports that the host forwards to the guest. It says no time, because the
/// clock of the host can be set. Somebody uses them when a client hears so.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum PortEvent {
    /// The program between the VM and its network would see it if somebody used them. A client that
    /// connects later hears this as well, and until then has to take them for used.
    Watched,
    /// Use within 30 seconds after another is not told. passt probes a connection once it has been quiet
    /// for 30 to 60 seconds, which is use as well. So while one is open, two of these can be about 90
    /// seconds apart.
    Used,
    /// Somebody used them before the client was there, since this proxy began to watch. The client may
    /// have heard of it on an earlier connection.
    UsedBefore,
    #[serde(other, deserialize_with = "wire::ignored")]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observed {
    pub run: RunState,
    pub incarnation: Incarnation,
    /// Known once the VMM has said it.
    pub vmm_version: Option<SemVer>,
    pub machine: Option<MachineType>,
    #[serde(deserialize_with = "wire::list")]
    pub devices: Vec<DeviceSlot>,
    #[serde(deserialize_with = "known")]
    pub caps: CapSet,
    /// Console bytes dropped because a reader was too slow.
    #[serde(deserialize_with = "wire::map")]
    pub console_lost_bytes: BTreeMap<StreamId, u64>,
}

impl Observed {
    /// What an endpoint knows before the VMM has answered anything but its state.
    pub const fn new(run: RunState, incarnation: Incarnation) -> Self {
        Self {
            run,
            incarnation,
            vmm_version: None,
            machine: None,
            devices: Vec::new(),
            caps: CapSet::new(),
            console_lost_bytes: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Hint {
    GuestShutdown {
        guest_initiated: bool,
        #[serde(default, deserialize_with = "wire::optional_text")]
        reason: Option<String>,
    },
    /// The machine started again in the same VMM.
    #[doc(alias = "lifecycle.guest-reset")]
    Reset {
        guest_initiated: bool,
    },
    GuestPanicked {
        #[serde(default, deserialize_with = "wire::optional_text")]
        info: Option<String>,
    },
    Watchdog,
    BlockIoError {
        slot: DeviceSlot,
        no_space: bool,
    },
    VmmFault {
        #[serde(default, deserialize_with = "wire::optional_text")]
        detail: Option<String>,
    },
    /// A helper process of the VMM ended, and the VM goes on without it.
    #[doc(alias = "guest-channel.recovery")]
    SidecarExited {
        #[serde(deserialize_with = "wire::text")]
        role: String,
        code: Option<i32>,
    },
    /// The endpoint told the VMM to stop. For a guest whose agent was asked to shut it down, this says
    /// that its power button was pressed. The node needs it to tell the guest's own shutdown from that.
    HostStop {
        mode: StopMode,
    },
    #[serde(other, deserialize_with = "wire::ignored")]
    Unknown,
}

impl Hint {
    /// Why the VMM ended, if it ended after this and without a signal.
    pub fn cause(&self) -> Option<StopCause> {
        match self {
            Self::GuestShutdown {
                guest_initiated: true,
                ..
            } => Some(StopCause::GuestPoweroff),
            Self::GuestPanicked { info } => Some(StopCause::GuestPanic { info: info.clone() }),
            Self::Watchdog => Some(StopCause::WatchdogFired),
            Self::VmmFault { detail } => Some(StopCause::VmmFault {
                detail: detail.clone(),
            }),
            Self::HostStop {
                mode: StopMode::Quit,
            } => Some(StopCause::HostRequested {
                mode: StopMode::Quit,
            }),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum CloseReason {
    Requested,
    PeerClosed,
    Refused,
    TooSlow,
    #[serde(deserialize_with = "wire::text")]
    Io(String),
    #[serde(deserialize_with = "wire::text")]
    Protocol(String),
    #[serde(other, deserialize_with = "wire::ignored")]
    Unknown,
}
