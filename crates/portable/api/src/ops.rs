//! Every route of the API. A route that is not here does not exist.

use roost_auth::{GuestExposure, Privilege, TargetKind};

use crate::{CollectionSpec, Method, Op, OpScope, OpSpec, declare::join, params::*, resources::*};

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

/// A name can be what others already call a VM, so taking one is like making a VM.
const RENAME_USES: &[Privilege] = &[Privilege::VmCreate];

ops! {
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
}

pub use crate::resources::ops::*;

pub static OPS: &[&OpSpec] = join![HERE, crate::resources::ops::ALL];

pub static COLLECTIONS: &[&CollectionSpec] = crate::resources::ops::COLLECTIONS;
