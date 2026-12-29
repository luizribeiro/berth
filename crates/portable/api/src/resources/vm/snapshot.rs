use roost_types::{GiB, HowTaken, Name, UnixMillis, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    NoBody, Operation, ProjectQuery, VmPath, declare::ops, payload::json_payload,
    rule::object_family,
};

const NOT_A_STATE: &str =
    "Reapplying a manifest must never replace a VM's disks or discard a saved recovery point.";

const NO_VERSION: &str =
    "changing a snapshot requires If-Match with the VM's current resource version";

ops! {
    target: Vm, runs_on: Host, guests: Never;

    /// List local disk snapshots of one VM
    VM_SNAPSHOT_LIST: "vm.snapshot.list" Get "/v1/vms/{vm}/snapshots"
        (VmPath, ProjectQuery, NoBody) -> VmSnapshots
        { requires: VmRead }

    /// Save the disks and EFI variables of a stopped VM on its node
    VM_SNAPSHOT_CREATE: "vm.snapshot.create" Post "/v1/vms/{vm}/snapshots"
        (VmPath, ProjectQuery, SnapshotVm) -> Operation
        {
            requires: BackupCreate,
            uses: [OnTarget(VmCredentials), On(SnapshotObject::Pool)],
            success: 202,
            version: (Required, NO_VERSION),
            not_in_manifest: NOT_A_STATE,
        }

    /// Restore the disks and EFI variables of a stopped VM from a local snapshot
    VM_SNAPSHOT_RESTORE: "vm.snapshot.restore" Post "/v1/vms/{vm}/snapshots/restore"
        (VmPath, ProjectQuery, SnapshotVm) -> Operation
        {
            requires: BackupRestore,
            uses: [
                OnTarget(VmConfigure), OnTarget(VmPower), OnTarget(VmCredentials),
                On(SnapshotObject::Pool),
            ],
            success: 202,
            version: (Required, NO_VERSION),
            not_in_manifest: NOT_A_STATE,
        }

    /// Delete a local disk snapshot of one VM
    VM_SNAPSHOT_DELETE: "vm.snapshot.delete" Post "/v1/vms/{vm}/snapshots/delete"
        (VmPath, ProjectQuery, SnapshotVm) -> Operation
        {
            requires: VmConfigure,
            uses: [OnTarget(VmCredentials)],
            success: 202,
            version: (Required, NO_VERSION),
            not_in_manifest: NOT_A_STATE,
        }
}

object_family! {
    SnapshotObject {
        /// each storage pool that has a disk of the VM, and the default pool when the VM has EFI
        /// variables
        Any Pool: [StorageUse],
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SnapshotVm {
    pub name: Name,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VmSnapshots {
    pub vm: VmId,
    pub resource_version: String,
    pub snapshots: Vec<VmSnapshot>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VmSnapshot {
    /// Only completed copies can be restored. Retry deletion to release a partial copy.
    pub ready: bool,
    pub name: Name,
    pub created_at: UnixMillis,
    /// Virtual disk capacity in GiB. Actual filesystem usage depends on sparse allocation and cloning.
    pub size: GiB,
    pub how: HowTaken,
    pub backend: String,
}

json_payload!(VmSnapshots);
json_payload!(nothing to check: SnapshotVm);
