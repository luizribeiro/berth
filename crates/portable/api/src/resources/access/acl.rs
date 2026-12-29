use roost_auth::AclSpec;

use crate::{NoStatus, Resource, Validate, declare::collection};

pub type AclEntry = Resource<AclSpec, NoStatus>;

collection! {
    AclEntry(AclSpec, PutRequest),
    id: "acl", path: "/v1/access/acl", manifest: acl as "acl",
    target: Access, guests: Never,
    read: (AccessRead, Local),
    write: (AccessModify, Home, uses: [Outside(Handout)]),
    ACL_LIST: "List ACL entries",
    ACL_GET: "Show an ACL entry",
    ACL_PUT: "Create or replace an ACL entry",
    ACL_DELETE: "Delete an ACL entry",
}

impl Validate for AclSpec {}
