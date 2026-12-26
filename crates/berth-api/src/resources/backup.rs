use std::collections::BTreeMap;

use berth_auth::Signed;
use berth_backup_core::{BackupDoor, LeftOut, Manifest, SavedIdentity};
use berth_fleet_core::{Membership, Roster};
use berth_spec::VmSpec;
use berth_types::{BackupId, Bytes64, FleetId, HowTaken, Labels, Name, NodeId, UnixMillis, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{NoStatus, Resource, payload::json_payload};

berth_types::keyed_enum!(
    /// What this fleet knows of the node that made a backup.
    BackupOrigin {
        Member => "member",
        /// It has left the fleet since.
        Former => "former",
        /// The backup is dated later than the day on which its node was removed.
        AfterRemoval => "afterRemoval",
        /// It says that it is of this fleet, which never had that node.
        Stranger => "stranger",
        OtherFleet => "otherFleet",
        Unknown => "unknown",
    } else Unknown
);

impl BackupOrigin {
    pub fn of(roster: &Roster, manifest: &Manifest) -> Self {
        if manifest.fleet != roster.fleet_id() {
            return Self::OtherFleet;
        }
        match roster.membership(&manifest.node) {
            Membership::Member => Self::Member,
            Membership::Left(Some(at)) if manifest.taken_at > at => Self::AfterRemoval,
            Membership::Left(_) => Self::Former,
            Membership::Never => Self::Stranger,
        }
    }

    /// Why anybody who can write to the disk may have put the backup there.
    pub fn doubt(self) -> Option<&'static str> {
        match self {
            Self::Member | Self::Former => None,
            Self::AfterRemoval => Some("its node was removed from the fleet before that date"),
            Self::Stranger => Some("the fleet never had the node that made it"),
            Self::OtherFleet => Some("another fleet made it"),
            Self::Unknown => Some("nobody knows who made it"),
        }
    }
}

/// A backup, as far as the node that has it can know. What the VM was, only a recovery key opens.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Backup {
    pub id: BackupId,
    /// The node that has it.
    pub node: NodeId,
    /// Which of its `backupRoots` it is in.
    pub root: Name,
    pub vm: VmId,
    /// Only if this node made it, because the backup does not say it to everybody.
    pub vm_name: Option<Name>,
    pub project: Option<Name>,
    /// The node that made it, and signed it.
    pub made_by: NodeId,
    pub origin: BackupOrigin,
    pub fleet: FleetId,
    pub taken_at: UnixMillis,
    pub how: HowTaken,
    /// How large each disk is, in bytes.
    pub disks: BTreeMap<Name, u64>,
    pub left_out: Vec<LeftOut>,
    /// Counts the backups that this VM has in the same place. The clock can be wrong.
    pub number: u64,
    /// How much room it took, besides what earlier ones had taken already.
    pub bytes: u64,
    /// Nobody can delete it earlier.
    pub stays_until: UnixMillis,
    /// Why it cannot be restored.
    pub problem: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct BackupVm {
    /// Which of the `backupRoots` of the VM's node gets it. Not needed if there is one.
    pub root: Option<Name>,
    /// Stop the VM if it runs, and start it again.
    pub stop: bool,
    /// How long the guest may take to shut down, instead of what the VM says.
    pub graceful_seconds: Option<u32>,
    /// Also into a place on the same disk as the VM, where both are lost together.
    pub same_disk: bool,
}

/// Whoever has a recovery key can now read what the VM was, and let the node restore it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OpenedBackup {
    pub backup: Backup,
    /// The files of these names.
    pub manifest: Bytes64,
    pub signature: Bytes64,
    pub key: Bytes64,
    pub definition: Bytes64,
    /// To whom the key of the backup may be encrypted, signed by the node.
    pub door: Signed<BackupDoor>,
}

/// The key of a backup, for the node that restores it. From then on no other backup gets this key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BackupAccess {
    /// The recipient in [`OpenedBackup::door`].
    pub door: String,
    /// What was in [`OpenedBackup::key`], encrypted to it.
    pub key: Bytes64,
    /// Also a backup that no node of this fleet made while it was in it. Anybody who can write to
    /// the disk may have put it there.
    #[serde(default)]
    pub force: bool,
}

/// Puts the disks of a backup in the place of those that a stopped VM has. Everything else of the VM
/// stays as it is, and its present disks become volumes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RestoreVm {
    pub backup: BackupId,
    pub access: BackupAccess,
}

/// Makes a VM with the disks of a backup. It is not started.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RestoreBackup {
    #[serde(default)]
    pub id: Option<VmId>,
    pub name: Name,
    #[serde(default = "Name::default_project")]
    pub project: Name,
    #[serde(default)]
    pub labels: Labels,
    /// Its disks are those of the backup, and each says `blank` for its source.
    pub spec: VmSpec,
    /// What the guest knew of its hardware.
    pub identity: SavedIdentity,
    /// Let the guest have just that again. Only for a VM whose node is no longer in the fleet, because
    /// no two guests may have it. Otherwise only its devices are where they were.
    #[serde(default)]
    pub same_identity: bool,
    pub access: BackupAccess,
}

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

json_payload!(Backup, BackupVm, OpenedBackup, RestoreVm, RestoreBackup);
