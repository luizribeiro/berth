use berth_types::{BackupId, Name, NodeId, ObjectId, OperationId, UnixMillis, VmId};
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};

use crate::{Kind, Payload, PayloadKind, Problem, payload};

/// Something that takes a while. The VM's host owns it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Operation {
    pub id: OperationId,
    /// Where to ask about it.
    pub node: NodeId,
    pub vm: Option<VmId>,
    /// The backup that it makes or restores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<BackupId>,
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
    Pause => "pause",
    Resume => "resume",
    Delete => "delete",
    Clone => "clone",
    Reconfigure => "reconfigure",
    SnapshotCreate => "snapshot-create",
    SnapshotRestore => "snapshot-restore",
    SnapshotDelete => "snapshot-delete",
    Backup => "backup",
    Restore => "restore",
    Unknown => "unknown",
} else Unknown);

berth_types::keyed_enum!(OpState {
    Running => "running",
    Succeeded => "succeeded",
    Failed => "failed",
    Unknown => "unknown",
} else Unknown);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Step {
    pub name: String,
    pub state: OpState,
    pub started_at: UnixMillis,
    pub finished_at: Option<UnixMillis>,
    /// When berth stops waiting for the guest, and cuts its power. Only for steps that wait for one.
    pub gives_up_at: Option<UnixMillis>,
    /// Only for steps that move a known amount of data.
    pub progress: Option<Progress>,
}

/// In bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub done: u64,
    pub total: Option<u64>,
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

berth_types::keyed_enum!(EventAction {
    Created => "created",
    Updated => "updated",
    Deleted => "deleted",
    Status => "status",
    Unknown => "unknown",
} else Unknown);
