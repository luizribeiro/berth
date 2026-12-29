use std::collections::BTreeMap;

use roost_auth::{GUEST_GRANTABLE, GrantSpec, Usage};
use roost_spec::code;
use roost_types::{Name, NodeId, Sha256, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    Applied, DeleteQuery, List, ListQuery, NamePath, NoBody, NoPath, NoQuery, PutQuery, PutRequest,
    Resource, declare::ops, validate::validate,
};

pub type Grant = Resource<GrantSpec, GrantStatus>;

ops! {
    collection: Grant(GrantSpec, NamePath, NoQuery, PutRequest) in grants
        [GRANT_LIST, GRANT_GET, GRANT_PUT, GRANT_DELETE],
    target: Grant, runs_on: Home, guests: Never;

    /// List grants
    GRANT_LIST: "grant.list" Get "/v1/access/grants"
        (NoPath, ListQuery, NoBody) -> List<Grant>
        { requires: GrantRead, runs_on: Local }

    /// Show a grant
    GRANT_GET: "grant.get" Get "/v1/access/grants/{name}"
        (NamePath, NoQuery, NoBody) -> Grant
        { requires: GrantRead, runs_on: Local }

    /// Create or replace a grant
    GRANT_PUT: "grant.put" Put "/v1/access/grants/{name}"
        (NamePath, PutQuery, PutRequest<GrantSpec>) -> Applied<Grant>
        {
            requires: GrantModify,
            uses: [Outside(Handout), Outside(GrantBind on "each VM that it binds")],
            shown_by: GRANT_GET,
            manifest: "grants",
        }

    /// Delete a grant
    GRANT_DELETE: "grant.delete" Delete "/v1/access/grants/{name}"
        (NamePath, DeleteQuery, NoBody) -> NoBody
        {
            requires: GrantModify,
            uses: [Outside(Handout)],
            success: 204,
            manifest: "grants",
        }
}

validate! {
    GrantSpec: |grant, issues| {
        for privilege in &grant.privileges {
            if !GUEST_GRANTABLE.contains(privilege) {
                issues.add(
                    "privileges",
                    code::INVALID,
                    format!("a guest can never get {privilege}"),
                );
            }
        }
        // It has no weight that a VM could have, and the guest would hear of a wrong weight in a spec
        // that names none.
        if grant.ceilings.vm_cpu_weight == 0 {
            let message = "must be at least 1";
            issues.add("ceilings.vmCpuWeight", code::OUT_OF_RANGE, message);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GrantStatus {
    /// The grant gives nothing that this principal could not do itself right now.
    pub creator: String,
    /// The VMs that the names in `bind` meant when the grant was written.
    pub bound: Vec<BoundVm>,
    pub images: BTreeMap<Name, Sha256>,
    /// Absent when the answering node is not the home, which keeps the only ledger.
    #[serde(default)]
    pub usage: Option<Usage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BoundVm {
    pub vm: VmId,
    pub node: NodeId,
    /// Absent when the VM's node does not answer.
    pub name: Option<Name>,
}
