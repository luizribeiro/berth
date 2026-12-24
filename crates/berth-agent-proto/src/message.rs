use berth_types::{Arch, ExecRequest, Incarnation, Mac, MiB, Name, VmId};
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
