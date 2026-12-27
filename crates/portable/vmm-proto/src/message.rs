use roost_caps::{BackendId, CapSet, known};
use roost_types::{Epoch, Generation, Incarnation, Millis, VmId};
use serde::{Deserialize, Serialize};

use crate::{
    Ack, AgentCommand, BackendError, CloseReason, CmdId, GuestBudget, Message, StopMode, StreamId,
    VmmCommand, VmmEvent, clean, wire,
};

pub const PROTO: ProtoVersion = ProtoVersion { major: 2, minor: 2 };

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
    pub const fn processes(self) -> bool {
        self.major == PROTO.major && self.minor >= 2
    }

    pub const fn guarded_pause(self) -> bool {
        self.major == PROTO.major && self.minor >= 1
    }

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
    /// In place of `Hello`: everything after this frame, in both directions, belongs to what is
    /// fetched. The endpoint closes the connection if there is no such thing.
    Fetch {
        incarnation: Incarnation,
        what: Fetch,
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

/// What waits in the endpoint for a connection of its own. No descriptor ever travels, because its
/// sender would keep a duplicate, with which it can change the socket under whoever reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Fetch {
    /// After [`Ack::Stream`].
    Stream(StreamId),
    /// After [`FromBackend::GuestRequest`].
    Guest { conn: u64 },
    #[serde(other, deserialize_with = "wire::ignored")]
    Unknown,
}

/// An endpoint serves one client of each role at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ClientRole {
    /// roostd.
    Controller,
    /// roost-vmctl, which starts and stops the VM's units also when roostd is down.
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
                    | VmmCommand::GrowDisk { .. }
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
    /// One HTTP/1.1 connection from the guest, already filtered, waits to be fetched.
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
    #[serde(deserialize_with = "known")]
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
    /// From somebody in the guest who is not its agent.
    WithoutKey,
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

impl FromBackend {
    /// What waits to be fetched once the client has this message.
    pub const fn offer(&self) -> Option<Fetch> {
        match self {
            Self::GuestRequest { conn } => Some(Fetch::Guest { conn: *conn }),
            Self::Ack {
                result: Ok(Ack::Stream(stream)),
                ..
            } => Some(Fetch::Stream(*stream)),
            _ => None,
        }
    }
}

impl Message for ToBackend {
    fn is_known(&self) -> bool {
        *self != Self::Unknown
    }
}

impl Message for FromBackend {
    fn is_known(&self) -> bool {
        *self != Self::Unknown
    }
}
