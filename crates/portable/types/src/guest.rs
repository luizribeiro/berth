//! What the host and the agent in a guest tell each other about the guest. Both sides ignore fields
//! they do not know, because an image may hold an agent that is older or newer than its host.

use serde::{Deserialize, Serialize};

use crate::{Arch, LoginName, Mac, MiB, Name, VmId};

/// Given to the guest by the host. Never contains a secret.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestMetadata {
    pub vm: VmId,
    pub name: Name,
    pub hostname: Option<String>,
    pub ssh_authorized_keys: Vec<String>,
    pub user: Option<Name>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentHello {
    pub proto: u16,
    pub version: String,
    pub boot_id: String,
}

/// Every string in it was written by the guest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Who logs in if the host names nobody. The host's SSH keys are for that user then.
    #[serde(default)]
    pub login: Option<LoginName>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NicReport {
    pub name: String,
    pub mac: Mac,
    pub addresses: Vec<String>,
}
