use berth_translate::{Codec, CodecError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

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
    pub arguments: Value,
}

/// Newline-delimited JSON.
#[derive(Debug, Default)]
pub struct QmpCodec {
    pending: Vec<u8>,
}

impl Codec for QmpCodec {
    type In = QmpIn;
    type Out = QmpOut;

    fn decode(&mut self, bytes: &[u8], _out: &mut Vec<QmpIn>) -> Result<(), CodecError> {
        self.pending.extend_from_slice(bytes);
        todo!()
    }

    fn encode(&mut self, _msg: &QmpOut, _buf: &mut Vec<u8>) {
        todo!()
    }
}
