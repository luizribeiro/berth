use berth_types::{Name, OperationId, UnixMillis, VmId};
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};

use crate::{Kind, Payload, PayloadKind, Problem, payload};

/// Something that takes a while. The VM's host owns it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Operation {
    pub id: OperationId,
    pub vm: Option<VmId>,
    pub kind: OpKind,
    pub state: OpState,
    pub error: Option<Problem>,
    pub steps: Vec<Step>,
    pub created_at: UnixMillis,
    pub finished_at: Option<UnixMillis>,
}

payload::json_payload!(Operation);

berth_types::keyed_enum!(OpKind {
    Create => "create",
    Start => "start",
    Stop => "stop",
    Restart => "restart",
    Reset => "reset",
    Delete => "delete",
    Clone => "clone",
    Reconfigure => "reconfigure",
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum OpState {
    Running,
    Succeeded,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Step {
    pub name: String,
    pub state: OpState,
    pub started_at: UnixMillis,
    pub finished_at: Option<UnixMillis>,
}

/// One line of `GET /v1/events`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Event {
    pub seq: u64,
    pub at: UnixMillis,
    pub kind: Kind,
    pub action: EventAction,
    pub id: String,
    pub name: Option<Name>,
    pub project: Option<Name>,
    pub message: String,
}

impl Payload for Event {
    const KIND: PayloadKind = PayloadKind::Ndjson;

    fn schema(generator: &mut SchemaGenerator) -> Option<Schema> {
        payload::json_schema::<Self>(generator)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EventAction {
    Created,
    Updated,
    Deleted,
    Status,
}
