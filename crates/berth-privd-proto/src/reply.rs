use std::collections::BTreeMap;

use berth_types::{Arch, Generation, Incarnation, MiB, UnixMillis, VmId};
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
    Done,
    Units(Vec<UnitState>),
    Exit(Option<ExitRecord>),
}

/// Whether berth runs as one user, or as a system service with accounts of its own.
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
    pub nested: bool,
    pub cpu_vendor: String,
    pub cpu_model: String,
    pub cpu_threads: u16,
    pub memory: MiB,
    pub programs: BTreeMap<BundleProgram, String>,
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
    pub generation: Generation,
    pub incarnation: Incarnation,
    /// systemd's InvocationID of the VMM unit.
    pub invocation: String,
}

/// Written by `berth-vmctl cleanup` when a VMM exits, with or without berthd.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitRecord {
    pub incarnation: Incarnation,
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub oom: bool,
    /// The proxy's hint log, uninterpreted.
    pub hints: Vec<u8>,
    pub at: UnixMillis,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct HostRefusal {
    pub kind: RefusalKind,
    pub message: String,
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
    Io,
    Internal,
}
