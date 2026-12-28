use roost_types::{Name, ObjectId, UnixMillis};
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};

use crate::{EventQuery, Kind, NoBody, NoPath, Payload, PayloadKind, declare::ops, payload};

ops! {
    target: Vm, runs_on: Local, guests: Never;

    /// Follow changes as they happen
    EVENT_WATCH: "event.watch" Get "/v1/events"
        (NoPath, EventQuery, NoBody) -> Event
        { requires: VmRead }
}

/// One line of `GET /v1/events`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    pub seq: u64,
    pub at: UnixMillis,
    pub kind: Kind,
    pub action: EventAction,
    pub id: String,
    pub name: Option<Name>,
    pub project: Option<Name>,
    /// Which project of that name it was: a later one may be somebody else's.
    pub project_id: Option<ObjectId>,
    pub message: String,
}

impl Payload for Event {
    const KIND: PayloadKind = PayloadKind::Ndjson;

    fn schema(generator: &mut SchemaGenerator) -> Option<Schema> {
        payload::json_schema::<Self>(generator)
    }
}

roost_types::keyed_enum!(EventAction {
    Created => "created",
    Updated => "updated",
    Deleted => "deleted",
    Status => "status",
    Unknown => "unknown",
} else Unknown);
