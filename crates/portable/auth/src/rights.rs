use std::collections::BTreeSet;

use roost_types::{Manager, Name, NodeId, ParseError, TokenId, UniqueName, UnixMillis};

use crate::{
    AllowReason, AuthContext, BuiltinRole, Creator, Denied, DenyCode, Policy, PolicyEntry,
    PolicyKind, Principal, Privilege, PrivilegeSet, ScopePath, Subject, Target, TargetKind,
    TokenSpec, UserVia,
};

/// The one service that has a role without an ACL entry, on the node it runs on.
pub const CONVERGER: &str = "nix";

/// Whether a manager of this name is a program that roost knows, and not only a tag.
pub(crate) fn is_service(name: &Name) -> bool {
    name.as_str() == CONVERGER
}

/// Which manager the caller of a request means by the one that it names.
///
/// Every node has its own configuration, and those of two nodes may declare objects of the same
/// name. So whatever is on one node belongs to the service of a node. What the whole fleet shares
/// belongs to that of the home node, whichever node that is by now.
pub fn manager_meant(
    named: Manager,
    caller: &Principal,
    is_shared: bool,
) -> Result<Manager, ParseError> {
    let refuse = |reason| Err(ParseError::new("Manager", reason));
    if !is_service(&named.name) {
        return match named.node {
            Some(_) => refuse("only the service nix belongs to a node"),
            None => Ok(named),
        };
    }
    if is_shared {
        return Ok(named.name.into());
    }
    match named.node.or(caller.node()) {
        Some(node) => Ok(Manager::on(named.name, node)),
        None => refuse("must say of which node it is, like nix@<id of the node>"),
    }
}

/// Privileges that one ACL entry, or one role of a token, gives at a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Holding {
    pub source: Name,
    /// Whom the entry names. A user can have it through a group. None for a role of a token.
    pub to: Option<Subject>,
    /// The role, if somebody can change what is in it.
    pub role: Option<Name>,
    pub path: ScopePath,
    pub propagate: bool,
    pub privileges: PrivilegeSet,
}

impl Holding {
    fn covers(&self, cx: &AuthContext<'_>, target: &Target) -> bool {
        let is_there =
            !matches!(self.path, ScopePath::Project(_)) || target.is_in_its_project(cx.policy);
        is_there && target.is_covered_by(&self.path, self.propagate, cx.nodes)
    }
}

/// What somebody may do, before it is clear to what. Every kind of caller except a guest ends up
/// here, so there is one place that says what a role covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Rights {
    /// Root on the home node.
    Everything,
    /// Root on a node, which counts for that node's own objects and there only.
    OwnNode(NodeId),
    Held {
        /// Each layer must allow. Within a layer, holdings only add.
        layers: Vec<Vec<Holding>>,
        /// Cuts whatever it lacks.
        ceiling: Option<PrivilegeSet>,
    },
}

pub(crate) fn live(
    revoked: bool,
    expires_at: Option<UnixMillis>,
    now: UnixMillis,
) -> Result<(), Denied> {
    if revoked {
        return Err(Denied::new(DenyCode::Revoked, "the key was revoked"));
    }
    if expires_at.is_some_and(|end| end <= now) {
        return Err(Denied::new(DenyCode::Expired, "the key has expired"));
    }
    Ok(())
}

/// A key that a newer version of roost knows a condition of is good for nothing here.
fn readable(policy: &Policy, kind: PolicyKind, name: &Name) -> Result<(), Denied> {
    if policy.gives_nothing(kind, name) {
        return Err(Denied::needs_update(format_args!("the {kind} {name}")));
    }
    Ok(())
}

impl Rights {
    /// Step 1 of [`crate::authorize`] and what the principal holds. Fails when it is not live.
    pub fn of(cx: &AuthContext<'_>, who: &Principal) -> Result<Self, Denied> {
        match who {
            Principal::User { user, via } => {
                let ceiling = match via {
                    UserVia::Device(id) => {
                        let (name, device) = (cx.policy.device(id))
                            .filter(|(_, device)| device.spec.user == *user)
                            .ok_or_else(|| {
                                Denied::new(DenyCode::Revoked, "the device is not the user's")
                            })?;
                        live(device.revoked, device.spec.expires_at, cx.now)?;
                        readable(cx.policy, PolicyKind::Device, name)?;
                        (device.spec)
                            .roles_ceiling
                            .as_ref()
                            .map(|role| cx.policy.role(role))
                    }
                    UserVia::LocalSocket { node, uid } => {
                        let mapped = (cx.nodes.get(node))
                            .and_then(|node| cx.policy.local_user(&node.name, *uid));
                        if mapped != Some(user) {
                            return Err(Denied::new(
                                DenyCode::Revoked,
                                "the local account is not the user's",
                            ));
                        }
                        None
                    }
                };
                let layers = vec![of_user(cx.policy, user)?];
                Ok(Self::Held { layers, ceiling })
            }
            Principal::Token { id, owner, .. } => of_token(cx, id, Some(owner)),
            Principal::Service { name, node } => Ok(of_service(cx, name, node)),
            Principal::LocalAdmin { node, .. } => Ok(Self::of_local_admin(cx, *node)),
            Principal::Workload(_) | Principal::Node { .. } => Ok(Self::Held {
                layers: Vec::new(),
                ceiling: Some(PrivilegeSet::new()),
            }),
        }
    }

    /// What the author of a grant can do now, whichever credential was used to write it.
    pub fn of_creator(cx: &AuthContext<'_>, creator: &Creator) -> Result<Self, Denied> {
        let found = |kind, who: &UniqueName| {
            (cx.policy.find(kind, who))
                .map(|()| who.name.clone())
                .map_err(|error| Denied::new(DenyCode::Revoked, error.to_string()))
        };
        match creator {
            Creator::LocalAdmin { node, .. } => Ok(Self::of_local_admin(cx, *node)),
            Creator::Service { name, node } => Ok(of_service(cx, name, node)),
            Creator::User(user) => {
                Self::of_subject(cx, &Subject::User(found(PolicyKind::User, user)?))
            }
            Creator::Token(token) => {
                Self::of_subject(cx, &Subject::Token(found(PolicyKind::Token, token)?))
            }
        }
    }

    /// What whoever has the name now can do, with any credential.
    pub fn of_subject(cx: &AuthContext<'_>, who: &Subject) -> Result<Self, Denied> {
        let gone = |what: &str| Denied::new(DenyCode::Revoked, format!("the {what} is gone"));
        match who {
            Subject::User(user) => Ok(Self::Held {
                layers: vec![of_user(cx.policy, user)?],
                ceiling: None,
            }),
            Subject::Token(name) => {
                let token = cx.policy.tokens.get(name).ok_or_else(|| gone("token"))?;
                of_token(cx, &token.spec.id(), None)
            }
            Subject::Service { name, node } => {
                let node = crate::node::node_named(cx.nodes, node).ok_or_else(|| gone("node"))?;
                Ok(of_service(cx, name, &node.id))
            }
            Subject::Group(_) => Err(Denied::new(
                DenyCode::Revoked,
                "nobody can sign in as a group",
            )),
        }
    }

    fn of_local_admin(cx: &AuthContext<'_>, node: NodeId) -> Self {
        if node == cx.home {
            Self::Everything
        } else {
            Self::OwnNode(node)
        }
    }

    pub fn on(&self, cx: &AuthContext<'_>, target: &Target) -> PrivilegeSet {
        let admin = || BuiltinRole::Admin.privileges();
        match self {
            Self::Everything => admin(),
            Self::OwnNode(node) => {
                if *node == cx.me && target.node == Some(*node) {
                    return admin();
                }
                let read = match target.kind {
                    TargetKind::Node => Some(Privilege::NodeRead),
                    TargetKind::Fleet => Some(Privilege::FleetRead),
                    _ => None,
                };
                read.into_iter().collect()
            }
            Self::Held { layers, ceiling } => {
                let layer = |holdings: &Vec<Holding>| -> PrivilegeSet {
                    (holdings.iter())
                        .filter(|held| held.covers(cx, target))
                        .flat_map(|held| held.privileges.iter().copied())
                        .collect()
                };
                (layers.iter().map(layer))
                    .chain(ceiling.clone())
                    .reduce(|a, b| a.intersection(&b).copied().collect())
                    .unwrap_or_default()
            }
        }
    }

    /// Why the privilege is held on the target, if it is.
    pub fn reason(
        &self,
        cx: &AuthContext<'_>,
        privilege: Privilege,
        target: &Target,
    ) -> Option<AllowReason> {
        if !self.on(cx, target).contains(&privilege) {
            return None;
        }
        let Self::Held { layers, .. } = self else {
            return Some(AllowReason::LocalAdmin);
        };
        let held = (layers.first()?.iter())
            .find(|held| held.privileges.contains(&privilege) && held.covers(cx, target))?;
        Some(AllowReason::Acl {
            entry: held.source.clone(),
        })
    }

    /// Whether these rights include every privilege everywhere.
    pub fn is_admin(&self) -> bool {
        let Self::Held { layers, ceiling } = self else {
            return *self == Self::Everything;
        };
        let admin = BuiltinRole::Admin.privileges();
        let covers = |holdings: &Vec<Holding>| {
            let held: PrivilegeSet = (holdings.iter())
                .filter(|held| held.path == ScopePath::Root && held.propagate)
                .flat_map(|held| held.privileges.iter().copied())
                .collect();
            admin.is_subset(&held)
        };
        !layers.is_empty()
            && layers.iter().all(covers)
            && ceiling
                .as_ref()
                .is_none_or(|ceiling| admin.is_subset(ceiling))
    }

    pub fn paths(&self) -> BTreeSet<&ScopePath> {
        let Self::Held { layers, .. } = self else {
            return BTreeSet::new();
        };
        layers.iter().flatten().map(|held| &held.path).collect()
    }
}

/// The name of a role that is not built in.
pub(crate) fn own_role(role: &Name) -> Option<Name> {
    BuiltinRole::named(role).is_none().then(|| role.clone())
}

pub(crate) fn entries(policy: &Policy, matches: impl Fn(&Subject) -> bool) -> Vec<Holding> {
    (policy.acl.iter())
        .filter(|(name, acl)| {
            matches(&acl.spec.subject) && !policy.gives_nothing(PolicyKind::Acl, name)
        })
        .map(|(name, acl)| Holding {
            source: name.clone(),
            to: Some(acl.spec.subject.clone()),
            role: own_role(&acl.spec.role),
            path: acl.spec.path.clone(),
            propagate: acl.spec.propagate,
            privileges: policy.role(&acl.spec.role),
        })
        .collect()
}

fn of_user(policy: &Policy, user: &Name) -> Result<Vec<Holding>, Denied> {
    if !policy.has_live_user(user) {
        return Err(Denied::new(
            DenyCode::Disabled,
            format!("the user {user} is disabled or gone"),
        ));
    }
    Ok(entries_for_user(policy, user))
}

/// What a user has been given, also through groups.
pub(crate) fn entries_for_user(policy: &Policy, user: &Name) -> Vec<Holding> {
    entries(policy, |subject| match subject {
        Subject::User(name) => name == user,
        Subject::Group(name) => {
            (policy.groups.get(name)).is_some_and(|group| group.spec.members.contains(user))
                && !policy.gives_nothing(PolicyKind::Group, name)
        }
        Subject::Token(_) | Subject::Service { .. } => false,
    })
}

/// What a token has been given. It can do the part of this that its owner can do.
pub(crate) fn given_to_token(
    policy: &Policy,
    name: &Name,
    token: &PolicyEntry<TokenSpec>,
) -> Vec<Holding> {
    let mut given = entries(
        policy,
        |subject| matches!(subject, Subject::Token(token) if token == name),
    );
    given.extend(token.spec.roles.iter().map(|role| Holding {
        source: name.clone(),
        to: None,
        role: own_role(&role.role),
        path: role.path.clone(),
        propagate: role.propagate,
        privileges: policy.role(&role.role),
    }));
    given
}

fn of_token(cx: &AuthContext<'_>, id: &TokenId, owner: Option<&Name>) -> Result<Rights, Denied> {
    let (name, token) = (cx.policy.token(id))
        .filter(|(_, token)| owner.is_none_or(|owner| *owner == token.spec.owner))
        .ok_or_else(|| Denied::new(DenyCode::Revoked, "the token is gone"))?;
    live(token.revoked, token.spec.expires_at, cx.now)?;
    readable(cx.policy, PolicyKind::Token, name)?;
    let given = given_to_token(cx.policy, name, token);
    Ok(Rights::Held {
        layers: vec![of_user(cx.policy, &token.spec.owner)?, given],
        ceiling: None,
    })
}

fn of_service(cx: &AuthContext<'_>, name: &Name, node: &NodeId) -> Rights {
    let on = cx.nodes.get(node).map(|node| &node.name);
    let mut held = entries(
        cx.policy,
        |subject| matches!(subject, Subject::Service { name: service, node } if service == name && Some(node) == on),
    );
    if is_service(name) && *node == cx.me {
        held.push(Holding {
            source: name.clone(),
            to: None,
            role: None,
            path: ScopePath::Root,
            propagate: true,
            privileges: BuiltinRole::Converger.privileges(),
        });
    }
    Rights::Held {
        layers: vec![held],
        ceiling: None,
    }
}

#[cfg(test)]
mod tests {
    use roost_types::DeviceId;

    use super::*;

    #[test]
    fn a_service_manages_for_its_node_what_is_on_one() {
        let (attic, cellar) = (NodeId::new([1; 16]), NodeId::new([2; 16]));
        let nix = || CONVERGER.parse::<Name>().unwrap();
        let service = Principal::Service {
            name: nix(),
            node: attic,
        };
        let root = Principal::LocalAdmin {
            node: attic,
            uid: 0,
            manifest: None,
        };
        let away = Principal::User {
            user: "ana".parse().unwrap(),
            via: UserVia::Device(DeviceId::new([3; 16])),
        };
        let meant = |text: &str, caller: &Principal, is_shared| {
            manager_meant(text.parse().unwrap(), caller, is_shared).ok()
        };
        let (here, there) = (Manager::on(nix(), attic), Manager::on(nix(), cellar));
        for caller in [&service, &root] {
            assert_eq!(meant("nix", caller, false).as_ref(), Some(&here));
        }
        for caller in [&service, &root, &away] {
            let named = meant(&there.to_string(), caller, false);
            assert_eq!(named.as_ref(), Some(&there));
            // Whichever node becomes the home goes on with what the fleet shares.
            for text in ["nix".to_owned(), there.to_string()] {
                assert_eq!(meant(&text, caller, true), Some(nix().into()));
            }
            let tofu = meant("tofu", caller, false).unwrap();
            assert_eq!(tofu.to_string(), "tofu");
            assert_eq!(meant(&format!("tofu@{attic}"), caller, false), None);
        }
        assert_eq!(meant("nix", &away, false), None);
    }
}
