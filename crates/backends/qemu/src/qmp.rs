use berth_translate::{Codec, CodecError};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The answer about every block device of a large VM is a tenth of this.
const MAX_MESSAGE: usize = 1 << 20;

/// One message from QEMU. Untrusted: a guest that escaped into QEMU can send anything.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QmpIn {
    Greeting {
        version: Value,
    },
    Return {
        id: Option<u64>,
        value: Value,
    },
    Error {
        id: Option<u64>,
        class: String,
        description: String,
    },
    Event {
        name: String,
        data: Value,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QmpOut {
    pub id: u64,
    pub execute: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub arguments: Value,
}

impl QmpOut {
    pub(crate) fn new(execute: &str) -> Self {
        Self::with(execute, Value::Null)
    }

    pub(crate) fn with(execute: &str, arguments: Value) -> Self {
        Self {
            id: 0,
            execute: execute.to_owned(),
            arguments,
        }
    }
}

#[derive(Debug, Default)]
pub struct QmpCodec {
    pending: Vec<u8>,
}

impl Codec for QmpCodec {
    type In = QmpIn;
    type Out = QmpOut;

    fn decode(&mut self, bytes: &[u8], out: &mut Vec<QmpIn>) -> Result<(), CodecError> {
        for part in bytes.split_inclusive(|byte| *byte == b'\n') {
            if self.pending.len() + part.len() > MAX_MESSAGE {
                return Err(CodecError::TooLarge);
            }
            self.pending.extend_from_slice(part);
            if part.ends_with(b"\n") {
                let line = std::mem::take(&mut self.pending);
                if !line.trim_ascii().is_empty() {
                    out.push(message(&line)?);
                }
            }
        }
        Ok(())
    }

    fn encode(&mut self, msg: &QmpOut, buf: &mut Vec<u8>) {
        if let Ok(json) = serde_json::to_vec(msg) {
            buf.extend(json);
            buf.push(b'\n');
        }
    }
}

fn message(line: &[u8]) -> Result<QmpIn, CodecError> {
    let malformed = |what: &str| CodecError::Malformed(what.to_owned());
    let mut fields: Map<String, Value> =
        serde_json::from_slice(line).map_err(|error| CodecError::Malformed(error.to_string()))?;
    let id = match fields.remove("id") {
        None => None,
        Some(id) => Some(
            id.as_u64()
                .ok_or_else(|| malformed("an id that nobody sent"))?,
        ),
    };
    if let Some(mut greeting) = fields.remove("QMP") {
        let version = greeting.get_mut("version").map(Value::take);
        let version = version.unwrap_or_default();
        return Ok(QmpIn::Greeting { version });
    }
    if let Some(value) = fields.remove("return") {
        return Ok(QmpIn::Return { id, value });
    }
    if let Some(error) = fields.remove("error") {
        let text = |name: &str| error.get(name)?.as_str().map(str::to_owned);
        return Ok(QmpIn::Error {
            id,
            class: text("class").ok_or_else(|| malformed("an error without a class"))?,
            description: text("desc").unwrap_or_default(),
        });
    }
    match fields.remove("event") {
        Some(Value::String(name)) => Ok(QmpIn::Event {
            name,
            data: fields.remove("data").unwrap_or_default(),
        }),
        _ => Err(malformed("neither a reply nor an event")),
    }
}
