use berth_types::{AgentHello, ExecRequest, GuestMetadata, GuestReport, Incarnation};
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
