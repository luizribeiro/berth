use std::collections::{BTreeMap, BTreeSet};

use roost_types::{Arch, Generation, Incarnation, MiB, RuntimeId, UnixMillis, VmId};
use serde::{Deserialize, Serialize};

use crate::BundleProgram;

pub type HostResult = Result<HostReply, HostRefusal>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostReply {
    Hello {
        proto: u16,
        mode: HostMode,
        version: String,
    },
    Facts(HostFactsRaw),
    Volume(VolumeReply),
    /// The account that a VM's processes run as.
    Uid(u32),
    Done,
    Units(Vec<UnitState>),
    Exit(Option<ExitRecord>),
    /// `None` if there is none, or if it is damaged.
    Applied(Option<Generation>),
    Console(Option<ConsoleLog>),
}

/// At most 1 MiB. Whatever the guest and its VMM made of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleLog {
    pub incarnation: Incarnation,
    pub output: Vec<u8>,
}

/// Whether roost runs as one user, or as a system service with accounts of its own.
#[doc(alias = "node.system-mode")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HostMode {
    User,
    System,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostFactsRaw {
    pub arch: Arch,
    pub kernel: String,
    pub kvm: bool,
    /// Whether the host is itself a virtual machine. Only x86 processors say it.
    pub virtual_machine: Option<bool>,
    /// KVM lets a guest run VMs of its own.
    pub nesting: bool,
    /// The service manager can give each unit its part of the CPUs.
    pub weighs_cpus: bool,
    pub cpu_vendor: String,
    /// What people call the processor.
    pub cpu_name: String,
    /// As the kernel lists them.
    pub cpu_features: BTreeSet<String>,
    pub cpu_threads: u16,
    pub memory: MiB,
    /// The current bundle, for the launch of a new generation.
    pub runtime: RuntimeId,
    /// Where the programs of the current bundle are.
    pub programs: BTreeMap<BundleProgram, String>,
    /// The directory with what installs the guest agent, if the current bundle has it.
    pub guest_agent: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VolumeReply {
    Created { bytes: u64 },
    Usage { total: u64, used: u64, free: u64 },
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActiveState {
    Inactive,
    Activating,
    Active,
    Deactivating,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitState {
    pub vm: VmId,
    pub vmm: ActiveState,
    pub proxy: ActiveState,
    pub net: ActiveState,
    /// What the launcher last started. Zero before the first start.
    pub generation: Generation,
    pub incarnation: Option<Incarnation>,
    /// Why the host cannot tell which run of the VM this is.
    pub damage: Option<String>,
}

pub const EXIT_VERSION: u16 = 1;

/// Written by `roost-vmctl cleanup` when a VMM exits, with or without roostd, and only from what
/// systemd says.
///
/// A VM keeps the proxy that it was started with, so one of an earlier version may have to read what
/// a later `roost-vmctl` wrote. A new version may therefore only add fields after the last one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitRecord {
    pub incarnation: Incarnation,
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub oom: bool,
    pub at: UnixMillis,
    /// Absent if the VMM ended before anybody asked for it, or if nobody could write it down.
    pub stop: Option<StopStep>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ExitError {
    #[error("it is damaged")]
    Damaged,
    #[error("it has version {0}, and this roost knows version {EXIT_VERSION}")]
    Version(u16),
}

impl ExitRecord {
    pub fn to_bytes(&self) -> Result<Vec<u8>, postcard::Error> {
        postcard::to_stdvec(&(EXIT_VERSION, self))
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ExitError> {
        let (version, record) =
            postcard::take_from_bytes::<u16>(bytes).map_err(|_| ExitError::Damaged)?;
        let unreadable = match version {
            EXIT_VERSION => ExitError::Damaged,
            _ => ExitError::Version(version),
        };
        let read = postcard::take_from_bytes::<Self>(record).ok();
        let known = read.filter(|(_, rest)| match version {
            EXIT_VERSION => rest.is_empty(),
            _ => version > EXIT_VERSION,
        });
        known.map(|(record, _)| record).ok_or(unreadable)
    }
}

/// The last thing that `roost-vmctl stop` did. The VMM ends the same way after each of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StopStep {
    /// The guest was asked.
    Asked,
    /// The VMM was told to quit, whatever the guest was doing.
    Quit,
    /// The same, because the guest was asked and did not end in time.
    GaveUp,
    Kill,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct HostRefusal {
    pub kind: RefusalKind,
    pub message: String,
}

impl ActiveState {
    /// No process of the unit is left, and none is on its way.
    pub const fn is_down(self) -> bool {
        matches!(self, Self::Inactive | Self::Failed)
    }
}

impl HostRefusal {
    pub fn new(kind: RefusalKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RefusalKind {
    Invalid,
    NotOwned,
    Exists,
    Missing,
    Busy,
    NoSpace,
    DigestMismatch,
    Unsupported,
    /// Sent to the roost-privd that serves the other half.
    WrongInstance,
    Io,
    Internal,
}
