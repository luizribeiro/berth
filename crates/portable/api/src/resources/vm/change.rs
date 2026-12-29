use roost_caps::BackendId;
use roost_types::{Labels, Name};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Vm, ops::VM_GET};
use crate::{
    Applied, ProjectQuery, PutQuery, PutVm, VmPath, declare::ops, payload::json_payload,
    rule::touches,
};

ops! {
    target: Vm, runs_on: Host, guests: Never;

    /// Replace the spec of a VM that exists
    VM_PUT: "vm.put" Put "/v1/vms/{vm}"
        (VmPath, PutQuery, PutVm) -> Applied<Vm>
        {
            requires: VmConfigure,
            uses: [
                Spec(ByChange),
                Each(ChangeObject::Entered, VmCredentials),
                Each(ChangeObject::Nested, VmNest),
                Each(ChangeObject::Opened, NetworkExpose),
                Each(ChangeObject::Deleted, VmDelete),
                Each(ChangeObject::Stopped, VmPower),
            ],
            listed_first: [
                VmPower, VmDelete, VmCredentials, ImageUse, VolumeUse, StorageUse, NetworkUse,
                NetworkExpose, VmNest,
            ],
            shown_by: VM_GET,
            manifest: "vms",
        }

    /// Change part of a VM
    VM_PATCH: "vm.patch" Patch "/v1/vms/{vm}"
        (VmPath, PutQuery, PatchVm) -> Applied<Vm>
        {
            requires: VmConfigure,
            uses: [
                Each(ChangeObject::Switched, VmPower),
                Each(ChangeObject::Switched, VmCredentials),
                Spec(ByChange),
                Each(ChangeObject::Entered, VmCredentials),
                Each(ChangeObject::Nested, VmNest),
                Each(ChangeObject::Opened, NetworkExpose),
                Each(ChangeObject::Deleted, VmDelete),
                Each(ChangeObject::Stopped, VmPower),
            ],
            listed_first: [
                VmPower, VmDelete, VmCredentials, ImageUse, VolumeUse, StorageUse, NetworkUse,
                NetworkExpose, VmNest,
            ],
            shown_by: VM_GET,
            manifest: "vms",
        }

    /// Give a VM another name
    VM_RENAME: "vm.rename" Post "/v1/vms/{vm}/rename"
        (VmPath, ProjectQuery, RenameVm) -> Vm
        {
            requires: VmConfigure,
            uses: [One(RenameObject::Project, VmCreate)],
            shown_by: VM_GET,
            not_in_manifest:
                "A manifest knows a VM by its name, so another name in it is another VM.",
        }
}

touches! {
    /// All of these are the VM itself. A request can touch it in several ways.
    ChangeObject {
        /// the VM, when it switches to another backend
        Switched,
        /// the VM, when the request names user data or changes who gets into the guest
        Entered,
        /// the VM, when it may run VMs of its own and could not do so before
        Nested,
        /// the VM, when its guest reaches services of the host and did not do so before
        Opened,
        /// the VM, when it is deleted at its end and would not have been, or not so soon
        Deleted,
        /// the VM, when it is stopped at its end and would have run for longer
        Stopped,
    }
}

touches! {
    RenameObject {
        /// the project of the VM, because the name can be one that others already know a VM by
        Project,
    }
}

/// A JSON merge patch (RFC 7396) on the spec.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct PatchVm {
    pub labels: Option<Labels>,
    pub spec: Option<serde_json::Value>,
    /// A stopped VM can switch hardware only in a request of its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_backend: Option<SwitchBackend>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SwitchBackend {
    pub to: BackendId,
    /// EFI variable stores are specific to a firmware implementation.
    #[serde(default)]
    pub reset_efi: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenameVm {
    /// Also the host name of the guest from its next start on, if it has cloud-init and
    /// `cloudInit.hostname` says nothing else.
    pub name: Name,
}

json_payload!(PatchVm, RenameVm);
