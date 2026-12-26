use berth_types::Name;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{NoStatus, Resource};

pub type BackupKey = Resource<BackupKeySpec, NoStatus>;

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
