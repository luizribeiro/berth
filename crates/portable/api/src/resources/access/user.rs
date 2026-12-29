use roost_auth::UserSpec;

use crate::{
    NoStatus, Resource,
    declare::collection,
    validate::{text, validate},
};

pub type User = Resource<UserSpec, NoStatus>;

collection! {
    User(UserSpec, PutRequest),
    id: "user", path: "/v1/access/users", manifest: users as "users",
    target: Access, guests: Never,
    read: (AccessRead, Local),
    write: (AccessModify, Home, uses: [Outside(Handout)]),
    USER_LIST: "List users",
    USER_GET: "Show a user",
    USER_PUT: "Create or replace a user",
    USER_DELETE: "Delete a user",
}

validate! {
    UserSpec: |user, issues| { text(issues, "displayName", &user.display_name); }
}
