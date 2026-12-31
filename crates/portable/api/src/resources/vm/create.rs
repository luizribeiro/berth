use std::collections::{BTreeMap, BTreeSet};

use roost_auth::lenient;
use roost_fleet_core::Decision;
use roost_spec::{Issues, Lifetime, VmSpec, code};
use roost_types::{Labels, Name, Sha256, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::Vm;
use crate::{
    NoPath, NoQuery, Operation,
    declare::ops,
    payload::json_payload,
    validate::{labels, prefixed, validate},
};

ops! {
    target: Vm, runs_on: Place, guests: Granted;

    /// Create a VM on the node that placement chooses
    VM_CREATE: "vm.create" Post "/v1/vms"
        (NoPath, NoQuery, CreateVm) -> VmCreated
        {
            requires: VmCreate,
            uses: [
                Spec(Everything),
                Outside(VmRead on "the project of the VM, when the manager already has one of this name and gets that one"),
            ],
            success: 202,
            manifest: "vms",
        }

    /// Show where a VM would run, and why
    PLACEMENT_PLAN: "placement.plan" Post "/v1/placement/plan"
        (NoPath, NoQuery, PlanRequest) -> PlanReply
        {
            requires: VmCreate,
            runs_on: Local,
            uses: [Spec(Everything)],
            not_in_manifest: "It changes nothing.",
        }
}

validate! {
    CreateVm: |create, issues| {
        labels(issues, &create.labels);
        prefixed(issues, "spec", create.spec.validate());
        pins(issues, &create.spec, create.pins.keys());
    }

    PlanRequest: |plan, issues| { prefixed(issues, "spec", plan.spec.validate()); }
}

/// Pins say what the names in the spec mean, so a pin for anything else is a mistake.
fn pins<'a>(issues: &mut Issues, spec: &VmSpec, pins: impl Iterator<Item = &'a Name>) {
    let named: BTreeSet<_> = spec.image_names().collect();
    for pin in pins.filter(|pin| !named.contains(pin)) {
        issues.add(
            format!("pins.{pin}"),
            code::INVALID,
            "the spec does not name this image",
        );
    }
}

/// A repeated request with the same id creates one VM. While the first one still runs, only the node
/// that got it knows of it, so send the second one there or wait for the first to end.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateVm {
    /// Chosen by the client, or by the node it asks when absent. Guests may not choose one.
    #[serde(default)]
    pub id: Option<VmId>,
    pub name: Name,
    #[serde(default = "Name::default_project")]
    pub project: Name,
    #[serde(default)]
    pub labels: Labels,
    pub spec: VmSpec,
    /// The digest of each image that the spec names. The node that runs the VM refuses a name
    /// without one, so nobody can change what a signed request means.
    #[serde(default)]
    pub pins: BTreeMap<Name, Sha256>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VmCreated {
    pub vm: Vm,
    pub operation: Operation,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanRequest {
    /// The id for the VM if an earlier request may have made it. Then only the node that has it is
    /// chosen, and there is no plan while one that could have it does not answer.
    #[serde(default)]
    pub id: Option<VmId>,
    #[serde(default = "Name::default_project")]
    pub project: Name,
    pub spec: VmSpec,
}

/// Where a VM would run, and what its images mean right now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PlanReply {
    pub decision: Decision,
    /// For [`CreateVm::pins`].
    pub pins: BTreeMap<Name, Sha256>,
    /// How long the VM would live on the node that comes first. Absent if no node can take the VM, if
    /// it is there already, from an older node, and for guests and whoever may not read a new VM of
    /// the project.
    #[serde(
        default,
        deserialize_with = "lenient::or_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub lifetime: Option<Lifetime>,
}

json_payload!(CreateVm, PlanReply, PlanRequest, VmCreated);
