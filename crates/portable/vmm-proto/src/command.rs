use roost_caps::Cap;
use roost_types::{DeviceSlot, ExecRequest, GiB, GuestMetadata, Incarnation};
use serde::{Deserialize, Serialize};

use crate::{Phase, wire};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CmdId(pub u64);

/// Hands out command ids. An endpoint repeats its old reply to an id that it has seen, and it outlives
/// its clients, so every client process starts at a random number.
#[derive(Debug)]
pub struct CmdIds(u64);

impl CmdIds {
    pub const fn starting_at(random: u64) -> Self {
        Self(random)
    }

    pub const fn allocate(&mut self) -> CmdId {
        self.0 = self.0.wrapping_add(1);
        CmdId(self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StreamId(pub u32);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum VmmCommand {
    /// Makes the guest of a freshly started VMM run.
    #[doc(alias = "lifecycle.bringup")]
    Bringup,
    /// Asks for the state of the VM. An `Observed` event answers it, then `Ack::Done`.
    #[doc(alias = "lifecycle.probe")]
    Probe,
    Pause,
    Resume,
    /// A delayed request must never reach a replacement guest or clear a fault.
    SetPaused {
        incarnation: Incarnation,
        paused: bool,
    },
    /// Space may have returned after the guest was stopped for another reason.
    RetryDisk {
        incarnation: Incarnation,
        disk: DeviceSlot,
    },
    /// The guest runs afterwards, also when it was paused.
    Reset,
    Stop(StopMode),
    OpenStream {
        stream: StreamId,
        kind: StreamKind,
    },
    CloseStream {
        stream: StreamId,
    },
    #[doc(alias = "lifecycle.stats")]
    QueryStats,
    /// Lets a disk have at least this size. No disk ever gets smaller.
    GrowDisk {
        disk: DeviceSlot,
        size: GiB,
    },
    /// Stops waiting for a command. What it asked for may still happen.
    Cancel {
        cmd: CmdId,
    },
    Agent(AgentCommand),
    #[serde(other, deserialize_with = "wire::ignored")]
    Unknown,
}

/// For the agent in the guest. The proxy speaks to it, so nobody else reads its frames.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum AgentCommand {
    /// `Ack::Done` means that the guest agreed, not that it is down.
    Shutdown {
        reboot: bool,
    },
    /// The same without a reboot, if nobody needs the guest. Its agent looks at that last, because the
    /// host hears of a login up to half a minute later.
    ShutdownIfUnused,
    /// Answered by [`crate::AgentEvent::Report`], then `Ack::Done`.
    Report,
    Processes,
    SetMetadata(GuestMetadata),
    #[serde(other, deserialize_with = "wire::ignored")]
    Unknown,
}

/// Killing is a signal from the host, never a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopMode {
    /// Presses the power button. `Ack::Done` means pressed, and a guest may ignore it.
    Acpi,
    /// Ends the VMM, whatever the guest does.
    #[doc(alias = "lifecycle.quit")]
    Quit,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum StreamKind {
    Serial {
        port: u8,
        /// Replays up to this many bytes of earlier output first.
        replay: u32,
    },
    /// Carries the frames of [`crate::encode_exec`].
    Exec(ExecRequest),
    /// To 127.0.0.1 inside the guest.
    Connect { port: u16 },
    /// Has no wire form: a client that could dial any vsock port could speak to the guest's agent in
    /// the proxy's place.
    #[serde(skip)]
    Vsock { port: u32 },
    #[serde(other, deserialize_with = "wire::ignored")]
    Unknown,
}

impl StreamKind {
    pub const fn needs(&self) -> Cap {
        match self {
            Self::Serial { .. } => Cap::SerialConsole,
            Self::Exec(_) | Self::Connect { .. } | Self::Vsock { .. } | Self::Unknown => {
                Cap::VsockChannel
            }
        }
    }
}

impl VmmCommand {
    /// The capability without which the command is `Unsupported`.
    pub const fn needs(&self) -> Option<Cap> {
        match self {
            Self::Pause | Self::Resume | Self::SetPaused { .. } | Self::RetryDisk { .. } => {
                Some(Cap::Pause)
            }
            Self::Reset => Some(Cap::Reset),
            Self::Stop(StopMode::Acpi) => Some(Cap::AcpiShutdown),
            Self::OpenStream { kind, .. } => Some(kind.needs()),
            Self::Agent(_) => Some(Cap::VsockChannel),
            Self::GrowDisk { .. } => Some(Cap::DiskGrow),
            Self::Bringup
            | Self::Probe
            | Self::Stop(StopMode::Quit | StopMode::Unknown)
            | Self::CloseStream { .. }
            | Self::QueryStats
            | Self::Cancel { .. }
            | Self::Unknown => None,
        }
    }

    /// Changes the state of the VMM, or something in it that two at a time could spoil: a VMM that
    /// is told a size takes it, also if it is smaller than what another command just asked for. Only
    /// one such command runs at a time.
    pub const fn is_lifecycle(&self) -> bool {
        matches!(
            self,
            Self::Bringup
                | Self::Pause
                | Self::Resume
                | Self::SetPaused { .. }
                | Self::RetryDisk { .. }
                | Self::Reset
                | Self::Stop(_)
                | Self::GrowDisk { .. }
        )
    }

    /// Needs the guest's agent.
    pub const fn is_for_agent(&self) -> bool {
        matches!(
            self,
            Self::Agent(_)
                | Self::OpenStream {
                    kind: StreamKind::Exec(_) | StreamKind::Connect { .. },
                    ..
                }
        )
    }

    pub const fn phase(&self) -> Phase {
        match self {
            Self::Bringup => Phase::Bringup,
            Self::Stop(_) => Phase::Stop,
            Self::OpenStream { .. } | Self::CloseStream { .. } => Phase::Stream,
            _ => Phase::Command,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Ack {
    Done,
    /// The VM already was in the requested state.
    NoChange,
    BroughtUp,
    /// The stream waits to be fetched, see [`crate::ToBackend::Fetch`].
    Stream(StreamId),
    Stats(VmStats),
    Processes(roost_types::ProcessSnapshot),
    #[serde(other, deserialize_with = "wire::ignored")]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VmStats {
    pub block_read_bytes: u64,
    pub block_written_bytes: u64,
}
