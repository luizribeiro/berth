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
    /// `None` if the agent cannot tell, which is not the same as nobody. Older agents never can.
    #[serde(default)]
    pub activity: Option<GuestActivity>,
}

/// Whether somebody needs the guest, as far as its logind knows. The host stops a VM that nobody uses,
/// and learns no more about people than it takes to decide that.
#[doc(alias = "agent.activity")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestActivity {
    /// The serial console does not count. It may log somebody in by itself, and the host sees whether
    /// anybody types there.
    pub logged_in: bool,
    /// Something asks to put off an idle stop or a shutdown, as `systemd-inhibit` does.
    pub inhibited: bool,
}

crate::keyed_enum!(
    /// What shows that somebody uses a VM. CPU time and other traffic do not, because every guest has
    /// some of both when nobody is there.
    VmUse {
        /// A command, a login or a connection to a port that goes through roost is open.
        Stream => "stream",
        /// Somebody typed on the serial console.
        Console => "console",
        /// Somebody exchanged data with a port that the host forwards to the guest.
        Port => "port",
        /// Somebody is logged in to the guest.
        Login => "login",
        /// Something in the guest asks to put off an idle stop or a shutdown.
        Inhibitor => "inhibitor",
        /// The guest asked for something that a grant gives it, or waits for it.
        Grant => "grant",
        /// Somebody changed the VM or its power.
        Change => "change",
        Unknown => "unknown",
    } else Unknown
);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NicReport {
    pub name: String,
    pub mac: Mac,
    pub addresses: Vec<String>,
}

/// A guest can have enough processes to exceed a control frame.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessSnapshot {
    #[serde(deserialize_with = "boot_id")]
    pub boot_id: String,
    pub uptime_ms: u64,
    pub truncated: bool,
    #[serde(deserialize_with = "bounded_processes")]
    pub processes: Vec<GuestProcess>,
}

impl ProcessSnapshot {
    pub const MAX: usize = 1024;
}

fn boot_id<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let id = String::deserialize(d)?;
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(serde::de::Error::custom("invalid boot id"));
    }
    Ok(id)
}

fn bounded_processes<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<GuestProcess>, D::Error> {
    let processes = Vec::<GuestProcess>::deserialize(d)?;
    if processes.len() > ProcessSnapshot::MAX {
        return Err(serde::de::Error::custom("too many guest processes"));
    }
    Ok(processes)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct GuestProcess {
    pub pid: u32,
    pub ppid: u32,
    pub uid: u32,
    #[serde(deserialize_with = "process_name")]
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub name: String,
    /// Together with the PID, identifies a process during this boot.
    pub start_ticks: u64,
    pub cpu_usec: u64,
    pub rss_bytes: u64,
}

/// A guest controls both the name and its encoding, even when its kernel limits comm to 16 bytes.
fn process_name<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(String::deserialize(d)?
        .chars()
        .take(32)
        .map(|ch| {
            if ch.is_ascii_graphic() || ch == ' ' {
                ch
            } else {
                '?'
            }
        })
        .collect())
}
