use roost_caps::BackendId;
use roost_types::{Labels, Name};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Vm, ops::VM_GET};
use crate::{
    Applied, ProjectQuery, PutQuery, PutVm, VmPath,
    declare::ops,
    payload::json_payload,
    rule::object_family,
    validate::{labels, validate},
};

ops! {
    target: Vm, runs_on: Host, guests: Never;

    /// Replace the spec of a VM that exists, and its lifetime only if the spec says one
    VM_PUT: "vm.put" Put "/v1/vms/{vm}"
        (VmPath, PutQuery, PutVm) -> Applied<Vm>
        {
            requires: VmConfigure,
            uses: [
                Spec(ByChange),
                On(ChangeObject::Entered),
                On(ChangeObject::Nested),
                On(ChangeObject::Persistent),
                On(ChangeObject::Opened),
                On(ChangeObject::Deleted),
                On(ChangeObject::Stopped),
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
                On(ChangeObject::Switched),
                Spec(ByChange),
                On(ChangeObject::Entered),
                On(ChangeObject::Nested),
                On(ChangeObject::Persistent),
                On(ChangeObject::Opened),
                On(ChangeObject::Deleted),
                On(ChangeObject::Stopped),
            ],
            shown_by: VM_GET,
            manifest: "vms",
        }

    /// Give a VM another name
    VM_RENAME: "vm.rename" Post "/v1/vms/{vm}/rename"
        (VmPath, ProjectQuery, RenameVm) -> Vm
        {
            requires: VmConfigure,
            uses: [On(RenameObject::Project)],
            shown_by: VM_GET,
            not_in_manifest:
                "A manifest knows a VM by its name, so another name in it is another VM.",
        }
}

validate! {
    PatchVm: |patch, issues| {
        if let Some(given) = &patch.labels {
            labels(issues, given);
        }
    }
}

object_family! {
    ChangeObject {
        /// the VM, when it switches to another backend
        Itself Switched: [VmPower, VmCredentials],
        /// the VM, when the request names user data or changes who gets into the guest
        Itself Entered: [VmCredentials],
        /// the VM, when it may run VMs of its own and could not do so before
        Itself Nested: [VmNest],
        /// the VM, when it is persistent and was not before
        Itself Persistent: [VmPersist],
        /// the VM, when its guest reaches services of the host and did not do so before
        Itself Opened: [NetworkExpose],
        /// the VM, when it is deleted by itself and would not have been, or not so soon
        Itself Deleted: [VmDelete],
        /// the VM, when it is stopped by itself and would have run for longer
        Itself Stopped: [VmPower],
    }
}

object_family! {
    RenameObject {
        /// the project of the VM, because the name can be one that others already know a VM by
        One Project: [VmCreate],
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

json_payload!(PatchVm);
json_payload!(nothing to check: RenameVm);
