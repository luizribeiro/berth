use berth_auth::SignedPayload;
use berth_types::{BackupId, UnixMillis};
use serde::{Deserialize, Serialize};

/// A node that is to restore a backup says to whom its key may be encrypted. It has the other half,
/// so whoever passes the key on learns nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupDoor {
    pub backup: BackupId,
    pub recipient: String,
    pub not_after: UnixMillis,
}

impl SignedPayload for BackupDoor {
    const DOMAIN: &'static str = "berth/backup-door/v1";
    const MAX_LEN: usize = 4 << 10;
}
