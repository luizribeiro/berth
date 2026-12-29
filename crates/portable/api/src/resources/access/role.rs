use roost_auth::RoleSpec;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    Resource,
    declare::collection,
    validate::{text, validate},
};

pub type Role = Resource<RoleSpec, RoleStatus>;

collection! {
    Role(RoleSpec, PutRequest),
    id: "role", path: "/v1/access/roles", manifest: roles as "roles",
    target: Access, guests: Never,
    read: (AccessRead, Local),
    write: (AccessModify, Home, uses: [Outside(Handout)]),
    ROLE_LIST: "List roles",
    ROLE_GET: "Show a role",
    ROLE_PUT: "Create or replace a role",
    ROLE_DELETE: "Delete a role",
}

validate! {
    RoleSpec: |role, issues| { text(issues, "description", &role.description); }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RoleStatus {
    pub builtin: bool,
}
