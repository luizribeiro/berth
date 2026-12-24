use berth_types::GuestMetadata;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CmdId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StreamId(pub u32);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum VmmCommand {
    /// Makes the guest of a freshly started VMM run.
    Bringup,
    /// Answered by an `Observed` event, then `Ack::Done`.
    Probe,
    Pause,
    Resume,
    Reset,
    Stop(StopMode),
    OpenStream {
        stream: StreamId,
        kind: StreamKind,
    },
    CloseStream {
        stream: StreamId,
    },
    QueryStats,
    Cancel {
        cmd: CmdId,
    },
    Agent(AgentCommand),
}

/// For the agent in the guest. The proxy speaks to it, so nobody else reads what it answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum AgentCommand {
    Shutdown {
        reboot: bool,
    },
    /// Answered by [`crate::AgentEvent::Report`].
    Report,
    SetMetadata(GuestMetadata),
}

/// Killing is a signal from the host, never a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopMode {
    Acpi,
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum StreamKind {
    Serial { port: u8 },
    Vsock { port: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Ack {
    Done,
    /// The VM already was in the requested state.
    NoChange,
    BroughtUp,
    Stream(StreamEnd),
    Stats(VmStats),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum StreamEnd {
    /// The descriptor with this index among those attached to the frame.
    Fd { index: u8 },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VmStats {
    pub block_read_bytes: u64,
    pub block_written_bytes: u64,
}
