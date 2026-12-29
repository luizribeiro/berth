use roost_fleet_core::is_recipient;
use roost_spec::code;
use roost_types::Name;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{NoStatus, Resource, declare::collection, validate::validate};

pub type BackupKey = Resource<BackupKeySpec, NoStatus>;

collection! {
    BackupKey(BackupKeySpec, PutRequest),
    id: "backup.key", path: "/v1/backup-keys", manifest: backup_keys as "backupKeys",
    target: Fleet, guests: Never,
    read: (FleetRead, Local), write: (FleetModify, Home),
    BACKUP_KEY_LIST: "List the recovery keys, as far as the fleet knows them",
    BACKUP_KEY_GET: "Show the public half of a recovery key",
    BACKUP_KEY_PUT: "Create or replace a recovery key; later backups open with it",
    BACKUP_KEY_DELETE: "Take back a recovery key; it still opens earlier backups",
}

validate! {
    BackupKeySpec: |key, issues| {
        if !is_recipient(&key.recipient) {
            let message = "must be the public half of a key for backups, which begins with age1pq1";
            issues.add("recipient", code::INVALID, message);
        }
    }
}

/// The public half of a key that opens backups. The other half never reaches a node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BackupKeySpec {
    /// Begins with `age1pq1`.
    pub recipient: String,
    /// Opens only the backups of this project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<Name>,
}
