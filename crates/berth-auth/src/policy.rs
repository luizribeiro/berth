use std::collections::{BTreeMap, BTreeSet};

use berth_types::{DeviceId, Generation, Labels, Name, TokenId, UnixMillis, VmRef};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Ceilings, PrivilegeSet, PublicKey, ScopePath};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct ProjectSpec {
    pub description: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct UserSpec {
    pub display_name: String,
    pub disabled: bool,
    /// The Unix user that is this user on each node, by node name.
    pub local_uids: BTreeMap<Name, u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct GroupSpec {
    pub members: BTreeSet<Name>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct RoleSpec {
    pub description: String,
    pub privileges: PrivilegeSet,
}

/// Guests never appear here: they only get grants.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum Subject {
    User(Name),
    Group(Name),
    Token(Name),
    Service(Name),
}

fn enabled() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AclSpec {
    pub path: ScopePath,
    pub subject: Subject,
    pub role: Name,
    /// Whether the entry also covers everything below `path`.
    #[serde(default = "enabled")]
    pub propagate: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TokenRole {
    pub path: ScopePath,
    pub role: Name,
    #[serde(default = "enabled")]
    pub propagate: bool,
}

/// A key for automation. It can do at most what its owner can do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TokenSpec {
    pub owner: Name,
    pub public_key: PublicKey,
    #[serde(default)]
    pub roles: Vec<TokenRole>,
    #[serde(default)]
    pub expires_at: Option<UnixMillis>,
    #[serde(default)]
    pub revoked: bool,
}

impl TokenSpec {
    pub fn id(&self) -> TokenId {
        TokenId::from_digest(&self.public_key.digest())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceSpec {
    pub user: Name,
    pub public_key: PublicKey,
    #[serde(default)]
    pub revoked: bool,
}

impl DeviceSpec {
    pub fn id(&self) -> DeviceId {
        DeviceId::from_digest(&self.public_key.digest())
    }
}

/// Lets the VMs it is bound to create VMs of their own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GrantSpec {
    pub project: Name,
    #[serde(default)]
    pub bind: BTreeSet<VmRef>,
    #[serde(default)]
    pub ceilings: Ceilings,
    #[serde(default)]
    pub expires_at: Option<UnixMillis>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyEntry<S> {
    pub spec: S,
    pub labels: Labels,
    pub managed_by: Option<Name>,
    pub generation: Generation,
    pub created_at: UnixMillis,
    pub updated_at: UnixMillis,
}

berth_types::keyed_enum!(PolicyKind {
    Project => "project",
    User => "user",
    Group => "group",
    Role => "role",
    Acl => "acl",
    Token => "token",
    Device => "device",
    Grant => "grant",
});

/// Everything `authorize` consults. Built only from verified roster changes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    pub projects: BTreeMap<Name, PolicyEntry<ProjectSpec>>,
    pub users: BTreeMap<Name, PolicyEntry<UserSpec>>,
    pub groups: BTreeMap<Name, PolicyEntry<GroupSpec>>,
    pub roles: BTreeMap<Name, PolicyEntry<RoleSpec>>,
    pub acl: BTreeMap<Name, PolicyEntry<AclSpec>>,
    pub tokens: BTreeMap<Name, PolicyEntry<TokenSpec>>,
    pub devices: BTreeMap<Name, PolicyEntry<DeviceSpec>>,
    pub grants: BTreeMap<Name, PolicyEntry<GrantSpec>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PolicySpec {
    Project(ProjectSpec),
    User(UserSpec),
    Group(GroupSpec),
    Role(RoleSpec),
    Acl(AclSpec),
    Token(TokenSpec),
    Device(DeviceSpec),
    Grant(GrantSpec),
}

impl PolicySpec {
    pub const fn kind(&self) -> PolicyKind {
        match self {
            Self::Project(_) => PolicyKind::Project,
            Self::User(_) => PolicyKind::User,
            Self::Group(_) => PolicyKind::Group,
            Self::Role(_) => PolicyKind::Role,
            Self::Acl(_) => PolicyKind::Acl,
            Self::Token(_) => PolicyKind::Token,
            Self::Device(_) => PolicyKind::Device,
            Self::Grant(_) => PolicyKind::Grant,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyObject {
    pub name: Name,
    pub labels: Labels,
    pub managed_by: Option<Name>,
    pub spec: PolicySpec,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PolicyChange {
    Put(Box<PolicyObject>),
    Delete { kind: PolicyKind, name: Name },
}
