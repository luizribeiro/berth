use roost_types::{BackupId, NodeId, OperationId, UnixMillis, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    List, ListQuery, NoBody, NoPath, OperationPath, OperationQuery, Problem, declare::ops, payload,
};

ops! {
    target: Operation, runs_on: Host, guests: Granted;

    /// List recent operations
    OPERATION_LIST: "operation.list" Get "/v1/operations"
        (NoPath, ListQuery, NoBody) -> List<Operation>
        { requires: OperationRead, runs_on: Fanout }

    /// Show an operation
    OPERATION_GET: "operation.get" Get "/v1/operations/{operation}"
        (OperationPath, OperationQuery, NoBody) -> Operation
        { requires: OperationRead }
}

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

roost_types::keyed_enum!(OpKind {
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

roost_types::keyed_enum!(OpState {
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
    /// When Roost stops waiting for the guest and cuts its power. Only for steps that wait for one.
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
