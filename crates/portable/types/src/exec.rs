use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, de::IgnoredAny};

/// A command to run in a guest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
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
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PtySize {
    pub cols: u16,
    pub rows: u16,
}

/// The first byte of every binary WebSocket message on console, exec and connect, of every exec frame
/// of a proxy, and the kind of every frame on a stream of the guest's agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum StreamChannel {
    Stdin = 0,
    Stdout = 1,
    Stderr = 2,
    /// A [`StreamControl`] as JSON.
    Control = 3,
}

impl StreamChannel {
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Stdin),
            1 => Some(Self::Stdout),
            2 => Some(Self::Stderr),
            3 => Some(Self::Control),
            _ => None,
        }
    }
}

/// Everything on an exec stream that is not data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(
    tag = "t",
    content = "c",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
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
    /// Of another release, which the reader skips.
    #[serde(other, deserialize_with = "ignored")]
    Unknown,
}

fn ignored<'de, D: Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    IgnoredAny::deserialize(deserializer).map(drop)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn channels_parse_from_their_own_byte_only() {
        for channel in [
            StreamChannel::Stdin,
            StreamChannel::Stdout,
            StreamChannel::Stderr,
            StreamChannel::Control,
        ] {
            assert_eq!(StreamChannel::from_byte(channel as u8), Some(channel));
        }
        assert_eq!(StreamChannel::from_byte(4), None);
    }

    #[test]
    fn control_messages_have_a_fixed_form() {
        for (message, json) in [
            (
                StreamControl::Resize(PtySize { cols: 80, rows: 24 }),
                json!({ "t": "resize", "c": { "cols": 80, "rows": 24 } }),
            ),
            (StreamControl::StdinEof, json!({ "t": "stdinEof" })),
        ] {
            assert_eq!(serde_json::to_value(&message).unwrap(), json);
            assert_eq!(
                serde_json::from_value::<StreamControl>(json).unwrap(),
                message
            );
        }
        let newer = json!({ "t": "detach", "c": { "keep": true } });
        assert_eq!(
            serde_json::from_value::<StreamControl>(newer).unwrap(),
            StreamControl::Unknown
        );
    }
}
