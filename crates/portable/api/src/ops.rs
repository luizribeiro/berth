//! Every route of the API. A route that is not here does not exist.

use roost_auth::{GuestExposure, Privilege, TargetKind};

use crate::{
    CollectionSpec, IfMatch, Method, Op, OpScope, OpSpec, declare::join, params::*,
    payload::NoBody, resources::*,
};

/// Privilege, target, guest exposure and scope have no defaults, so nobody can forget them.
macro_rules! ops {
    (@privilege Any) => { None };
    (@privilege $privilege:ident) => { Some(Privilege::$privilege) };
    ($(
        $name:ident: $id:literal $method:ident $path:literal
        ($params:ty, $query:ty, $body:ty) -> $reply:ty
        [$privilege:ident, $target:ident, $guest:ident, $scope:ident]
        $({ $($field:ident: $value:expr),* })?
        $summary:literal;
    )*) => {
        $(
            #[doc = $summary]
            pub const $name: Op<$params, $query, $body, $reply> = Op::new(const { &OpSpec {
                id: $id,
                path: $path,
                privilege: ops!(@privilege $privilege),
                target: TargetKind::$target,
                guest: GuestExposure::$guest,
                scope: OpScope::$scope,
                summary: $summary,
                $($($field: $value,)*)?
                ..OpSpec::of::<$params, $query, $body, $reply>(Method::$method)
            } });
        )*

        const HERE: &[&OpSpec] = &[$($name.spec),*];
    };
}

/// What a spec can name: images, volumes, storage pools, networks and nodes. And whether the VM may run
/// VMs of its own.
const SPEC_USES: &[Privilege] = &[
    Privilege::ImageUse,
    Privilege::VolumeUse,
    Privilege::StorageUse,
    Privilege::NetworkUse,
    Privilege::NetworkExpose,
    Privilege::VmNest,
    Privilege::NodeTarget,
];

/// What a changed spec can name, `vm.credentials` if it changes who gets into the guest, and
/// `vm.power` or `vm.delete` if it brings the end of the VM closer.
const CHANGE_USES: &[Privilege] = &[
    Privilege::VmPower,
    Privilege::VmDelete,
    Privilege::VmCredentials,
    Privilege::ImageUse,
    Privilege::VolumeUse,
    Privilege::StorageUse,
    Privilege::NetworkUse,
    Privilege::NetworkExpose,
    Privilege::VmNest,
    Privilege::NodeTarget,
];

/// Whoever has a copy of a VM sees everything on its disks, and can let others into it. So reading
/// the VM is not enough.
const CLONE_USES: &[Privilege] = &[
    Privilege::VmConfigure,
    Privilege::VmCredentials,
    Privilege::VmCreate,
    Privilege::StorageUse,
    Privilege::NetworkUse,
    Privilege::NetworkExpose,
    Privilege::VmNest,
];

/// A name can be what others already call a VM, so taking one is like making a VM.
const RENAME_USES: &[Privilege] = &[Privilege::VmCreate];
/// Whoever has another copy of a VM sees everything that was on its disks, and can let others into it.
const RESTORE_USES: &[Privilege] = CLONE_USES;

ops! {
    VM_CREATE: "vm.create" Post "/v1/vms"
        (NoPath, NoQuery, CreateVm) -> VmCreated
        [VmCreate, Vm, Granted, Place] { success: 202, listed: SPEC_USES }
        "Create a VM on the node that placement chooses";

    VM_PUT: "vm.put" Put "/v1/vms/{vm}"
        (VmPath, PutQuery, PutVm) -> Applied<Vm>
        [VmConfigure, Vm, Never, Host] { listed: CHANGE_USES }
        "Replace the spec of a VM that exists";

    VM_PATCH: "vm.patch" Patch "/v1/vms/{vm}"
        (VmPath, PutQuery, PatchVm) -> Applied<Vm>
        [VmConfigure, Vm, Never, Host] { listed: CHANGE_USES }
        "Change part of a VM";

    VM_RENAME: "vm.rename" Post "/v1/vms/{vm}/rename"
        (VmPath, ProjectQuery, RenameVm) -> Vm
        [VmConfigure, Vm, Never, Host] { listed: RENAME_USES }
        "Give a VM another name";

    VM_BACKUP: "vm.backup" Post "/v1/vms/{vm}/backup"
        (VmPath, ProjectQuery, BackupVm) -> Operation
        [BackupCreate, Vm, Never, Host] { success: 202, listed: &[Privilege::VmPower] }
        "Back up a stopped VM into a directory of its node";

    VM_RESTORE: "vm.restore" Post "/v1/vms/{vm}/restore"
        (VmPath, ProjectQuery, RestoreVm) -> Operation
        [BackupRestore, Vm, Never, Host] {
            success: 202,
            listed: &[Privilege::VmConfigure, Privilege::VmCredentials]
        }
        "Give a stopped VM the disks of one of its backups";

    VM_CLONE: "vm.clone" Post "/v1/vms/{vm}/clone"
        (VmPath, ProjectQuery, CloneVm) -> VmCreated
        [VmRead, Vm, Never, Host] {
            success: 202,
            listed: CLONE_USES
        }
        "Copy a stopped VM under a new identity";

    PLACEMENT_PLAN: "placement.plan" Post "/v1/placement/plan"
        (NoPath, NoQuery, PlanRequest) -> PlanReply
        [VmCreate, Vm, Granted, Local] { listed: SPEC_USES }
        "Show where a VM would run, and why";

    BACKUP_LIST: "backup.list" Get "/v1/backups"
        (NoPath, BackupQuery, NoBody) -> List<Backup>
        [BackupRead, Backup, Never, Fanout]
        "List backups";

    BACKUP_OPEN: "backup.open" Post "/v1/nodes/{node}/backups/{backup}/open"
        (BackupPath, NoQuery, NoBody) -> OpenedBackup
        [BackupRestore, Backup, Never, Host]
        "Get what a recovery key opens, and where to send the key of the backup";

    BACKUP_RESTORE: "backup.restore" Post "/v1/nodes/{node}/backups/{backup}/restore"
        (BackupPath, NoQuery, RestoreBackup) -> VmCreated
        [BackupRestore, Backup, Never, Host] { success: 202, listed: RESTORE_USES }
        "Make another VM with the disks of a backup";

    BACKUP_DELETE: "backup.delete" Delete "/v1/nodes/{node}/backups/{backup}"
        (BackupPath, NoQuery, NoBody) -> NoBody
        [BackupDelete, Backup, Never, Host] { success: 204, version: IfMatch::Never }
        "Delete a backup that is old enough";

}

pub use crate::resources::ops::*;

pub static OPS: &[&OpSpec] = join![HERE, crate::resources::ops::ALL];

pub static COLLECTIONS: &[&CollectionSpec] = crate::resources::ops::COLLECTIONS;
