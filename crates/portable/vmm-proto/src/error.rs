use std::collections::BTreeSet;

use roost_caps::{Cap, Rejections, Unavailability};
use roost_types::Millis;
use serde::{Deserialize, Serialize};

use crate::{CmdId, ExitInfo, RunClass, wire};

/// Clients branch on `kind` and `retry` only, never on the message or the native error.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct BackendError {
    /// `Unknown` also when a newer release names something in it, such as a capability.
    #[serde(deserialize_with = "wire::error_kind")]
    pub kind: ErrorKind,
    pub retry: Retry,
    pub native: Option<Box<NativeError>>,
    #[serde(deserialize_with = "wire::text")]
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorKind {
    Rejected(Rejections),
    /// Permanent for this backend and platform.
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
    #[serde(deserialize_with = "wire::text")]
    ResourceExhausted(String),
    /// The command never reached the VMM.
    ControlLost,
    /// The effect may or may not have happened: probe, then decide.
    Indeterminate,
    /// The effect may still happen.
    Timeout(Phase),
    GuestUnresponsive,
    /// The endpoint will not do it for this client.
    Refused,
    /// The agent answered, and it was no.
    AgentRefused(AgentRefusal),
    VmmExited(ExitInfo),
    /// A malformed native reply. The VMM must be treated as hostile.
    Protocol,
    /// The VMM's own error, which `native` holds.
    Native,
    Bug,
    #[serde(other, deserialize_with = "wire::ignored")]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRefusal {
    /// The guest has no such command, user or directory.
    NotFound,
    /// The guest's rights or its administrator forbid it.
    NotAllowed,
    /// Somebody needs the guest, or nobody can tell.
    InUse,
    #[serde(other)]
    Other,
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
    After(Millis),
    /// Also stands for advice of a newer release, because a probe never does harm.
    #[serde(other, deserialize_with = "wire::ignored")]
    AfterProbe,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeError {
    #[serde(deserialize_with = "wire::text")]
    pub system: String,
    #[serde(deserialize_with = "wire::text")]
    pub class: String,
    #[serde(deserialize_with = "wire::text")]
    pub description: String,
}

/// One constructor per kind, so that a kind always comes with the same advice about retrying.
impl BackendError {
    fn new(kind: ErrorKind, retry: Retry, message: impl Into<String>) -> Self {
        Self {
            kind,
            retry,
            native: None,
            message: message.into(),
        }
    }

    pub fn unsupported(cap: Cap) -> Self {
        let message = cap.lack("the backend of this VM", None);
        Self::new(ErrorKind::Unsupported(cap), Retry::Never, message)
    }

    pub fn conflict(state: RunClass, valid_in: BTreeSet<RunClass>) -> Self {
        let message = format!("not possible while the VM is {state}");
        Self::new(
            ErrorKind::Conflict { state, valid_in },
            Retry::Never,
            message,
        )
    }

    pub fn busy(cmd: CmdId) -> Self {
        Self::new(
            ErrorKind::Busy { cmd },
            Retry::After(Millis(200)),
            "another command is running",
        )
    }

    pub fn exhausted(what: impl Into<String>) -> Self {
        let what = what.into();
        let message = format!("too many {what}");
        Self::new(
            ErrorKind::ResourceExhausted(what),
            Retry::After(Millis(1000)),
            message,
        )
    }

    pub fn control_lost() -> Self {
        Self::new(
            ErrorKind::ControlLost,
            Retry::Safe,
            "the VMM cannot be reached",
        )
    }

    pub fn indeterminate(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Indeterminate, Retry::AfterProbe, message)
    }

    pub fn timeout(phase: Phase) -> Self {
        Self::new(
            ErrorKind::Timeout(phase),
            Retry::AfterProbe,
            "the VM did not finish in time",
        )
    }

    pub fn guest_unresponsive(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::GuestUnresponsive, Retry::AfterProbe, message)
    }

    pub fn refused(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Refused, Retry::Never, message)
    }

    pub fn agent_refused(refusal: AgentRefusal, message: impl Into<String>) -> Self {
        Self::new(ErrorKind::AgentRefused(refusal), Retry::Never, message)
    }

    pub fn vmm_exited(exit: ExitInfo) -> Self {
        Self::new(ErrorKind::VmmExited(exit), Retry::Never, "the VMM ended")
    }

    pub fn protocol(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Protocol, Retry::AfterProbe, message)
    }

    pub fn native(error: NativeError) -> Self {
        let message = format!("the VMM refused: {}", error.description);
        Self {
            native: Some(Box::new(error)),
            ..Self::new(ErrorKind::Native, Retry::AfterProbe, message)
        }
    }

    pub fn bug(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Bug, Retry::Never, message)
    }
}
