use roost_auth::GroupSpec;

use crate::{NoStatus, Resource, Validate, declare::collection};

pub type Group = Resource<GroupSpec, NoStatus>;

collection! {
    Group(GroupSpec, PutRequest),
    id: "group", path: "/v1/access/groups", manifest: groups as "groups",
    target: Access, guests: Never,
    read: (AccessRead, Local),
    write: (AccessModify, Home, uses: [Outside(Handout)]),
    GROUP_LIST: "List groups",
    GROUP_GET: "Show a group",
    GROUP_PUT: "Create or replace a group",
    GROUP_DELETE: "Delete a group",
}

impl Validate for GroupSpec {}
