use std::collections::BTreeMap;

use berth_types::{Arch, Incarnation, Mac, MiB, Name, VmId};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToAgent {
    Hello {
        proto: u16,
        incarnation: Incarnation,
    },
    Shutdown {
        reboot: bool,
    },
    Report,
    Metadata(GuestMetadata),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FromAgent {
    Hello(AgentHello),
    /// The guest finished booting.
    Ready,
    Report(Box<GuestReport>),
    Error {
        code: String,
        message: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentHello {
    pub proto: u16,
    pub version: String,
    pub boot_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestReport {
    pub agent: AgentHello,
    pub arch: Arch,
    pub kernel: String,
    pub hostname: String,
    pub machine_id: String,
    pub uptime_ms: u64,
    pub cpus: u16,
    pub memory: MiB,
    pub nics: Vec<NicReport>,
    pub disk_serials: Vec<String>,
    pub smbios_uuid: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NicReport {
    pub name: String,
    pub mac: Mac,
    pub addresses: Vec<String>,
}

/// Given to the guest by the host. Never contains a secret.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestMetadata {
    pub vm: VmId,
    pub name: Name,
    pub hostname: Option<String>,
    pub ssh_authorized_keys: Vec<String>,
    pub user: Option<Name>,
}

/// The first frame on [`crate::AGENT_STREAM_PORT`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamOpen {
    Exec(ExecRequest),
    /// To 127.0.0.1 inside the guest.
    Connect {
        port: u16,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub pty: Option<PtySize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PtySize {
    pub cols: u16,
    pub rows: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamControl {
    Started {
        pid: u32,
    },
    Resize(PtySize),
    Signal(i32),
    StdinEof,
    Exited {
        code: Option<i32>,
        signal: Option<i32>,
    },
}
