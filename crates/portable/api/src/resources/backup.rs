use std::collections::BTreeMap;

use roost_auth::Signed;
use roost_backup_core::{BackupDoor, LeftOut, Manifest, SavedIdentity};
use roost_fleet_core::{Membership, Roster};
use roost_spec::{DiskSource, PlacementTarget, VmSpec, code};
use roost_types::{
    BackupId, Bytes64, FleetId, HowTaken, Labels, MAX_GRACEFUL_SECONDS, Name, NodeId, UnixMillis,
    VmId,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    BackupPath, BackupQuery, CopyObject, List, NoBody, NoPath, NoQuery, Operation, ProjectQuery,
    VmCreated, VmPath,
    declare::ops,
    payload::json_payload,
    rule::object_family,
    validate::{labels, prefixed, validate},
};

const NOT_A_STATE: &str =
    "A backup is of a moment that is over, and only a person with the recovery key restores one.";

ops! {
    target: Backup, runs_on: Host, guests: Never;

    /// Back up a stopped VM into a directory of its node
    VM_BACKUP: "vm.backup" Post "/v1/vms/{vm}/backup"
        (VmPath, ProjectQuery, BackupVm) -> Operation
        {
            requires: BackupCreate,
            target: Vm,
            uses: [On(BackupObject::Stopped)],
            success: 202,
            not_in_manifest: NOT_A_STATE,
        }

    /// Give a stopped VM the disks of one of its backups
    VM_RESTORE: "vm.restore" Post "/v1/vms/{vm}/restore"
        (VmPath, ProjectQuery, RestoreVm) -> Operation
        {
            requires: BackupRestore,
            target: Vm,
            // Whoever could log in when the backup was made can log in again.
            uses: [
                OnTarget(VmConfigure), OnTarget(VmCredentials),
                Outside(BackupRestore on "the backup"),
            ],
            success: 202,
            not_in_manifest: NOT_A_STATE,
        }

    /// List backups
    BACKUP_LIST: "backup.list" Get "/v1/backups"
        (NoPath, BackupQuery, NoBody) -> List<Backup>
        { requires: BackupRead, runs_on: Fanout }

    /// Get what a recovery key opens, and where to send the key of the backup
    BACKUP_OPEN: "backup.open" Post "/v1/nodes/{node}/backups/{backup}/open"
        (BackupPath, NoQuery, NoBody) -> OpenedBackup
        { requires: BackupRestore, not_in_manifest: NOT_A_STATE }

    /// Make another VM with the disks of a backup
    BACKUP_RESTORE: "backup.restore" Post "/v1/nodes/{node}/backups/{backup}/restore"
        (BackupPath, NoQuery, RestoreBackup) -> VmCreated
        {
            requires: BackupRestore,
            // The same as for a copy of the VM itself.
            uses: [
                Spec(ByCopy), OnTarget(VmConfigure), OnTarget(VmCredentials),
                On(CopyObject::Project),
            ],
            success: 202,
            not_in_manifest: NOT_A_STATE,
        }

    /// Delete a backup that is old enough
    BACKUP_DELETE: "backup.delete" Delete "/v1/nodes/{node}/backups/{backup}"
        (BackupPath, NoQuery, NoBody) -> NoBody
        { requires: BackupDelete, success: 204, version: Never, not_in_manifest: NOT_A_STATE }
}

validate! {
    RestoreBackup: |restore, issues| {
        labels(issues, &restore.labels);
        prefixed(issues, "spec", restore.spec.validate());
        if restore.spec.persistent.is_none() {
            // Today's default could delete what somebody backed up when every VM stayed.
            let message = "a restore has to say whether the VM stays";
            issues.add("spec.persistent", code::REQUIRED, message);
        }
        if restore.spec.delegate.is_some() {
            let message = "a restore gives a VM no rights; give them to it afterwards";
            issues.add("spec.delegate", code::CONFLICT, message);
        }
        if restore.spec.placement.target != PlacementTarget::Auto {
            let message = "leave it out, because the VM comes to the node that has the backup";
            issues.add("spec.placement.target", code::CONFLICT, message);
        }
        for (name, disk) in &restore.spec.disks {
            if disk.source != DiskSource::Blank || disk.size.is_none() {
                let message = "must be blank and have a size, because its content comes from the backup";
                issues.add(format!("spec.disks.{name}"), code::INVALID, message);
            }
        }
    }

    BackupVm: |backup, issues| {
        if backup.graceful_seconds.is_some_and(|seconds| seconds > MAX_GRACEFUL_SECONDS) {
            let message = format!("must be at most {MAX_GRACEFUL_SECONDS}");
            issues.add("gracefulSeconds", code::OUT_OF_RANGE, message);
        }
        if backup.graceful_seconds.is_some() && !backup.stop {
            issues.add("gracefulSeconds", code::CONFLICT, "only with stop");
        }
    }
}

object_family! {
    BackupObject {
        /// the VM, when it is to be stopped for the backup
        Itself Stopped: [VmPower],
    }
}

roost_types::keyed_enum!(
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
    /// Its disks are those of the backup, and each says `blank` for its source. It has to say
    /// `persistent`. A longer `deleteAfterSeconds` than a new VM may have is cut.
    pub spec: VmSpec,
    /// Only the device positions carry over. The new VM gets fresh addresses and serial numbers.
    pub identity: SavedIdentity,
    pub access: BackupAccess,
}

json_payload!(Backup, BackupVm, OpenedBackup, RestoreBackup);
json_payload!(nothing to check: RestoreVm);
