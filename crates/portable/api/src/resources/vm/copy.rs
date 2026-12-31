use roost_types::{Labels, Name, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::VmCreated;
use crate::{
    ProjectQuery, VmPath,
    declare::ops,
    payload::json_payload,
    rule::object_family,
    validate::{labels, validate},
};

ops! {
    target: Vm, runs_on: Host, guests: Never;

    /// Copy a stopped VM under a new identity
    VM_CLONE: "vm.clone" Post "/v1/vms/{vm}/clone"
        (VmPath, ProjectQuery, CloneVm) -> VmCreated
        {
            requires: VmRead,
            // Whoever has a copy of a VM sees everything on its disks, and can let others into it.
            uses: [
                Spec(ByCopy), OnTarget(VmConfigure), OnTarget(VmCredentials),
                On(CopyObject::Project),
            ],
            success: 202,
            not_in_manifest: "A copy is not a state.",
        }
}

validate! {
    CloneVm: |clone, issues| { labels(issues, &clone.labels); }
}

object_family! {
    /// For everything that makes a VM out of the disks of another one.
    CopyObject {
        /// the project that gets the new VM
        One Project: [VmCreate],
    }
}

/// The clone gets a fresh identity and no grants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CloneVm {
    #[serde(default)]
    pub id: Option<VmId>,
    /// Also the host name of the copy, if its image has cloud-init.
    pub name: Name,
    /// The source's project when absent.
    #[serde(default)]
    pub project: Option<Name>,
    #[serde(default)]
    pub labels: Labels,
    /// Whether the copy is persistent, whatever the source is. It then has the lifetime of a new VM
    /// that says only this, and with `false` nothing protects it from its deletion. The copy lives as
    /// long as the source when absent, counted from when it is made.
    // A node tells a repeated request by its bytes, and those from before have no such field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistent: Option<bool>,
}

json_payload!(CloneVm);

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_clone_from_before_can_be_asked_for_again() {
        let before = json!({ "id": null, "name": "copy", "project": null, "labels": {} });
        let clone: CloneVm = serde_json::from_value(before.clone()).unwrap();
        assert_eq!(serde_json::to_value(&clone).unwrap(), before);
    }
}
