use berth_caps::{BackendId, CapSet, known_caps};
use berth_types::{Epoch, Generation, Incarnation, Millis, VmId};
use serde::{Deserialize, Serialize};

use crate::{
    Ack, AgentCommand, BackendError, CloseReason, CmdId, FrameKind, GuestBudget, Message, StopMode,
    VmmCommand, VmmEvent, clean, wire,
};

pub const PROTO: ProtoVersion = ProtoVersion { major: 1, minor: 0 };

/// Commands that may wait for an answer at the same time.
pub const MAX_PENDING: usize = 64;

/// Longest method and path that a [`GuestRefused`] reports.
const MAX_METHOD: usize = 16;
const MAX_PATH_PREFIX: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtoVersion {
    pub major: u16,
    pub minor: u16,
}

impl ProtoVersion {
    /// Minor versions only add messages, which the other side recognises as unknown.
    pub const fn understands(self, other: Self) -> bool {
        self.major == other.major
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToBackend {
    /// The first message of a client.
    Hello {
        proto: ProtoVersion,
        client: ClientRole,
    },
    /// Until this comes from the controller, nothing that a guest sends is forwarded.
    GuestPolicy(GuestPolicy),
    Cmd {
        id: CmdId,
        vm: VmId,
        /// Relative, because the two ends do not share a clock.
        timeout: Option<Millis>,
        cmd: VmmCommand,
    },
    #[serde(other, deserialize_with = "wire::ignored")]
    Unknown,
}

/// An endpoint serves one client of each role at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ClientRole {
    /// berthd.
    Controller,
    /// berth-vmctl, which starts and stops the VM's units also when berthd is down.
    Vmctl,
    #[serde(other)]
    Unknown,
}

impl ClientRole {
    pub const fn may(self, command: &VmmCommand) -> bool {
        match self {
            Self::Controller => true,
            Self::Vmctl => matches!(
                command,
                VmmCommand::Bringup
                    | VmmCommand::Probe
                    | VmmCommand::Stop(StopMode::Acpi | StopMode::Quit)
                    | VmmCommand::Agent(AgentCommand::Shutdown { reboot: false })
                    | VmmCommand::Cancel { .. }
            ),
            Self::Unknown => false,
        }
    }
}

/// Holds for one incarnation, so a policy that arrives late never opens the next run of the VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestPolicy {
    pub incarnation: Incarnation,
    /// Whether the guest may use the API at all.
    pub self_enabled: bool,
    pub budget: GuestBudget,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum FromBackend {
    /// Answers the client's `Hello`.
    Hello(EndpointHello),
    Ack {
        id: CmdId,
        result: Result<Ack, BackendError>,
    },
    Event {
        vm: VmId,
        /// Grows with every client that attaches.
        epoch: Epoch,
        /// 1, 2, 3 and so on within an epoch.
        seq: u64,
        event: VmmEvent,
    },
    /// One HTTP/1.1 connection from the guest, already filtered; its descriptor rides with the
    /// frame. Sent with [`crate::FrameKind::GuestRequest`].
    GuestRequest {
        conn: u64,
    },
    GuestRefused(GuestRefused),
    /// The last message before the endpoint closes the connection.
    Closing {
        reason: CloseReason,
    },
    #[serde(other, deserialize_with = "wire::ignored")]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointHello {
    pub proto: ProtoVersion,
    /// The program and its version, for people.
    #[serde(deserialize_with = "wire::text")]
    pub endpoint: String,
    pub backend: BackendId,
    pub hosting: Hosting,
    pub vm: VmId,
    pub generation: Generation,
    pub incarnation: Incarnation,
    /// What this instance can do. Other commands are `Unsupported`.
    #[serde(deserialize_with = "known_caps")]
    pub caps: CapSet,
}

/// Requests from the guest that the proxy did not forward. At most one per second and reason.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestRefused {
    pub reason: GuestRefusal,
    #[serde(deserialize_with = "wire::text")]
    pub method: String,
    #[serde(deserialize_with = "wire::text")]
    pub path_prefix: String,
    /// How many such requests this stands for. The method and path are those of the first.
    pub count: u32,
}

impl GuestRefused {
    /// Leaves out the query, which may hold a secret.
    pub fn new(reason: GuestRefusal, method: &str, target: &str, count: u32) -> Self {
        let path = target.split(['?', '#']).next().unwrap_or_default();
        Self {
            reason,
            method: clean(method, MAX_METHOD),
            path_prefix: clean(path, MAX_PATH_PREFIX),
            count,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum GuestRefusal {
    Malformed,
    RefusedHeader,
    TooLarge,
    TooManyConnections,
    OverBudget,
    #[serde(other)]
    Unknown,
}

/// Where the translator runs, which decides what dies with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Hosting {
    PerVmProxy,
    /// Tests and the fake backend only.
    InProcess,
    #[serde(other)]
    Unknown,
}

impl Message for ToBackend {
    fn frame(&self) -> Option<(FrameKind, u8)> {
        match self {
            Self::Unknown => None,
            _ => Some((FrameKind::Message, 0)),
        }
    }
}

impl Message for FromBackend {
    fn frame(&self) -> Option<(FrameKind, u8)> {
        match self {
            Self::Unknown => None,
            Self::GuestRequest { .. } => Some((FrameKind::GuestRequest, 1)),
            Self::Ack {
                result: Ok(Ack::Stream(_)),
                ..
            } => Some((FrameKind::Message, 1)),
            _ => Some((FrameKind::Message, 0)),
        }
    }
}
