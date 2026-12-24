use std::collections::BTreeSet;

use berth_caps::{Cap, Rejections, Unavailability};
use berth_types::Millis;
use serde::{Deserialize, Serialize};

use crate::{CmdId, ExitInfo, RunClass};

/// Clients branch on `kind` and `retry` only, never on the message or the native error.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
#[serde(deny_unknown_fields)]
pub struct BackendError {
    pub kind: ErrorKind,
    pub retry: Retry,
    pub native: Option<Box<NativeError>>,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorKind {
    Rejected(Rejections),
    Unsupported(Cap),
    Unavailable {
        cap: Cap,
        why: Unavailability,
    },
    Conflict {
        state: RunClass,
        valid_in: BTreeSet<RunClass>,
    },
    Busy {
        cmd: CmdId,
    },
    ResourceExhausted(String),
    ControlLost,
    /// The effect may or may not have happened: probe, then decide.
    Indeterminate,
    /// The effect may still happen.
    Timeout(Phase),
    GuestUnresponsive,
    VmmExited(ExitInfo),
    /// A malformed native reply. The VMM must be treated as hostile.
    Protocol(String),
    Native,
    Bug(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Bringup,
    Stop,
    Command,
    Stream,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
pub enum Retry {
    Never,
    Safe,
    AfterProbe,
    After(Millis),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeError {
    pub system: String,
    pub class: String,
    pub description: String,
}
