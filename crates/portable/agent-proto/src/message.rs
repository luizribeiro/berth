//! On the control connection the agent first says `Hello`, then answers every request with one
//! `Done`, `Report`, `Processes` or `Error`, in order. After the host's `Hello`, `Ready` may come
//! at any time. On a stream connection the host sends one [`StreamOpen`] and the agent one
//! [`StreamAnswer`]; after that both send data frames, and [`roost_types::StreamControl`] as JSON
//! frames.
//!
//! - A command begins with `Started` and ends with `Exited`, which follows all of its output, but not
//!   what processes that it left behind write later. If the host hangs up before, the command's
//!   process group gets SIGHUP and a few seconds later SIGKILL.
//! - `Signal` and `Resize` arrive in order with `Stdin`, so they wait behind input that the command
//!   has not read. Hanging up does not wait.
//! - A connection to a port has `Stdin` frames to the guest and `Stdout` frames to the host. Each
//!   side says `StdinEof` when it has nothing more to send.
//!
//! The host closes a stream, after the last message that it expects. If the agent did, data that
//! is still on its way could be lost.
//!
//! The guest's image fixes the agent's version, so both sides must cope with messages that they do
//! not know: the agent answers them with `Unsupported`, and the host ignores them.

use roost_types::{AgentHello, ExecRequest, GuestMetadata, GuestReport, Incarnation};
use serde::{Deserialize, Deserializer, Serialize, de::IgnoredAny};

use crate::ApiKey;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
pub enum ToAgent {
    Hello {
        proto: u16,
        incarnation: Incarnation,
        /// For the agent and nobody else in the guest. It replaces the one before.
        api_key: ApiKey,
    },
    #[doc(alias = "agent.shutdown")]
    Shutdown {
        #[doc(alias = "agent.reboot")]
        reboot: bool,
    },
    /// Refused with [`AgentErrorCode::InUse`] if somebody is logged in or something inhibits it, and
    /// also if the guest cannot tell. A message of its own, because an agent that does not know it must
    /// not shut down.
    ShutdownIfUnused,
    Report,
    Processes,
    #[doc(alias = "agent.metadata")]
    Metadata(GuestMetadata),
    #[serde(other, deserialize_with = "ignored")]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
pub enum FromAgent {
    Hello(AgentHello),
    /// The guest finished booting.
    Ready,
    Done,
    Report(Box<GuestReport>),
    Processes(roost_types::ProcessSnapshot),
    Error(AgentError),
    #[serde(other, deserialize_with = "ignored")]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct AgentError {
    pub code: AgentErrorCode,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentErrorCode {
    /// This agent does not know the request.
    Unsupported,
    Invalid,
    /// No such command, user or directory.
    NotFound,
    PermissionDenied,
    /// Nothing listens on the port.
    ConnectionRefused,
    /// The guest's administrator does not allow it.
    Refused,
    /// Somebody needs the guest, or nobody can tell.
    InUse,
    #[serde(other)]
    Failed,
}

/// The first frame on [`crate::AGENT_STREAM_PORT`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
pub enum StreamOpen {
    #[doc(alias = "agent.exec")]
    Exec(ExecRequest),
    /// Connects to a port of 127.0.0.1 inside the guest.
    #[doc(alias = "agent.connect")]
    Connect { port: u16 },
    #[serde(other, deserialize_with = "ignored")]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
pub enum StreamAnswer {
    Open,
    Error(AgentError),
    #[serde(other, deserialize_with = "ignored")]
    Unknown,
}

fn ignored<'de, D: Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    IgnoredAny::deserialize(deserializer).map(drop)
}

#[cfg(test)]
mod tests {
    use std::fmt::Debug;

    use roost_types::{UnixMillis, VmId};
    use serde::de::DeserializeOwned;
    use serde_json::json;

    use super::*;

    fn round_trips<T: Serialize + DeserializeOwned + PartialEq + Debug>(
        message: &T,
        json: serde_json::Value,
    ) {
        assert_eq!(serde_json::to_value(message).unwrap(), json);
        assert_eq!(&serde_json::from_value::<T>(json).unwrap(), message);
    }

    #[test]
    fn messages_have_a_fixed_form() {
        round_trips(
            &ToAgent::Shutdown { reboot: true },
            json!({ "t": "shutdown", "c": { "reboot": true } }),
        );
        round_trips(&ToAgent::Report, json!({ "t": "report" }));
        let incarnation = Incarnation::new(UnixMillis(1), [1; 10]);
        round_trips(
            &ToAgent::Hello {
                proto: 1,
                incarnation,
                api_key: ApiKey::new([7; 32]),
            },
            json!({ "t": "hello", "c": {
                "proto": 1, "incarnation": incarnation, "api_key": vec![7; 32],
            } }),
        );
        round_trips(
            &FromAgent::Hello(AgentHello {
                proto: 1,
                version: "0.1.0".into(),
                boot_id: "b".into(),
            }),
            json!({ "t": "hello", "c": { "proto": 1, "version": "0.1.0", "boot_id": "b" } }),
        );
        round_trips(
            &StreamAnswer::Error(AgentError {
                code: AgentErrorCode::NotFound,
                message: "no such user".into(),
            }),
            json!({ "t": "error", "c": { "code": "not_found", "message": "no such user" } }),
        );
        round_trips(
            &StreamOpen::Connect { port: 22 },
            json!({ "t": "connect", "c": { "port": 22 } }),
        );
    }

    #[test]
    fn metadata_round_trips() {
        let message = ToAgent::Metadata(GuestMetadata {
            vm: VmId::new(UnixMillis(1), [7; 10]),
            name: "web-1".parse().unwrap(),
            hostname: Some("web".into()),
            ssh_authorized_keys: vec!["ssh-ed25519 AAAA".into()],
            user: None,
        });
        let json = serde_json::to_string(&message).unwrap();
        assert_eq!(serde_json::from_str::<ToAgent>(&json).unwrap(), message);
    }

    #[test]
    fn messages_of_another_version_are_recognised_as_unknown() {
        let newer = json!({ "t": "freeze", "c": { "lease_ms": 5000 } });
        assert_eq!(
            serde_json::from_value::<ToAgent>(newer.clone()).unwrap(),
            ToAgent::Unknown
        );
        assert_eq!(
            serde_json::from_value::<FromAgent>(newer.clone()).unwrap(),
            FromAgent::Unknown
        );
        assert_eq!(
            serde_json::from_value::<StreamOpen>(newer.clone()).unwrap(),
            StreamOpen::Unknown
        );
        assert_eq!(
            serde_json::from_value::<StreamAnswer>(newer).unwrap(),
            StreamAnswer::Unknown
        );
        assert_eq!(
            serde_json::from_value::<AgentErrorCode>(json!("out_of_cheese")).unwrap(),
            AgentErrorCode::Failed
        );
    }
}
