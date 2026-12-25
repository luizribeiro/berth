use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayloadKind {
    Empty,
    Json,
    /// Raw bytes of any length.
    Bytes,
    /// One JSON document per line, until the client leaves.
    Ndjson,
    /// The connection becomes a WebSocket.
    Upgrade,
}

/// The server refuses a longer JSON body before it parses it.
pub const MAX_JSON_BODY: usize = 1 << 20;

/// The body of a request or a reply.
pub trait Payload {
    const KIND: PayloadKind = PayloadKind::Json;

    /// Whether it has a whole object, as somebody who reads that object gets it.
    const HAS_OBJECT: bool = false;

    fn schema(generator: &mut SchemaGenerator) -> Option<Schema>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoBody;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bytes;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Upgrade;

macro_rules! raw_payload {
    ($($type:ident => $kind:ident),*) => {
        $(impl Payload for $type {
            const KIND: PayloadKind = PayloadKind::$kind;

            fn schema(_: &mut SchemaGenerator) -> Option<Schema> {
                None
            }
        })*
    };
}

raw_payload!(NoBody => Empty, Bytes => Bytes, Upgrade => Upgrade);

pub(crate) fn json_schema<T: JsonSchema>(generator: &mut SchemaGenerator) -> Option<Schema> {
    Some(generator.subschema_for::<T>())
}

macro_rules! json_payload {
    ($($type:ty),* $(,)?) => {
        $(impl $crate::Payload for $type {
            fn schema(
                generator: &mut schemars::SchemaGenerator,
            ) -> Option<schemars::Schema> {
                $crate::payload::json_schema::<Self>(generator)
            }
        })*
    };
}
pub(crate) use json_payload;

mod fleet_core {
    use berth_auth::Signed;
    use berth_fleet_core::{
        CommitReply, OutcomeReply, QuoteReply, QuoteRequest, ReserveReply, ReserveRequest, VmRecord,
    };

    json_payload!(
        CommitReply,
        OutcomeReply,
        QuoteReply,
        QuoteRequest,
        ReserveReply,
        ReserveRequest,
        Signed<VmRecord>,
    );
}

impl Payload for serde_json::Value {
    fn schema(_: &mut SchemaGenerator) -> Option<Schema> {
        None
    }
}
