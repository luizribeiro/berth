use std::collections::{BTreeMap, BTreeSet};

use berth_types::{
    DeviceId, Generation, Labels, Manager, Name, NodeId, ObjectId, SettingLimits, Sha256, TokenId,
    UniqueName, UnixMillis, VmDefaults, VmId, VmRef,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    BuiltinRole, Ceilings, Creator, GUEST_GRANTABLE, NodeCeiling, NodeRef, Nodes, Privilege,
    PrivilegeSet, PublicKey, ScopePath,
    lenient::{self, Read, prune},
};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct ProjectSpec {
    pub description: String,
    /// What new VMs of the project get if nobody says it for the VM.
    #[serde(skip_serializing_if = "VmDefaults::is_empty")]
    pub defaults: VmDefaults,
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
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Subject {
    User(Name),
    Group(Name),
    Token(Name),
    /// A program on one node. The same program on another node is another subject.
    Service {
        name: Name,
        node: Name,
    },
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
    /// The device can do nothing that this role lacks, whatever its user may do.
    #[serde(default)]
    pub roles_ceiling: Option<Name>,
    #[serde(default)]
    pub expires_at: Option<UnixMillis>,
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
    /// What the holder may do with the VMs it creates. Only privileges that guests may have.
    #[serde(default)]
    pub privileges: PrivilegeSet,
    #[serde(default)]
    pub ceilings: Ceilings,
    #[serde(default)]
    pub expires_at: Option<UnixMillis>,
}

/// What counts for the VMs of the whole fleet.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct FleetSettings {
    /// What new VMs get if nobody says it for the VM, its project or its node.
    #[serde(skip_serializing_if = "VmDefaults::is_empty")]
    pub defaults: VmDefaults,
    /// What no VM may go beyond, whoever asks.
    #[serde(skip_serializing_if = "SettingLimits::is_empty")]
    pub limits: SettingLimits,
    /// More limits for the VMs of single projects. They are here and not in the projects, so whoever
    /// may change a project cannot lift its limits, and a project that is deleted and made again
    /// still has them. The project need not exist yet.
    pub project_limits: BTreeMap<Name, SettingLimits>,
}

/// What the home node worked out when a grant was written. Names can be reused, these cannot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GrantResolved {
    pub creator: Creator,
    pub bound: BTreeMap<VmId, NodeId>,
    pub images: BTreeMap<Name, Sha256>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyEntry<S> {
    pub spec: S,
    pub labels: Labels,
    pub managed_by: Option<Manager>,
    pub generation: Generation,
    pub created_at: UnixMillis,
    pub updated_at: UnixMillis,
    /// Only ever true for a token or a device, and then for good. No spec can set or unset it.
    pub revoked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantEntry {
    pub entry: PolicyEntry<GrantSpec>,
    pub resolved: GrantResolved,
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
    Settings => "settings",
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
    pub grants: BTreeMap<Name, GrantEntry>,
    /// At most [`Name::fleet_settings`].
    pub settings: BTreeMap<Name, PolicyEntry<FleetSettings>>,
    /// Paths that this version does not know, of the objects that have any. An object that only
    /// has a name here could not be read at all.
    pub unknown: BTreeMap<PolicyKind, BTreeMap<Name, BTreeSet<String>>>,
    /// Which object has a name now. Also has the objects that could not be read, so that versions
    /// which know more or less agree about it.
    ids: BTreeMap<PolicyKind, BTreeMap<Name, ObjectId>>,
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
    Grant {
        spec: Box<GrantSpec>,
        resolved: GrantResolved,
    },
    Settings(FleetSettings),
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
            Self::Grant { .. } => PolicyKind::Grant,
            Self::Settings(_) => PolicyKind::Settings,
        }
    }
}

/// A policy object as it is signed. The specs are exact JSON bytes, because a signed postcard
/// struct could never gain a field and these are API types, which do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyObject {
    pub kind: PolicyKind,
    pub name: Name,
    pub labels: Labels,
    pub managed_by: Option<Manager>,
    pub spec_json: Vec<u8>,
    /// A [`GrantResolved`] for a grant, and empty for every other kind.
    pub resolved_json: Vec<u8>,
}

/// Whether an authority or a device of the same user signed that a key is that user's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Approval {
    /// The change has no key, or one that the user has already.
    NotNeeded,
    Missing,
    /// Whoever says so has to check the signature before the change is made.
    Given,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyChange {
    Put {
        object: Box<PolicyObject>,
        /// The project of each VM that a grant binds, from the VMs' own records.
        projects: BTreeMap<VmId, Name>,
        approval: Approval,
    },
    Delete {
        kind: PolicyKind,
        name: Name,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PolicyError {
    #[error("cannot read the {kind}: {reason}")]
    Unreadable { kind: PolicyKind, reason: String },
    #[error("the role {0} is built in")]
    BuiltinRole(Name),
    #[error("there is no {kind} named {name}")]
    Unknown { kind: &'static str, name: Name },
    /// The object that was meant is gone. A new one must not get what was meant for it.
    #[error("the {kind} {name} was deleted, and the one of that name now is another")]
    Replaced { kind: &'static str, name: Name },
    #[error("{field}: {reason}")]
    Invalid {
        field: &'static str,
        reason: &'static str,
    },
}

impl PolicyError {
    fn unknown(kind: &'static str, name: &Name) -> Self {
        Self::Unknown {
            kind,
            name: name.clone(),
        }
    }
}

fn read<T: DeserializeOwned>(kind: PolicyKind, json: &[u8]) -> Result<T, PolicyError> {
    serde_json::from_slice(json).map_err(|error| PolicyError::Unreadable {
        kind,
        reason: error.to_string(),
    })
}

impl PolicyObject {
    pub fn new(
        name: Name,
        labels: Labels,
        managed_by: Option<Manager>,
        spec: &PolicySpec,
    ) -> Result<Self, PolicyError> {
        fn json(kind: PolicyKind, value: &impl Serialize) -> Result<Vec<u8>, PolicyError> {
            serde_json::to_vec(value).map_err(|error| PolicyError::Unreadable {
                kind,
                reason: error.to_string(),
            })
        }
        let kind = spec.kind();
        let mut resolved_json = Vec::new();
        let spec_json = match spec {
            PolicySpec::Project(spec) => json(kind, spec),
            PolicySpec::User(spec) => json(kind, spec),
            PolicySpec::Group(spec) => json(kind, spec),
            PolicySpec::Role(spec) => json(kind, spec),
            PolicySpec::Acl(spec) => json(kind, spec),
            PolicySpec::Token(spec) => json(kind, spec),
            PolicySpec::Device(spec) => json(kind, spec),
            PolicySpec::Settings(spec) => json(kind, spec),
            PolicySpec::Grant { spec, resolved } => {
                resolved_json = json(kind, resolved)?;
                json(kind, spec)
            }
        }?;
        Ok(Self {
            kind,
            name,
            labels,
            managed_by,
            spec_json,
            resolved_json,
        })
    }

    pub fn spec(&self) -> Result<PolicySpec, PolicyError> {
        let (kind, json) = (self.kind, &self.spec_json);
        if kind != PolicyKind::Grant && !self.resolved_json.is_empty() {
            return Err(PolicyError::Unreadable {
                kind,
                reason: "only a grant has a resolved part".to_owned(),
            });
        }
        Ok(match kind {
            PolicyKind::Project => PolicySpec::Project(read(kind, json)?),
            PolicyKind::User => PolicySpec::User(read(kind, json)?),
            PolicyKind::Group => PolicySpec::Group(read(kind, json)?),
            PolicyKind::Role => PolicySpec::Role(read(kind, json)?),
            PolicyKind::Acl => PolicySpec::Acl(read(kind, json)?),
            PolicyKind::Token => PolicySpec::Token(read(kind, json)?),
            PolicyKind::Device => PolicySpec::Device(read(kind, json)?),
            PolicyKind::Grant => PolicySpec::Grant {
                spec: read(kind, json)?,
                resolved: read(kind, &self.resolved_json)?,
            },
            PolicyKind::Settings => PolicySpec::Settings(read(kind, json)?),
        })
    }

    /// Reads an object that the home node signed. Only a newer version signs what this one cannot
    /// read, so that is left out and named. The value is `None` if too little remains.
    pub fn read(&self) -> Read<Option<PolicySpec>> {
        if let Ok(spec) = self.spec() {
            return Read {
                value: Some(spec),
                unknown: BTreeSet::new(),
            };
        }
        let mut unknown = BTreeSet::new();
        let value = self.pruned(&mut unknown).and_then(|known| known.spec());
        if value.is_err() && unknown.is_empty() {
            unknown.insert(EVERYTHING.to_owned());
        }
        Read {
            value: value.ok(),
            unknown,
        }
    }

    fn pruned(&self, unknown: &mut BTreeSet<String>) -> Result<Self, PolicyError> {
        let prune = match self.kind {
            PolicyKind::Project => prune::<ProjectSpec>,
            PolicyKind::User => prune::<UserSpec>,
            PolicyKind::Group => prune::<GroupSpec>,
            PolicyKind::Role => prune::<RoleSpec>,
            PolicyKind::Acl => prune::<AclSpec>,
            PolicyKind::Token => prune::<TokenSpec>,
            PolicyKind::Device => prune::<DeviceSpec>,
            PolicyKind::Grant => prune::<GrantSpec>,
            PolicyKind::Settings => prune::<FleetSettings>,
        };
        let (spec, paths) = prune(read(self.kind, &self.spec_json)?);
        unknown.extend(paths);
        let mut resolved_json = self.resolved_json.clone();
        if self.kind == PolicyKind::Grant {
            let (resolved, paths) =
                lenient::prune::<GrantResolved>(read(self.kind, &self.resolved_json)?);
            unknown.extend(paths.into_iter().map(|path| format!("resolved.{path}")));
            resolved_json = resolved.to_string().into_bytes();
        }
        Ok(Self {
            spec_json: spec.to_string().into_bytes(),
            resolved_json,
            ..self.clone()
        })
    }
}

/// Stands for an object that nothing could be made of, in the place of a path.
pub const EVERYTHING: &str = "*";

/// Replaces the spec of an entry, or adds the entry.
fn put<S>(
    map: &mut BTreeMap<Name, PolicyEntry<S>>,
    object: &PolicyObject,
    spec: S,
    at: UnixMillis,
) {
    let entry = PolicyEntry::next(map.get(&object.name), object, spec, at);
    map.insert(object.name.clone(), entry);
}

impl<S> PolicyEntry<S> {
    fn next(before: Option<&Self>, object: &PolicyObject, spec: S, at: UnixMillis) -> Self {
        Self {
            spec,
            labels: object.labels.clone(),
            managed_by: object.managed_by.clone(),
            generation: Generation(before.map_or(1, |entry| entry.generation.0 + 1)),
            created_at: before.map_or(at, |entry| entry.created_at),
            updated_at: at,
            revoked: before.is_some_and(|entry| entry.revoked),
        }
    }
}

/// The part of a path before the first field or member below it.
fn section(path: &str) -> &str {
    path.split(['.', '[']).next().unwrap_or(path)
}

/// Something unknown that may be a limit.
struct UnknownLimit<'a> {
    path: &'a str,
    /// It can only be about how much a VM or a project may have. Anything else may be about what
    /// people do with the VMs that are there.
    is_size: bool,
}

/// Defaults only fill in what nobody said, so they are none.
fn unknown_limit(path: &str) -> Option<UnknownLimit<'_>> {
    (section(path) != "defaults").then_some(UnknownLimit {
        path,
        is_size: false,
    })
}

/// Whether something in the settings of a fleet is about another project.
fn is_of_another(path: &str, project: &Name) -> bool {
    let of_one = path.strip_prefix("projectLimits.");
    of_one.is_some_and(|path| section(path) != project.as_str())
}

/// The same for the settings of a fleet, if it is a limit on the project.
fn unknown_limit_on<'a>(path: &'a str, project: &Name) -> Option<UnknownLimit<'a>> {
    if is_of_another(path, project) {
        return None;
    }
    let within = match path.split_once('.') {
        Some(("limits", rest)) => rest,
        Some(("projectLimits", rest)) => rest.split_once('.').map_or("", |(_, rest)| rest),
        _ => return unknown_limit(path),
    };
    Some(UnknownLimit {
        path,
        is_size: matches!(section(within), "vm" | "perNode"),
    })
}

impl Policy {
    /// Everything that a newer version wrote and this one does not know.
    pub fn unknown(&self) -> impl Iterator<Item = (PolicyKind, &Name, &str)> {
        self.unknown.iter().flat_map(|(kind, objects)| {
            objects.iter().flat_map(move |(name, paths)| {
                let paths = paths.iter().map(String::as_str);
                paths.map(move |path| (*kind, name, path))
            })
        })
    }

    /// The paths of one object that this version does not know.
    pub fn unknown_in(&self, kind: PolicyKind, name: &Name) -> impl Iterator<Item = &String> {
        let paths = self.unknown.get(&kind).and_then(|names| names.get(name));
        paths.into_iter().flatten()
    }

    /// What this version does not know of all that counts for the VMs of the project. Limits of
    /// other projects are none of it, and nobody hears of those who asks about this one.
    pub fn unknown_about(&self, project: &Name) -> impl Iterator<Item = (PolicyKind, &str)> {
        let of_project = self.unknown_in(PolicyKind::Project, project);
        let of_project = of_project.map(|path| (PolicyKind::Project, path.as_str()));
        // Whatever they are called: a newer version may have more of these objects than one.
        let settings = self.unknown.get(&PolicyKind::Settings);
        let of_fleet = settings.into_iter().flatten().flat_map(|(_, paths)| paths);
        let of_fleet = of_fleet.filter(|path| !is_of_another(path, project));
        of_project.chain(of_fleet.map(|path| (PolicyKind::Settings, path.as_str())))
    }

    /// Something in the policy that may be a limit on the use of the privilege in the project, and
    /// that only a newer version can enforce.
    pub fn unknown_limit(&self, project: &Name, privilege: Privilege) -> Option<String> {
        let counts = |limit: &UnknownLimit<'_>| {
            privilege.has_limits() && (!limit.is_size || privilege.makes_vms())
        };
        self.unknown_about(project).find_map(|(kind, path)| {
            let (limit, whose) = if kind == PolicyKind::Project {
                (unknown_limit(path), format!("the project {project}"))
            } else {
                (
                    unknown_limit_on(path, project),
                    "the settings of the fleet".to_owned(),
                )
            };
            let limit = limit.filter(counts)?;
            Some(format!("{} of {whose}", limit.path))
        })
    }

    pub fn fleet_settings(&self) -> Option<&PolicyEntry<FleetSettings>> {
        self.settings.get(&Name::fleet_settings())
    }

    /// Whether an object holds something unknown that may be a condition of what it gives. A
    /// privilege in a role is none: the role gives the others all the same.
    pub fn gives_nothing(&self, kind: PolicyKind, name: &Name) -> bool {
        (self.unknown_in(kind, name))
            .any(|path| kind != PolicyKind::Role || !path.starts_with("privileges["))
    }

    /// Whether somebody may act as the user.
    pub fn has_live_user(&self, name: &Name) -> bool {
        let user = self.users.get(name);
        user.is_some_and(|user| !user.spec.disabled) && !self.gives_nothing(PolicyKind::User, name)
    }

    /// The privileges of a role. A role that does not exist has none.
    pub fn role(&self, name: &Name) -> PrivilegeSet {
        BuiltinRole::named(name).map_or_else(
            || {
                self.roles
                    .get(name)
                    .filter(|_| !self.gives_nothing(PolicyKind::Role, name))
                    .map(|role| role.spec.privileges.clone())
                    .unwrap_or_default()
            },
            BuiltinRole::privileges,
        )
    }

    pub fn token(&self, id: &TokenId) -> Option<(&Name, &PolicyEntry<TokenSpec>)> {
        (self.tokens.iter()).find(|(_, entry)| entry.spec.id() == *id)
    }

    pub fn device(&self, id: &DeviceId) -> Option<(&Name, &PolicyEntry<DeviceSpec>)> {
        (self.devices.iter()).find(|(_, entry)| entry.spec.id() == *id)
    }

    /// The user that a Unix account of a node belongs to.
    pub fn local_user(&self, node: &Name, uid: u32) -> Option<&Name> {
        self.users
            .iter()
            .find(|(_, user)| user.spec.local_uids.get(node) == Some(&uid))
            .map(|(name, _)| name)
    }

    /// Whether a put would admit a key that the policy does not know under this name.
    pub fn introduces_key(&self, name: &Name, spec: &PolicySpec) -> bool {
        match spec {
            PolicySpec::Token(token) => self
                .tokens
                .get(name)
                .is_none_or(|old| old.spec.public_key != token.public_key),
            PolicySpec::Device(device) => self
                .devices
                .get(name)
                .is_none_or(|old| old.spec.public_key != device.public_key),
            _ => false,
        }
    }

    /// Checks an object on its own and against the objects it refers to.
    pub fn check(&self, name: &Name, spec: &PolicySpec, nodes: &Nodes) -> Result<(), PolicyError> {
        let user = |name: &Name| {
            (self.contains(PolicyKind::User, name))
                .then_some(())
                .ok_or_else(|| PolicyError::unknown("user", name))
        };
        let role = |name: &Name| {
            (self.contains(PolicyKind::Role, name) || BuiltinRole::named(name).is_some())
                .then_some(())
                .ok_or_else(|| PolicyError::unknown("role", name))
        };
        let node = |name: &Name| {
            (nodes.values().any(|node| node.name == *name))
                .then_some(())
                .ok_or_else(|| PolicyError::unknown("node", name))
        };
        let project = |name: &Name| {
            (self.projects.contains_key(name))
                .then_some(())
                .ok_or_else(|| PolicyError::unknown("project", name))
        };
        // Rights in a project or on a node that is not there would wait for the next one of that
        // name, which may be of somebody else. The id of a node comes from its key, so it is known
        // before the node joins, and comes back with it.
        let place = |path: &ScopePath| match path {
            ScopePath::Project(name) => project(name),
            ScopePath::Node(NodeRef::Name(name)) => node(name),
            ScopePath::Node(NodeRef::Id(id)) if !nodes.contains_key(id) => {
                Err(PolicyError::Invalid {
                    field: "path",
                    reason: "there is no node with this id",
                })
            }
            _ => Ok(()),
        };
        match spec {
            PolicySpec::Project(_) => Ok(()),
            PolicySpec::User(spec) => spec.local_uids.iter().try_for_each(|(on, uid)| {
                node(on)?;
                match self.local_user(on, *uid) {
                    Some(other) if other != name => Err(PolicyError::Invalid {
                        field: "localUids",
                        reason: "another user already has this account",
                    }),
                    _ => Ok(()),
                }
            }),
            PolicySpec::Group(spec) => spec.members.iter().try_for_each(user),
            PolicySpec::Role(spec) => {
                if BuiltinRole::named(name).is_some() {
                    return Err(PolicyError::BuiltinRole(name.clone()));
                }
                if spec.privileges.iter().any(|p| !p.fits_a_role()) {
                    return Err(PolicyError::Invalid {
                        field: "privileges",
                        reason: "self.* and node.rpc cannot be given to a role",
                    });
                }
                Ok(())
            }
            PolicySpec::Acl(spec) => {
                role(&spec.role)?;
                place(&spec.path)?;
                match &spec.subject {
                    Subject::User(name) => user(name),
                    Subject::Group(name) => (self.contains(PolicyKind::Group, name))
                        .then_some(())
                        .ok_or_else(|| PolicyError::unknown("group", name)),
                    Subject::Token(name) => (self.tokens.contains_key(name))
                        .then_some(())
                        .ok_or_else(|| PolicyError::unknown("token", name)),
                    Subject::Service { node: on, .. } => node(on),
                }
            }
            PolicySpec::Token(spec) => {
                user(&spec.owner)?;
                spec.roles.iter().try_for_each(|entry| {
                    role(&entry.role)?;
                    place(&entry.path)
                })
            }
            PolicySpec::Device(spec) => {
                user(&spec.user)?;
                spec.roles_ceiling.iter().try_for_each(role)
            }
            PolicySpec::Grant { spec, resolved } => {
                if let NodeCeiling::Named(names) = &spec.ceilings.nodes {
                    names.iter().try_for_each(node)?;
                }
                self.check_grant(spec, resolved)
            }
            PolicySpec::Settings(_) if *name != Name::fleet_settings() => {
                Err(PolicyError::Invalid {
                    field: "name",
                    reason: "the settings of a fleet are called fleet",
                })
            }
            PolicySpec::Settings(_) => Ok(()),
        }
    }

    pub fn check_delete(&self, kind: PolicyKind, name: &Name) -> Result<(), PolicyError> {
        if kind == PolicyKind::Role && BuiltinRole::named(name).is_some() {
            return Err(PolicyError::BuiltinRole(name.clone()));
        }
        if !self.contains(kind, name) {
            return Err(PolicyError::unknown(kind.key(), name));
        }
        // Whoever wants none has to say so, because that lifts every limit.
        if kind == PolicyKind::Settings && *name == Name::fleet_settings() {
            return Err(PolicyError::Invalid {
                field: "kind",
                reason: "the settings of a fleet can be changed and not deleted",
            });
        }
        // A ceiling cannot be dropped with its role, because the key could do more without it.
        let limits_a_key = (self.devices.values())
            .any(|device| !device.revoked && device.spec.roles_ceiling.as_ref() == Some(name));
        if kind == PolicyKind::Role && limits_a_key {
            return Err(PolicyError::Invalid {
                field: "rolesCeiling",
                reason: "the role limits a device that is not revoked",
            });
        }
        Ok(())
    }

    fn check_grant(&self, spec: &GrantSpec, resolved: &GrantResolved) -> Result<(), PolicyError> {
        if !self.contains(PolicyKind::Project, &spec.project) {
            return Err(PolicyError::unknown("project", &spec.project));
        }
        if spec.privileges.iter().any(|p| !GUEST_GRANTABLE.contains(p)) {
            return Err(PolicyError::Invalid {
                field: "privileges",
                reason: "a guest can never have one of these",
            });
        }
        if resolved.bound.len() > spec.bind.len() {
            return Err(PolicyError::Invalid {
                field: "bind",
                reason: "more VMs are bound than the grant names",
            });
        }
        if !resolved.images.keys().eq(spec.ceilings.images.iter()) {
            return Err(PolicyError::Invalid {
                field: "ceilings.images",
                reason: "every image must have a known digest",
            });
        }
        Ok(())
    }

    /// The object that has the name now, so that no later one of the same name is meant.
    pub fn unique(&self, kind: PolicyKind, name: &Name) -> Option<UniqueName> {
        let id = if kind == PolicyKind::Role && BuiltinRole::named(name).is_some() {
            ObjectId::BUILTIN
        } else {
            *self.ids.get(&kind)?.get(name)?
        };
        let name = name.clone();
        Some(UniqueName { name, id })
    }

    /// Whether the very object that is meant is still there.
    pub fn has(&self, kind: PolicyKind, what: &UniqueName) -> bool {
        self.unique(kind, &what.name).as_ref() == Some(what)
    }

    /// Like [`Policy::has`], and says what is wrong.
    pub fn find(&self, kind: PolicyKind, what: &UniqueName) -> Result<(), PolicyError> {
        match self.unique(kind, &what.name) {
            Some(now) if now == *what => Ok(()),
            Some(_) => Err(PolicyError::Replaced {
                kind: kind.key(),
                name: what.name.clone(),
            }),
            None => Err(PolicyError::unknown(kind.key(), &what.name)),
        }
    }

    /// Whether something that was made in a project is in the one that has the name now. If none has
    /// it, the name can only mean the one that is gone.
    pub fn is_in(&self, made_in: &UniqueName, project: &Name) -> bool {
        let now = self.unique(PolicyKind::Project, project);
        made_in.name == *project && now.is_none_or(|now| now.id == made_in.id)
    }

    /// Stores what could be read of an object that a newer version wrote. An entry that it would
    /// replace stays when nothing could be read, and gives nothing from then on.
    ///
    /// If the object is new, `id` is that of the change that makes it.
    pub fn put_read(
        &mut self,
        object: &PolicyObject,
        read: Read<Option<PolicySpec>>,
        id: ObjectId,
        at: UnixMillis,
    ) {
        if let Some(spec) = read.value {
            self.put(object, spec, id, at);
        }
        if !read.unknown.is_empty() {
            self.remember(object.kind, &object.name, id);
            let names = self.unknown.entry(object.kind).or_default();
            names.insert(object.name.clone(), read.unknown);
        }
    }

    fn remember(&mut self, kind: PolicyKind, name: &Name, id: ObjectId) {
        let ids = self.ids.entry(kind).or_default();
        ids.entry(name.clone()).or_insert(id);
    }

    fn forget_unknown(&mut self, kind: PolicyKind, name: &Name) {
        if let Some(names) = self.unknown.get_mut(&kind) {
            names.remove(name);
            if names.is_empty() {
                self.unknown.remove(&kind);
            }
        }
    }

    /// Runs a change that drops entries, and forgets what was unknown in those.
    fn dropping(&mut self, change: impl FnOnce(&mut Self)) {
        let mut watched: Vec<_> = (self.unknown())
            .map(|(kind, name, _)| (kind, name.clone()))
            .collect();
        watched.retain(|(kind, name)| self.has_entry(*kind, name));
        change(self);
        for (kind, name) in watched {
            if !self.has_entry(kind, &name) {
                self.forget_unknown(kind, &name);
            }
        }
    }

    /// Drops the ids of objects that are gone.
    fn forget_ids(&mut self) {
        let mut ids = std::mem::take(&mut self.ids);
        for (kind, names) in &mut ids {
            names.retain(|name, _| self.contains(*kind, name));
        }
        ids.retain(|_, names| !names.is_empty());
        self.ids = ids;
    }

    /// Stores an object that [`Policy::check`] accepts. If it is new, `id` is that of the change
    /// that makes it.
    pub fn put(&mut self, object: &PolicyObject, spec: PolicySpec, id: ObjectId, at: UnixMillis) {
        if self.contains(object.kind, &object.name) && self.introduces_key(&object.name, &spec) {
            // The new key must not get what was given to the one that had the name before.
            self.delete(object.kind, &object.name);
            match object.kind {
                PolicyKind::Token => drop(self.tokens.remove(&object.name)),
                PolicyKind::Device => drop(self.devices.remove(&object.name)),
                _ => {}
            }
            if let Some(ids) = self.ids.get_mut(&object.kind) {
                ids.remove(&object.name);
            }
        }
        self.forget_unknown(object.kind, &object.name);
        self.remember(object.kind, &object.name, id);
        match spec {
            PolicySpec::Project(spec) => put(&mut self.projects, object, spec, at),
            PolicySpec::User(spec) => put(&mut self.users, object, spec, at),
            PolicySpec::Group(spec) => put(&mut self.groups, object, spec, at),
            PolicySpec::Role(spec) => put(&mut self.roles, object, spec, at),
            PolicySpec::Acl(spec) => put(&mut self.acl, object, spec, at),
            PolicySpec::Token(spec) => put(&mut self.tokens, object, spec, at),
            PolicySpec::Device(spec) => put(&mut self.devices, object, spec, at),
            PolicySpec::Grant { spec, resolved } => {
                let before = self.grants.get(&object.name).map(|grant| &grant.entry);
                let entry = PolicyEntry::next(before, object, *spec, at);
                self.grants
                    .insert(object.name.clone(), GrantEntry { entry, resolved });
            }
            PolicySpec::Settings(spec) => put(&mut self.settings, object, spec, at),
        }
    }

    pub fn contains(&self, kind: PolicyKind, name: &Name) -> bool {
        self.has_entry(kind, name) || self.unknown_in(kind, name).next().is_some()
    }

    fn has_entry(&self, kind: PolicyKind, name: &Name) -> bool {
        match kind {
            PolicyKind::Project => self.projects.contains_key(name),
            PolicyKind::User => self.users.contains_key(name),
            PolicyKind::Group => self.groups.contains_key(name),
            PolicyKind::Role => self.roles.contains_key(name),
            PolicyKind::Acl => self.acl.contains_key(name),
            PolicyKind::Token => self.tokens.contains_key(name),
            PolicyKind::Device => self.devices.contains_key(name),
            PolicyKind::Grant => self.grants.contains_key(name),
            PolicyKind::Settings => self.settings.contains_key(name),
        }
    }

    /// Removes an object and every right that was given to it or on it, so that a later object of
    /// the same name starts with nothing. Keys are revoked and stay on record.
    pub fn delete(&mut self, kind: PolicyKind, name: &Name) {
        self.dropping(|policy| policy.delete_entries(kind, name));
        // A key stays on record, with what is unknown about it.
        if !matches!(kind, PolicyKind::Token | PolicyKind::Device) {
            self.forget_unknown(kind, name);
        }
        self.forget_ids();
    }

    fn delete_entries(&mut self, kind: PolicyKind, name: &Name) {
        match kind {
            PolicyKind::Project => {
                self.projects.remove(name);
                self.drop_path(&ScopePath::Project(name.clone()));
                self.grants
                    .retain(|_, grant| grant.entry.spec.project != *name);
            }
            PolicyKind::User => {
                self.users.remove(name);
                self.drop_subject(&Subject::User(name.clone()));
                for group in self.groups.values_mut() {
                    group.spec.members.remove(name);
                }
                for device in self.devices.values_mut() {
                    device.revoked |= device.spec.user == *name;
                }
                for token in self.tokens.values_mut() {
                    token.revoked |= token.spec.owner == *name;
                }
            }
            PolicyKind::Group => {
                self.groups.remove(name);
                self.drop_subject(&Subject::Group(name.clone()));
            }
            PolicyKind::Role => {
                self.roles.remove(name);
                self.acl.retain(|_, acl| acl.spec.role != *name);
                for token in self.tokens.values_mut() {
                    token.spec.roles.retain(|entry| entry.role != *name);
                }
            }
            PolicyKind::Acl => {
                self.acl.remove(name);
            }
            PolicyKind::Token => {
                self.drop_subject(&Subject::Token(name.clone()));
                if let Some(token) = self.tokens.get_mut(name) {
                    token.revoked = true;
                }
            }
            PolicyKind::Device => {
                if let Some(device) = self.devices.get_mut(name) {
                    device.revoked = true;
                }
            }
            PolicyKind::Grant => {
                self.grants.remove(name);
            }
            PolicyKind::Settings => {
                self.settings.remove(name);
            }
        }
    }

    /// Drops what was given to a subject, and the grants whose author it is.
    fn drop_subject(&mut self, subject: &Subject) {
        self.acl.retain(|_, acl| acl.spec.subject != *subject);
        (self.grants).retain(|_, grant| match (&grant.resolved.creator, subject) {
            (Creator::User(author), Subject::User(name))
            | (Creator::Token(author), Subject::Token(name)) => author.name != *name,
            _ => true,
        });
    }

    fn drop_path(&mut self, path: &ScopePath) {
        self.acl.retain(|_, acl| acl.spec.path != *path);
        for token in self.tokens.values_mut() {
            token.spec.roles.retain(|entry| entry.path != *path);
        }
    }

    /// Drops everything that is said about a removed node. Its name may be given to another
    /// machine, and the machine itself may join again. Neither must inherit any of it.
    pub fn forget_node(&mut self, id: NodeId, name: &Name) {
        self.dropping(|policy| policy.forget_node_in_entries(id, name));
        self.forget_ids();
    }

    fn forget_node_in_entries(&mut self, id: NodeId, name: &Name) {
        for user in self.users.values_mut() {
            user.spec.local_uids.remove(name);
        }
        for node in [NodeRef::Name(name.clone()), NodeRef::Id(id)] {
            self.drop_path(&ScopePath::Node(node));
        }
        let is_its_service =
            |subject: &Subject| matches!(subject, Subject::Service { node, .. } if node == name);
        (self.acl).retain(|_, acl| !is_its_service(&acl.spec.subject));
        (self.grants).retain(|_, grant| match &grant.resolved.creator {
            Creator::Service { node, .. } | Creator::LocalAdmin { node, .. } => *node != id,
            Creator::User(_) | Creator::Token(_) => true,
        });
        for grant in self.grants.values_mut() {
            if let NodeCeiling::Named(names) = &mut grant.entry.spec.ceilings.nodes {
                names.remove(name);
            }
        }
    }

    /// Keeps everything that is said about a node attached to it when its name changes.
    pub fn rename_node(&mut self, from: &Name, to: &Name) {
        let rename_path = |path: &mut ScopePath| {
            if *path == ScopePath::Node(NodeRef::Name(from.clone())) {
                *path = ScopePath::Node(NodeRef::Name(to.clone()));
            }
        };
        for user in self.users.values_mut() {
            if let Some(uid) = user.spec.local_uids.remove(from) {
                user.spec.local_uids.insert(to.clone(), uid);
            }
        }
        for acl in self.acl.values_mut() {
            rename_path(&mut acl.spec.path);
            if let Subject::Service { node, .. } = &mut acl.spec.subject
                && node == from
            {
                *node = to.clone();
            }
        }
        for token in self.tokens.values_mut() {
            for role in &mut token.spec.roles {
                rename_path(&mut role.path);
            }
        }
        for grant in self.grants.values_mut() {
            if let NodeCeiling::Named(names) = &mut grant.entry.spec.ceilings.nodes
                && names.remove(from)
            {
                names.insert(to.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Privilege,
        testing::{World, acl, creator, device_key, grant, name, node, public, user, vm},
    };

    fn invalid(field: &'static str) -> impl Fn(&PolicyError) -> bool {
        move |error| matches!(error, PolicyError::Invalid { field: at, .. } if *at == field)
    }

    fn unknown(kind: &'static str) -> impl Fn(&PolicyError) -> bool {
        move |error| matches!(error, PolicyError::Unknown { kind: of, .. } if *of == kind)
    }

    fn role(privilege: Privilege) -> PolicySpec {
        PolicySpec::Role(RoleSpec {
            privileges: [privilege].into(),
            ..Default::default()
        })
    }

    fn grant_with(change: impl Fn(&mut GrantSpec, &mut GrantResolved)) -> PolicySpec {
        let PolicySpec::Grant {
            mut spec,
            mut resolved,
        } = grant(creator(user("alice")))
        else {
            unreachable!()
        };
        change(&mut spec, &mut resolved);
        PolicySpec::Grant { spec, resolved }
    }

    #[test]
    fn bad_objects_are_refused() {
        type Expect = Box<dyn Fn(&PolicyError) -> bool>;
        let uid = |node: &str| {
            PolicySpec::User(UserSpec {
                local_uids: [(name(node), 1000)].into(),
                ..Default::default()
            })
        };
        let nowhere = format!("/nodes/{}", node(99));
        let token_on = |path: &str| {
            PolicySpec::Token(TokenSpec {
                owner: name("bob"),
                public_key: public(10),
                roles: vec![TokenRole {
                    path: path.parse().unwrap(),
                    role: name("viewer"),
                    propagate: true,
                }],
                expires_at: None,
            })
        };
        let mut world = World::new();
        let cases: Vec<(&str, PolicySpec, Expect)> = vec![
            (
                "admin",
                role(Privilege::VmRead),
                Box::new(|e| matches!(e, PolicyError::BuiltinRole(_))),
            ),
            (
                "guests",
                role(Privilege::SelfRead),
                Box::new(invalid("privileges")),
            ),
            (
                "nodes",
                role(Privilege::NodeRpc),
                Box::new(invalid("privileges")),
            ),
            ("mallory", uid("home"), Box::new(invalid("localUids"))),
            ("mallory", uid("nowhere"), Box::new(unknown("node"))),
            (
                "team",
                PolicySpec::Group(GroupSpec {
                    members: [name("nobody")].into(),
                }),
                Box::new(unknown("user")),
            ),
            (
                "a",
                acl("/", user("nobody"), "admin", true),
                Box::new(unknown("user")),
            ),
            (
                "a",
                acl("/", user("bob"), "wizard", true),
                Box::new(unknown("role")),
            ),
            (
                "a",
                acl("/", Subject::Group(name("nobody")), "admin", true),
                Box::new(unknown("group")),
            ),
            (
                "a",
                acl("/", Subject::Token(name("none")), "admin", true),
                Box::new(unknown("token")),
            ),
            (
                "a",
                acl(
                    "/",
                    Subject::Service {
                        name: name("nix"),
                        node: name("nowhere"),
                    },
                    "admin",
                    true,
                ),
                Box::new(unknown("node")),
            ),
            (
                "a",
                acl("/projects/none", user("bob"), "viewer", true),
                Box::new(unknown("project")),
            ),
            (
                "a",
                acl("/nodes/nowhere", user("bob"), "viewer", true),
                Box::new(unknown("node")),
            ),
            (
                "t",
                token_on("/projects/none"),
                Box::new(unknown("project")),
            ),
            ("t", token_on("/nodes/nowhere"), Box::new(unknown("node"))),
            (
                "a",
                acl(&nowhere, user("bob"), "viewer", true),
                Box::new(invalid("path")),
            ),
            ("t", token_on(&nowhere), Box::new(invalid("path"))),
            (
                "g",
                grant_with(|spec, _| spec.project = name("none")),
                Box::new(unknown("project")),
            ),
            (
                "g",
                grant_with(|spec, _| spec.privileges.extend([Privilege::VmConfigure])),
                Box::new(invalid("privileges")),
            ),
            (
                "g",
                grant_with(|_, resolved| {
                    resolved.bound.extend([(vm(9), node(1))]);
                }),
                Box::new(invalid("bind")),
            ),
            (
                "g",
                grant_with(|_, resolved| resolved.images.clear()),
                Box::new(invalid("ceilings.images")),
            ),
            (
                "g",
                grant_with(|spec, _| {
                    spec.ceilings.nodes = NodeCeiling::Named([name("nowhere")].into())
                }),
                Box::new(unknown("node")),
            ),
        ];
        let before = world.policy.clone();
        for (called, spec, expected) in cases {
            let error = world.try_put(called, spec.clone()).unwrap_err();
            assert!(expected(&error), "{called} {spec:?}: {error}");
        }
        assert_eq!(world.policy, before);
    }

    #[test]
    fn a_revoked_key_stays_revoked() {
        let mut world = World::new();
        world.policy.delete(PolicyKind::Device, &name("bob"));
        // Whoever declares the device goes on doing so, which must not fail or bring it back.
        let device = world.policy.devices[&name("bob")].spec.clone();
        world.put("bob", PolicySpec::Device(device));
        assert!(world.policy.devices[&name("bob")].revoked);
    }

    /// Everything that refers to an object named `x`, and what is left of it without the object.
    #[test]
    fn an_object_with_a_reused_name_starts_with_nothing() {
        let service = Subject::Service {
            name: name("nix"),
            node: name("home"),
        };
        for kind in PolicyKind::ALL {
            let mut world = World::new();
            world.role("x", &[Privilege::VmRead]);
            world.put("x", PolicySpec::Project(ProjectSpec::default()));
            world.put("x", PolicySpec::User(UserSpec::default()));
            world.put("x", PolicySpec::Group(GroupSpec::default()));
            let members = [name("x")].into();
            world.put("crew", PolicySpec::Group(GroupSpec { members }));
            let device = DeviceSpec {
                user: name("bob"),
                public_key: public(9),
                roles_ceiling: None,
                expires_at: None,
            };
            world.put("x", PolicySpec::Device(device));
            let token_role = |path: &str, role: &str| TokenRole {
                path: path.parse().unwrap(),
                role: name(role),
                propagate: true,
            };
            let token = |public_key, roles| {
                PolicySpec::Token(TokenSpec {
                    owner: name("bob"),
                    public_key,
                    roles,
                    expires_at: None,
                })
            };
            world.put("x", token(public(10), Vec::new()));
            let roles = vec![
                token_role("/projects/x", "viewer"),
                token_role("/projects/lab", "x"),
            ];
            world.put("other", token(public(11), roles));
            for (called, subject) in [
                ("user", user("x")),
                ("group", Subject::Group(name("x"))),
                ("token", Subject::Token(name("x"))),
                ("service", service.clone()),
            ] {
                if let Some(author) = world.creator(&subject) {
                    world.put(&format!("by-{called}"), grant(author));
                }
                world.allow(
                    &format!("to-{called}"),
                    "/projects/lab",
                    subject.clone(),
                    "viewer",
                );
            }
            world.allow("role", "/projects/lab", user("eve"), "x");
            world.allow("project", "/projects/x", user("eve"), "viewer");
            world.allow("x", "/projects/lab", user("eve"), "viewer");
            let in_project = grant_with(|spec, _| spec.project = name("x"));
            world.put("project", in_project);
            world.put("x", grant(creator(user("alice"))));

            let entries = |world: &World| {
                let mut left: Vec<_> = (world.policy.acl.keys())
                    .map(|entry| format!("acl {entry}"))
                    .chain((world.policy.grants.keys()).map(|entry| format!("grant {entry}")))
                    .collect();
                let roles = world.policy.tokens[&name("other")].spec.roles.iter();
                left.extend(roles.map(|entry| format!("token {} {}", entry.path, entry.role)));
                left
            };
            let before = entries(&world);
            world.policy.delete(*kind, &name("x"));
            let after = entries(&world);
            let gone: Vec<_> = (before.iter())
                .filter(|entry| !after.contains(entry))
                .map(String::as_str)
                .collect();
            let expected: &[&str] = match kind {
                PolicyKind::Project => {
                    &["acl project", "grant project", "token /projects/x viewer"]
                }
                PolicyKind::User => &["acl to-user", "grant by-user"],
                PolicyKind::Group => &["acl to-group"],
                PolicyKind::Role => &["acl role", "token /projects/lab x"],
                PolicyKind::Token => &["acl to-token", "grant by-token"],
                PolicyKind::Acl => &["acl x"],
                PolicyKind::Grant => &["grant x"],
                PolicyKind::Device | PolicyKind::Settings => &[],
            };
            assert_eq!(gone, expected, "{kind}");
            let still_member = world.policy.groups[&name("crew")]
                .spec
                .members
                .contains(&name("x"));
            assert_eq!(still_member, *kind != PolicyKind::User);
        }
    }

    #[test]
    fn a_later_object_of_the_same_name_is_another_one() {
        // Nobody can delete the settings, so there is never a later one.
        let kinds = PolicyKind::ALL.iter();
        for kind in kinds.filter(|kind| **kind != PolicyKind::Settings) {
            let mut world = World::new();
            world.role("x", &[Privilege::VmRead]);
            world.put("x", PolicySpec::Project(ProjectSpec::default()));
            world.put("x", PolicySpec::User(UserSpec::default()));
            world.put("x", PolicySpec::Group(GroupSpec::default()));
            world.allow("x", "/projects/x", user("x"), "viewer");
            let key = |n| DeviceSpec {
                user: name("x"),
                public_key: public(n),
                roles_ceiling: None,
                expires_at: None,
            };
            world.put("x", PolicySpec::Device(key(9)));
            let token = |n| TokenSpec {
                owner: name("x"),
                public_key: public(n),
                roles: Vec::new(),
                expires_at: None,
            };
            world.put("x", PolicySpec::Token(token(10)));
            world.put("x", grant(creator(user("alice"))));
            let spec = |policy: &Policy| match kind {
                PolicyKind::Project => PolicySpec::Project(ProjectSpec::default()),
                PolicyKind::User => PolicySpec::User(UserSpec::default()),
                PolicyKind::Group => PolicySpec::Group(GroupSpec::default()),
                PolicyKind::Role => PolicySpec::Role(RoleSpec::default()),
                PolicyKind::Acl => acl("/projects/lab", user("bob"), "viewer", true),
                PolicyKind::Token => {
                    let same = policy.token(&token(10).id()).is_some();
                    PolicySpec::Token(token(if same { 11 } else { 10 }))
                }
                PolicyKind::Device => {
                    let same = policy.device(&key(9).id()).is_some();
                    PolicySpec::Device(key(if same { 11 } else { 9 }))
                }
                PolicyKind::Grant => grant(creator(user("alice"))),
                PolicyKind::Settings => unreachable!(),
            };
            let first = world.policy.unique(*kind, &name("x")).unwrap();
            if !matches!(kind, PolicyKind::Token | PolicyKind::Device) {
                world.put("x", spec(&world.policy));
                assert!(world.policy.has(*kind, &first), "{kind}: a change");
                world.policy.delete(*kind, &name("x"));
                let gone = world.policy.find(*kind, &first);
                assert!(unknown(kind.key())(&gone.unwrap_err()), "{kind}");
            }
            world.put("x", spec(&world.policy));
            let error = world.policy.find(*kind, &first).unwrap_err();
            assert!(matches!(error, PolicyError::Replaced { .. }), "{kind}");
            let second = world.policy.unique(*kind, &name("x")).unwrap();
            assert!(world.policy.has(*kind, &second));
            assert_ne!(first, second);
        }
    }

    #[test]
    fn a_built_in_role_is_always_the_same_one() {
        let admin = Policy::default().unique(PolicyKind::Role, &name("admin"));
        assert_eq!(
            admin,
            World::new().policy.unique(PolicyKind::Role, &name("admin"))
        );
        assert_eq!(admin.unwrap().id, ObjectId::BUILTIN);
    }

    #[test]
    fn a_deleted_user_loses_its_keys() {
        let mut world = World::new();
        world.policy.delete(PolicyKind::User, &name("bob"));
        assert!(world.policy.devices[&name("bob")].revoked);
        assert!(world.policy.tokens[&name("ci")].revoked);
    }

    #[test]
    fn a_role_that_limits_a_device_stays() {
        let mut world = World::new();
        world.role("x", &[Privilege::VmRead]);
        let mut device = world.policy.devices[&name("bob")].spec.clone();
        device.roles_ceiling = Some(name("x"));
        world.put("bob", PolicySpec::Device(device));
        let error = world.policy.check_delete(PolicyKind::Role, &name("x"));
        assert!(invalid("rolesCeiling")(&error.unwrap_err()));
        world.policy.delete(PolicyKind::Device, &name("bob"));
        assert_eq!(
            world.policy.check_delete(PolicyKind::Role, &name("x")),
            Ok(())
        );
    }

    #[test]
    fn a_removed_node_leaves_nothing_behind() {
        let mut world = World::new();
        let id = node(1);
        assert_eq!(world.nodes[&id].name, name("home"));
        let service = Subject::Service {
            name: name("nix"),
            node: name("home"),
        };
        world.allow("on-home", "/nodes/home", user("eve"), "operator");
        world.allow("on-id", &format!("/nodes/{id}"), user("eve"), "operator");
        world.allow("service", "/", service.clone(), "viewer");
        let author = world.creator(&service).unwrap();
        world.put("by-service", grant(author));
        let root = Creator::LocalAdmin { node: id, uid: 0 };
        world.put("by-root", grant(root));
        world.policy.forget_node(id, &name("home"));
        assert_eq!(world.policy.local_user(&name("home"), 1000), None);
        for gone in ["on-home", "on-id", "service"] {
            assert!(!world.policy.acl.contains_key(&name(gone)), "{gone}");
        }
        for gone in ["by-service", "by-root"] {
            assert!(!world.policy.grants.contains_key(&name(gone)), "{gone}");
        }
        let ceilings = &world.policy.grants[&name("agents")].entry.spec.ceilings;
        assert_eq!(ceilings.nodes, NodeCeiling::Named([name("attic")].into()));
    }

    #[test]
    fn a_renamed_node_keeps_what_was_said_about_it() {
        let mut world = World::new();
        let service = Subject::Service {
            name: name("nix"),
            node: name("home"),
        };
        world.allow("on-home", "/nodes/home", service, "operator");
        world.policy.rename_node(&name("home"), &name("den"));
        assert_eq!(
            world.policy.local_user(&name("den"), 1000),
            Some(&name("alice"))
        );
        let AclSpec { path, subject, .. } = &world.policy.acl[&name("on-home")].spec;
        assert_eq!(path.to_string(), "/nodes/den");
        assert_eq!(
            *subject,
            Subject::Service {
                name: name("nix"),
                node: name("den")
            }
        );
        let ceilings = &world.policy.grants[&name("agents")].entry.spec.ceilings;
        assert_eq!(
            ceilings.nodes,
            NodeCeiling::Named([name("attic"), name("den")].into())
        );
    }

    #[test]
    fn objects_survive_signing_format() {
        let world = World::new();
        let grant = &world.policy.grants[&name("agents")];
        let specs = [
            PolicySpec::Device(world.policy.devices[&name("bob")].spec.clone()),
            PolicySpec::Token(world.policy.tokens[&name("ci")].spec.clone()),
            PolicySpec::Acl(world.policy.acl[&name("admins")].spec.clone()),
            PolicySpec::Grant {
                spec: Box::new(grant.entry.spec.clone()),
                resolved: grant.resolved.clone(),
            },
        ];
        for spec in specs {
            let object = PolicyObject::new(name("x"), Labels::default(), None, &spec).unwrap();
            assert_eq!(object.kind, spec.kind());
            assert_eq!(object.spec(), Ok(spec));
        }
    }

    #[test]
    fn a_spec_with_unknown_or_misplaced_parts_is_unreadable() {
        let object = |kind, spec_json: &str, resolved_json: &str| PolicyObject {
            kind,
            name: name("x"),
            labels: Labels::default(),
            managed_by: None,
            spec_json: spec_json.into(),
            resolved_json: resolved_json.into(),
        };
        for bad in [
            object(PolicyKind::Project, r#"{"later":1}"#, ""),
            object(PolicyKind::Project, "{}", "{}"),
            object(PolicyKind::Grant, r#"{"project":"lab"}"#, ""),
            object(PolicyKind::Role, "", ""),
        ] {
            assert!(
                matches!(bad.spec(), Err(PolicyError::Unreadable { .. })),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_put_with_another_key_introduces_it() {
        let world = World::new();
        let known = world.policy.devices[&name("bob")].spec.clone();
        assert_eq!(known.public_key, public(device_key("bob")));
        let other = DeviceSpec {
            public_key: public(9),
            ..known.clone()
        };
        assert!(
            !world
                .policy
                .introduces_key(&name("bob"), &PolicySpec::Device(known))
        );
        assert!(
            world
                .policy
                .introduces_key(&name("bob"), &PolicySpec::Device(other))
        );
    }
}
