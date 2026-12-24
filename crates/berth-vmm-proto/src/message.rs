use berth_caps::{BackendId, CapReport};
use berth_types::{Epoch, Incarnation, Millis, SemVer, VmId};
use serde::{Deserialize, Serialize};

use crate::{Ack, BackendError, CmdId, Observed, VmmCommand, VmmEvent};

pub const PROTO: ProtoVersion = ProtoVersion { major: 1, minor: 0 };

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtoVersion {
    pub major: u16,
    pub minor: u16,
}

/// Identifies one run of a VMM process, such as systemd's InvocationID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InstanceId(pub String);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToBackend {
    Hello {
        proto: ProtoVersion,
        client: String,
    },
    /// Must come before the proxy forwards anything a guest sends.
    GuestPolicy {
        incarnation: Incarnation,
        self_enabled: bool,
    },
    Cmd {
        id: CmdId,
        vm: VmId,
        /// Relative, because the two ends do not share a clock.
        timeout: Option<Millis>,
        cmd: VmmCommand,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum FromBackend {
    Hello {
        proto: ProtoVersion,
        endpoint: String,
        backend: BackendBuild,
        hosting: Hosting,
        report: CapReport,
        vms: Vec<VmSummary>,
    },
    Ack {
        id: CmdId,
        result: Result<Ack, BackendError>,
    },
    Event {
        vm: VmId,
        epoch: Epoch,
        seq: u64,
        event: VmmEvent,
    },
    /// One HTTP/1.1 connection from the guest, already filtered; its descriptor rides with the
    /// frame. Sent with [`crate::FrameKind::GuestRequest`].
    GuestRequest { conn: u64 },
    /// Connections that the filter turned away. At most one frame per second and reason.
    GuestRefused {
        reason: GuestRefusal,
        method: String,
        path_prefix: String,
        count: u32,
    },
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
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackendBuild {
    pub id: BackendId,
    pub version: SemVer,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VmSummary {
    pub vm: VmId,
    pub instance: InstanceId,
    pub observed: Option<Observed>,
}

/// Where the translator runs, which decides what dies with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Hosting {
    PerVmProxy,
    /// Tests and the fake backend only.
    InProcess,
}
