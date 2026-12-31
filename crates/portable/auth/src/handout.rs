//! The rule that nobody hands out what they do not hold. It compares what everyone can do before
//! and after a change, so it needs no list of the ways in which a change can give rights away.
//!
//! It asks this twice: about now, and about ever. A right can wait for somebody who enables a user,
//! fills a group or gives a role away. It can also wait behind another right that says the same, until
//! somebody takes that one away. They look at what they do and not at what waits for it, so whoever
//! writes a right answers for all that can come of it.

use std::collections::{BTreeMap, BTreeSet};

use roost_types::{DeviceId, Name, NodeId, ObjectId, Reach, TokenId, UnixMillis, VmId, VolumeRef};

use crate::{
    Approval, AuthContext, BuiltinRole, Denied, DenyCode, GrantResolved, GrantSpec, NodeCeiling,
    NodeFacts, Policy, PolicyChange, PolicyError, PolicySpec, Principal, Privilege, PrivilegeSet,
    ScopePath, Subject, Target, UserVia,
    node::node_named,
    rights::{Holding, Rights, entries, entries_for_user, given_to_token, live, own_role},
};

/// Whoever may gain something. Keys are known by their id, because a key that takes over the name
/// of another one is somebody else. A key or an account that acts for another user is, too.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Party {
    User(Name),
    /// Whoever joins it.
    Group(Name),
    /// Whoever is given it, on whatever path.
    Role(Name),
    Device {
        id: DeviceId,
        user: Name,
    },
    Token {
        id: TokenId,
        owner: Name,
    },
    Service {
        name: Name,
        node: Name,
    },
    Account {
        node: NodeId,
        uid: u32,
        user: Name,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum When {
    Now,
    /// As if everybody was enabled and every group had a member, at a time when the keys in
    /// question have not ended. A key has the rights that its user may ever get. Each right counts
    /// by itself, because all others may be taken away.
    Ever(UnixMillis),
}

fn refused(error: &PolicyError) -> Denied {
    Denied::new(DenyCode::Escalation, error.to_string())
}

/// Whoever asks for a change, and what he may hand out.
struct Writer {
    rights: Rights,
    /// Whose key or account he uses, if it is somebody's.
    user: Option<Name>,
    /// What that key or account can ever do. None if it ends before the one that is written.
    own: Option<Rights>,
}

impl Writer {
    fn new(cx: &AuthContext<'_>, by: &Principal, rights: Rights, at: UnixMillis) -> Self {
        let party = match by {
            Principal::User { user, via } => {
                let user = user.clone();
                Some(match *via {
                    UserVia::Device(id) => Party::Device { id, user },
                    UserVia::LocalSocket { node, uid } => Party::Account { node, uid, user },
                })
            }
            Principal::Token { id, owner, .. } => Some(Party::Token {
                id: *id,
                owner: owner.clone(),
            }),
            _ => None,
        };
        let user = party.as_ref().and_then(Party::acts_for).cloned();
        let own = party.and_then(|party| rights_of(cx, &party, When::Ever(at)));
        Self { rights, user, own }
    }

    /// People may prepare their own keys for rights that they do not have yet: those still have to
    /// be given to them. A key has to stay below the one that made it and must not outlive it, or
    /// whoever gets hold of one that ends could keep it for ever.
    fn may_give(
        &self,
        cx: &AuthContext<'_>,
        (party, when): (&Party, When),
        place: &Target,
    ) -> PrivilegeSet {
        let rights = if when != When::Now && self.is_own(party) {
            self.own.as_ref()
        } else {
            Some(&self.rights)
        };
        rights
            .map(|rights| rights.on(cx, place))
            .unwrap_or_default()
    }

    fn is_own(&self, party: &Party) -> bool {
        self.user.is_some() && self.user.as_ref() == party.acts_for()
    }

    /// Why he may not give what [`Self::may_give`] does not have.
    fn lacks(&self, (party, when): (&Party, When)) -> &'static str {
        if when != When::Now && self.is_own(party) && self.own.is_none() {
            "the key that you use ends sooner"
        } else {
            "you do not have it there yourself"
        }
    }
}

/// The last moment of the key that is written, because an end that comes later gives something as
/// well. Other changes are compared at a moment before any key ends.
fn later(change: &PolicySpec) -> UnixMillis {
    let end = match change {
        PolicySpec::Token(token) => token.expires_at,
        PolicySpec::Device(device) => device.expires_at,
        // An account never ends.
        PolicySpec::User(_) => None,
        _ => return UnixMillis(0),
    };
    end.map_or(UnixMillis(u64::MAX), |end| {
        UnixMillis(end.0.saturating_sub(1))
    })
}

/// Nobody may hand out what they do not hold, and the last admin cannot be removed.
pub fn check_policy_change(
    cx: &AuthContext<'_>,
    by: &Principal,
    change: &PolicyChange,
) -> Result<(), Denied> {
    let rights = Rights::of(cx, by)?;
    let mut policy = cx.policy.clone();
    let none = BTreeMap::new();
    let (projects, at, approval) = match change {
        PolicyChange::Put {
            object,
            projects,
            approval,
        } => {
            everything_is_known(cx.policy)?;
            let spec = object.spec().map_err(|error| refused(&error))?;
            (policy.check(&object.name, &spec, cx.nodes)).map_err(|error| refused(&error))?;
            if let PolicySpec::Grant { spec, resolved } = &spec {
                check_grant(cx, by, &rights, &object.name, spec, resolved, projects)?;
            }
            let at = later(&spec);
            policy.put(object, spec, ObjectId::DRAFT, cx.now);
            (projects, at, *approval)
        }
        PolicyChange::Delete { kind, name } => {
            (policy.check_delete(*kind, name)).map_err(|error| refused(&error))?;
            policy.delete(*kind, name);
            (&none, UnixMillis(0), Approval::NotNeeded)
        }
    };
    let writer = Writer::new(cx, by, rights, at);
    let after = AuthContext {
        policy: &policy,
        ..*cx
    };
    for when in [When::Now, When::Ever(at)] {
        for party in parties(cx).union(&parties(&after)) {
            // Somebody who may say whose device it is has said so. A token has roles as well, which
            // are no part of what was signed.
            let is_device = matches!(party, Party::Device { .. });
            if is_device && approval == Approval::Given && when != When::Now {
                continue;
            }
            let (had, has) = (reasons(cx, party, when), reasons(&after, party, when));
            for (reason, has) in &has {
                let had = had.get(reason);
                if had == Some(has) {
                    continue;
                }
                let paths = had
                    .into_iter()
                    .chain([has, &writer.rights])
                    .flat_map(Rights::paths)
                    .cloned()
                    .collect();
                for place in places(&paths, cx, projects) {
                    let gain = gained(had, (cx, &place), has, (&after, &place));
                    check_gain(cx, &writer, (party, when), &gain, &place)?;
                    if when != When::Now {
                        // The writer only has to hold it where the node is at present.
                        let moved = outside_pools(&place);
                        let gain = gained(had, (cx, &moved), has, (&after, &moved));
                        check_gain(cx, &writer, (party, when), &gain, &place)?;
                    }
                }
            }
        }
    }
    if admins(cx) > 0 && admins(&after) == 0 {
        return Err(Denied::new(
            DenyCode::LastAdmin,
            "nobody would be left who can administer the fleet",
        ));
    }
    Ok(())
}

/// Whether a change gives away too much cannot be judged by somebody who does not know everything
/// that is there.
fn everything_is_known(policy: &Policy) -> Result<(), Denied> {
    policy
        .unknown()
        .next()
        .map_or(Ok(()), |(kind, name, path)| {
            let what = format_args!("{path} of the {kind} {name}");
            Err(Denied::needs_update(what))
        })
}

/// Pools and names decide who controls a node, so changing them hands out rights as well.
pub fn check_node_change(
    cx: &AuthContext<'_>,
    by: &Principal,
    before: &NodeFacts,
    after: &NodeFacts,
) -> Result<(), Denied> {
    everything_is_known(cx.policy)?;
    let at = UnixMillis(0);
    let writer = Writer::new(cx, by, Rights::of(cx, by)?, at);
    let taken = node_named(cx.nodes, &after.name).is_some_and(|other| other.id != before.id);
    if after.id != before.id || cx.nodes.get(&before.id) != Some(before) || taken {
        return Err(Denied::new(
            DenyCode::Escalation,
            "the change is not about this node",
        ));
    }
    let mut policy = cx.policy.clone();
    if after.name != before.name {
        policy.rename_node(&before.name, &after.name);
    }
    let mut nodes = cx.nodes.clone();
    nodes.insert(after.id, after.clone());
    let then = AuthContext {
        policy: &policy,
        nodes: &nodes,
        ..*cx
    };
    let parties = parties(cx);
    let cases = [When::Now, When::Ever(at)].into_iter();
    for (when, party) in cases.flat_map(|when| parties.iter().map(move |party| (when, party))) {
        let had = reasons(cx, party, when);
        // A service is known by the name of its node, which is what may have changed.
        let party = match party {
            Party::Service { name, node } if *node == before.name => Party::Service {
                name: name.clone(),
                node: after.name.clone(),
            },
            party => party.clone(),
        };
        for (reason, has) in reasons(&then, &party, when) {
            let had = had.get(&reason);
            let paths: BTreeSet<_> = had
                .into_iter()
                .chain([&has])
                .flat_map(Rights::paths)
                .collect();
            let storage = paths.into_iter().filter_map(|path| match path {
                ScopePath::Storage(name) => Some(name),
                _ => None,
            });
            for pool in storage.map(Some).chain([None]) {
                let places = on_node(cx, before.id, pool);
                for (was, is) in places.iter().zip(&on_node(&then, before.id, pool)) {
                    let gain = gained(had, (cx, was), &has, (&then, is));
                    check_gain(cx, &writer, (&party, when), &gain, was)?;
                }
            }
        }
    }
    Ok(())
}

fn gained(
    had: Option<&Rights>,
    (before, was): (&AuthContext<'_>, &Target),
    has: &Rights,
    (after, is): (&AuthContext<'_>, &Target),
) -> PrivilegeSet {
    let had = had.map(|rights| rights.on(before, was)).unwrap_or_default();
    has.on(after, is).difference(&had).copied().collect()
}

fn check_gain(
    cx: &AuthContext<'_>,
    writer: &Writer,
    (party, when): (&Party, When),
    gain: &PrivilegeSet,
    place: &Target,
) -> Result<(), Denied> {
    if gain.is_empty() {
        return Ok(());
    }
    let own = writer.may_give(cx, (party, when), place);
    gain.iter()
        .find(|privilege| !own.contains(privilege))
        .map_or(Ok(()), |privilege| {
            Err(escalation(format!(
                "this gives {privilege} on {} to {}, and {}",
                path_of(place),
                party.described(cx, when),
                writer.lacks((party, when)),
            )))
        })
}

/// The path that says best where it is.
fn path_of(place: &Target) -> &ScopePath {
    match &place.own {
        ScopePath::Root => place.paths.first().unwrap_or(&place.own),
        own => own,
    }
}

fn escalation(detail: impl Into<String>) -> Denied {
    Denied::new(DenyCode::Escalation, detail)
}

impl Party {
    /// The user whose key or account it is.
    fn acts_for(&self) -> Option<&Name> {
        match self {
            Self::Device { user, .. } | Self::Account { user, .. } => Some(user),
            Self::Token { owner, .. } => Some(owner),
            Self::User(_) | Self::Group(_) | Self::Role(_) | Self::Service { .. } => None,
        }
    }

    fn described(&self, cx: &AuthContext<'_>, when: When) -> String {
        let waits = when != When::Now;
        let time = if waits { ", now or later" } else { "" };
        match self {
            Self::User(name) if waits => {
                let user = cx.policy.users.get(name);
                if user.is_some_and(|user| user.spec.disabled) {
                    format!("the user {name}, who is disabled now")
                } else {
                    format!("the user {name}, who has it only in another way now")
                }
            }
            Self::User(name) => format!("the user {name}"),
            Self::Group(name) => format!("whoever joins the group {name}"),
            Self::Role(name) => format!("whoever is given the role {name} there"),
            Self::Device { id, user } => format!("the device {id} of {user}{time}"),
            Self::Token { id, owner } => format!("the token {id} of {owner}{time}"),
            Self::Service { name, node } => format!("the service {name} on {node}"),
            Self::Account { node, uid, .. } => {
                let on = cx.nodes.get(node).map(|node| &node.name);
                let on = on.map_or_else(|| node.to_string(), Name::to_string);
                format!("the account {uid} on {on}{time}")
            }
        }
    }
}

fn parties(cx: &AuthContext<'_>) -> BTreeSet<Party> {
    let Policy {
        users,
        groups,
        roles,
        acl,
        tokens,
        devices,
        ..
    } = cx.policy;
    let accounts = users.iter().flat_map(|(name, user)| {
        (user.spec.local_uids.iter()).filter_map(|(node, uid)| {
            Some(Party::Account {
                node: node_named(cx.nodes, node)?.id,
                uid: *uid,
                user: name.clone(),
            })
        })
    });
    let services = acl.values().filter_map(|acl| match &acl.spec.subject {
        Subject::Service { name, node } => Some(Party::Service {
            name: name.clone(),
            node: node.clone(),
        }),
        _ => None,
    });
    let devices = devices.values().map(|device| Party::Device {
        id: device.spec.id(),
        user: device.spec.user.clone(),
    });
    let tokens = tokens.values().map(|token| Party::Token {
        id: token.spec.id(),
        owner: token.spec.owner.clone(),
    });
    (users.keys().cloned().map(Party::User))
        .chain(groups.keys().cloned().map(Party::Group))
        .chain(roles.keys().cloned().map(Party::Role))
        .chain(devices)
        .chain(tokens)
        .chain(accounts)
        .chain(services)
        .collect()
}

/// Where a right comes from: the name of the entry or the key that says so, whom an entry names, and
/// the role, if somebody can change what is in it. A right that comes from somewhere else now is
/// another one. Two roles that say the same today may not do so tomorrow.
type Reason = (Name, Option<Subject>, Option<Name>);

/// What the party may do, by reason if these count one by one.
fn reasons(cx: &AuthContext<'_>, party: &Party, when: When) -> BTreeMap<Option<Reason>, Rights> {
    let mut by_reason: BTreeMap<_, Vec<Holding>> = BTreeMap::new();
    match rights_of(cx, party, when) {
        Some(Rights::Held {
            layers,
            ceiling: None,
        }) if when != When::Now => {
            for held in layers.into_iter().flatten() {
                // An entry for a service is for that one only, which is called by its node, and a node
                // can change its name.
                let is_service = |to: &Subject| matches!(to, Subject::Service { .. });
                let to = held.to.clone().filter(|to| !is_service(to));
                let reason = (held.source.clone(), to, held.role.clone());
                by_reason.entry(Some(reason)).or_default().push(held);
            }
        }
        rights => {
            let reason = ceiling_role(cx, party, when);
            return rights
                .into_iter()
                .map(|rights| (reason.clone(), rights))
                .collect();
        }
    }
    let alone = |held| Rights::Held {
        layers: vec![held],
        ceiling: None,
    };
    (by_reason.into_iter())
        .map(|(reason, held)| (reason, alone(held)))
        .collect()
}

/// Why a device may ever do something. Only its ceiling limits that, so the role in it counts like the
/// one in an entry.
fn ceiling_role(cx: &AuthContext<'_>, party: &Party, when: When) -> Option<Reason> {
    let Party::Device { id, .. } = party else {
        return None;
    };
    let (name, device) = cx.policy.device(id).filter(|_| when != When::Now)?;
    let role = own_role(device.spec.roles_ceiling.as_ref()?)?;
    Some((name.clone(), None, Some(role)))
}

/// The place once its node has left every pool.
fn outside_pools(place: &Target) -> Target {
    let mut place = place.clone();
    if place
        .paths
        .iter()
        .any(|path| matches!(path, ScopePath::Node(_)))
    {
        (place.paths).retain(|path| !matches!(path, ScopePath::Pool(_)));
    }
    place
}

/// `None` for whoever does not exist or may do nothing at all.
fn rights_of(cx: &AuthContext<'_>, party: &Party, when: When) -> Option<Rights> {
    match when {
        When::Now => rights_now(cx, party),
        When::Ever(now) => rights_ever(&AuthContext { now, ..*cx }, party),
    }
}

fn rights_now(cx: &AuthContext<'_>, party: &Party) -> Option<Rights> {
    let of_subject = |subject| Rights::of_subject(cx, &subject).ok();
    let of = |principal| Rights::of(cx, &principal).ok();
    match party.clone() {
        Party::User(name) => of_subject(Subject::User(name)),
        Party::Service { name, node } => of_subject(Subject::Service { name, node }),
        Party::Device { id, user } => {
            let via = UserVia::Device(id);
            of(Principal::User { user, via })
        }
        Party::Account { node, uid, user } => {
            let via = UserVia::LocalSocket { node, uid };
            of(Principal::User { user, via })
        }
        Party::Token { id, owner } => {
            let name = cx.policy.token(&id)?.0.clone();
            of(Principal::Token { id, name, owner })
        }
        // Nobody can sign in as one of these.
        Party::Group(_) | Party::Role(_) => None,
    }
}

fn rights_ever(cx: &AuthContext<'_>, party: &Party) -> Option<Rights> {
    let policy = cx.policy;
    let given = |holdings| {
        Some(Rights::Held {
            layers: vec![holdings],
            ceiling: None,
        })
    };
    // Who somebody is says an administrator, an authority or that person. Until then the user may
    // be anybody, also one who gets everything.
    let all_of_the_user = |ceiling: Option<&Name>| {
        let limit = ceiling.map(|role| policy.role(role));
        Some(Rights::Held {
            layers: Vec::new(),
            ceiling: Some(limit.unwrap_or_else(|| BuiltinRole::Admin.privileges())),
        })
    };
    match party {
        Party::User(name) if policy.users.contains_key(name) => {
            given(entries_for_user(policy, name))
        }
        Party::Group(name) => given(entries(
            policy,
            |subject| matches!(subject, Subject::Group(group) if group == name),
        )),
        Party::Role(name) => given(vec![Holding {
            source: name.clone(),
            to: None,
            role: None,
            path: ScopePath::Root,
            propagate: true,
            privileges: policy.role(name),
        }]),
        Party::Device { id, user } => {
            let (_, device) = policy.device(id)?;
            live(device.revoked, device.spec.expires_at, cx.now).ok()?;
            (device.spec.user == *user)
                .then(|| all_of_the_user(device.spec.roles_ceiling.as_ref()))?
        }
        Party::Token { id, owner } => {
            let (name, token) = policy.token(id)?;
            live(token.revoked, token.spec.expires_at, cx.now).ok()?;
            (token.spec.owner == *owner).then(|| given(given_to_token(policy, name, token)))?
        }
        Party::Account { node, uid, user } => {
            let node = &cx.nodes.get(node)?.name;
            (policy.local_user(node, *uid) == Some(user)).then(|| all_of_the_user(None))?
        }
        Party::User(_) => None,
        Party::Service { .. } => rights_now(cx, party),
    }
}

fn admins(cx: &AuthContext<'_>) -> usize {
    (cx.policy.users.keys())
        .filter_map(|user| rights_now(cx, &Party::User(user.clone())))
        .filter(Rights::is_admin)
        .count()
}

/// A storage pool of a node, or else the node itself and a storage pool that no path names. Rights
/// on a node that do not propagate count for the first of the two only.
fn on_node(cx: &AuthContext<'_>, node: NodeId, pool: Option<&Name>) -> Vec<Target> {
    if let Some(pool) = pool {
        return vec![Target::storage(pool.clone(), node, cx.nodes)];
    }
    let itself = Target::node(node, cx.nodes);
    let below = Target::within(itself.paths.clone());
    vec![itself, below]
}

/// One target for every set of paths that the rights in question can tell apart.
fn places(
    paths: &BTreeSet<ScopePath>,
    cx: &AuthContext<'_>,
    known_projects: &BTreeMap<VmId, Name>,
) -> Vec<Target> {
    let mut projects: Vec<Option<ScopePath>> = vec![None];
    let mut pools: Vec<ScopePath> = Vec::new();
    let mut storage: Vec<Option<&Name>> = vec![None];
    let mut vms: Vec<VmId> = Vec::new();
    let mut volumes: Vec<&VolumeRef> = Vec::new();
    let mut places: Vec<Target> = Vec::new();
    for path in paths {
        match path {
            ScopePath::Project(_) => projects.push(Some(path.clone())),
            ScopePath::Pool(_) => pools.push(path.clone()),
            ScopePath::Storage(name) => storage.push(Some(name)),
            ScopePath::Vm(id) => vms.push(*id),
            ScopePath::Volume(volume) => volumes.push(volume),
            _ => {}
        }
        places.push(Target::at(path, cx.nodes));
    }
    places.push(Target::at(&ScopePath::Root, cx.nodes));
    for shared in [ScopePath::Images, ScopePath::Access, ScopePath::Fleet] {
        places.push(Target::within([shared]));
    }
    for project in &projects {
        places.push(Target::within(project.clone()));
        places.push(Target::within(
            project.clone().into_iter().chain([ScopePath::Access]),
        ));
        for volume in &volumes {
            let own = ScopePath::Volume((*volume).clone());
            places.push(Target::at(&own, cx.nodes).also_within(project.clone()));
        }
        for vm in &vms {
            let elsewhere = (known_projects.get(vm))
                .is_some_and(|known| *project != Some(ScopePath::Project(known.clone())));
            if !elsewhere {
                let own = Target::at(&ScopePath::Vm(*vm), cx.nodes);
                places.push(own.also_within(project.clone()));
            }
        }
    }
    for vm in vms {
        if let Some(project) = known_projects.get(&vm) {
            let project = ScopePath::Project(project.clone());
            places.push(Target::at(&ScopePath::Vm(vm), cx.nodes).also_within([project]));
        }
    }
    for pool in storage {
        let own = pool.map(|pool| ScopePath::Storage(pool.clone()));
        // A node that joins later may be in any of the pools.
        for later in pools
            .iter()
            .map(std::slice::from_ref)
            .chain([pools.as_slice(), &[]])
        {
            places.push(Target::within(own.iter().chain(later).cloned()));
        }
        places.extend(cx.nodes.keys().flat_map(|node| on_node(cx, *node, pool)));
    }
    places
}

/// Whether a grant gives nothing that it did not give before.
fn narrows(before: (&GrantSpec, &GrantResolved), after: (&GrantSpec, &GrantResolved)) -> bool {
    let ((old, was), (new, is)) = (before, after);
    let ends_no_later = match (old.expires_at, new.expires_at) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(old), Some(new)) => new <= old,
    };
    is.creator == was.creator
        && new.project == old.project
        && new.privileges.is_subset(&old.privileges)
        && new.ceilings.le(&old.ceilings)
        && ends_no_later
        && is
            .bound
            .iter()
            .all(|(vm, node)| was.bound.get(vm) == Some(node))
        && (is.images.iter()).all(|(image, digest)| was.images.get(image) == Some(digest))
}

/// A guest will do whatever a grant gives, so whoever writes one must be able to do all of it.
fn check_grant(
    cx: &AuthContext<'_>,
    by: &Principal,
    writer: &Rights,
    name: &Name,
    spec: &GrantSpec,
    resolved: &GrantResolved,
    projects: &BTreeMap<VmId, Name>,
) -> Result<(), Denied> {
    let before = cx.policy.grants.get(name);
    if before
        .is_some_and(|before| narrows((&before.entry.spec, &before.resolved), (spec, resolved)))
    {
        return Ok(());
    }
    if by.creator(cx.policy).as_ref() != Some(&resolved.creator) {
        return Err(escalation("whoever widens a grant becomes its author"));
    }
    let project = ScopePath::Project(spec.project.clone());
    let ceilings = &spec.ceilings;
    let nodes: Vec<Target> = match &ceilings.nodes {
        NodeCeiling::Host => (resolved.bound.values())
            .map(|node| Target::node(*node, cx.nodes))
            .collect(),
        // Nodes that join later are included.
        NodeCeiling::Any => (cx.nodes.keys())
            .map(|node| Target::node(*node, cx.nodes))
            .chain([Target::within([])])
            .collect(),
        NodeCeiling::Named(names) => (names.iter())
            .map(|name| {
                Target::at(
                    &ScopePath::Node(crate::NodeRef::Name(name.clone())),
                    cx.nodes,
                )
            })
            .collect(),
    };
    let storage = ceilings.storage.iter().flat_map(|pool| {
        nodes.iter().map(|node| {
            let own = Target::at(&ScopePath::Storage(pool.clone()), cx.nodes);
            (Privilege::StorageUse, own.also_within(node.paths.clone()))
        })
    });
    let children =
        (spec.privileges.iter()).map(|privilege| (*privilege, Target::within([project.clone()])));
    let images = (ceilings.images.iter())
        .map(|image| (Privilege::ImageUse, Target::image(image.clone(), cx.me)));
    let networks = (ceilings.networks.iter())
        .map(|_| (Privilege::NetworkUse, Target::within([project.clone()])));
    let nesting = (ceilings.nested).then(|| (Privilege::VmNest, Target::within([project.clone()])));
    let staying =
        (ceilings.persistent).then(|| (Privilege::VmPersist, Target::within([project.clone()])));
    let opening = (ceilings.reach == Reach::All)
        .then(|| (Privilege::NetworkExpose, Target::within([project.clone()])));
    let bound = resolved.bound.keys().map(|vm| {
        let project = projects.get(vm).cloned().map(ScopePath::Project);
        let vm = Target::at(&ScopePath::Vm(*vm), cx.nodes);
        (Privilege::GrantBind, vm.also_within(project))
    });
    let targets = nodes
        .iter()
        .cloned()
        .map(|node| (Privilege::NodeTarget, node));
    let mut gives = children
        .chain(images)
        .chain(networks)
        .chain(nesting)
        .chain(staying)
        .chain(opening)
        .chain(storage)
        .chain(targets)
        .chain(bound);
    gives
        .find(|(privilege, on)| !writer.on(cx, on).contains(privilege))
        .map_or(Ok(()), |(privilege, on)| {
            Err(escalation(format!(
                "the grant gives {privilege} on {}, which you do not have there yourself",
                path_of(&on),
            )))
        })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use roost_types::{Labels, UnixMillis};

    use super::*;
    use crate::{
        BuiltinRole, Ceilings, DeviceSpec, GroupSpec, PolicyKind, PolicyObject, RoleSpec,
        TokenRole, TokenSpec, UserSpec,
        testing::{
            NOW, World, acl, creator, device_key, grant, name, node, on_device, public, root_on,
            token_key, user, vm,
        },
    };

    fn put(called: &str, spec: &PolicySpec) -> PolicyChange {
        let object = PolicyObject::new(name(called), Labels::default(), None, spec).unwrap();
        PolicyChange::Put {
            object: Box::new(object),
            projects: [(vm(1), name("lab"))].into(),
            approval: Approval::NotNeeded,
        }
    }

    fn check(world: &World, by: &Principal, change: &PolicyChange) -> Result<(), DenyCode> {
        check_policy_change(&world.cx(), by, change).map_err(|denied| denied.code)
    }

    /// Bob operates `lab` and may write policy there and in `/access`, but administers nothing.
    fn clerk() -> World {
        let mut world = World::new();
        world.role(
            "clerk",
            &[
                Privilege::AccessRead,
                Privilege::AccessModify,
                Privilege::KeyManage,
                Privilege::GrantModify,
            ],
        );
        world.allow("clerk-bob", "/access", user("bob"), "clerk");
        world
    }

    /// Puts an entry past [`Policy::check`], which lets nobody say anything about a node to come.
    fn wait_for_den(world: &mut World, entry: &PolicySpec) {
        let object = PolicyObject::new(name("den"), Labels::default(), None, entry).unwrap();
        let id = world.next_id();
        world.policy.put(&object, entry.clone(), id, NOW);
    }

    fn user_spec(change: impl FnOnce(&mut UserSpec)) -> PolicySpec {
        let mut spec = UserSpec::default();
        change(&mut spec);
        PolicySpec::User(spec)
    }

    fn grant_by(who: &str, change: impl FnOnce(&mut GrantSpec, &mut GrantResolved)) -> PolicySpec {
        let PolicySpec::Grant {
            mut spec,
            mut resolved,
        } = grant(creator(user(who)))
        else {
            unreachable!()
        };
        change(&mut spec, &mut resolved);
        PolicySpec::Grant { spec, resolved }
    }

    #[test]
    fn every_way_to_give_too_much_is_refused() {
        let token = |owner: &str, role: &str| {
            PolicySpec::Token(TokenSpec {
                owner: name(owner),
                public_key: public(token_key("ci")),
                roles: vec![TokenRole {
                    path: ScopePath::Root,
                    role: name(role),
                    propagate: true,
                }],
                expires_at: None,
            })
        };
        let device = |of: &str, change: fn(&mut DeviceSpec)| {
            let mut spec = DeviceSpec {
                user: name(of),
                public_key: public(device_key(of)),
                roles_ceiling: None,
                expires_at: None,
            };
            change(&mut spec);
            PolicySpec::Device(spec)
        };
        let mut world = clerk();
        world.role("narrow", &[Privilege::VmRead]);
        world.allow("narrow-eve", "/", user("eve"), "narrow");
        world.put("ops", PolicySpec::Group(GroupSpec::default()));
        world.allow("ops", "/", Subject::Group(name("ops")), "admin");
        world.put("carol", user_spec(|user| user.disabled = true));
        world.allow("carol", "/", Subject::User(name("carol")), "admin");
        world.put(
            "alice",
            device("alice", |device| {
                device.roles_ceiling = Some(name("viewer"))
            }),
        );

        let escalations = [
            (
                "an entry with a role above one's own",
                "a",
                acl("/projects/lab", user("eve"), "admin", true),
            ),
            (
                "an entry at a path above one's own",
                "a",
                acl("/", user("eve"), "operator", true),
            ),
            (
                "a role that is already bound",
                "narrow",
                PolicySpec::Role(RoleSpec {
                    privileges: BuiltinRole::Admin.privileges(),
                    ..Default::default()
                }),
            ),
            (
                "a member of a stronger group",
                "ops",
                PolicySpec::Group(GroupSpec {
                    members: [name("bob")].into(),
                }),
            ),
            (
                "a local account for an admin",
                "alice",
                user_spec(|user| {
                    user.local_uids = [(name("attic"), 1001)].into();
                }),
            ),
            ("a user that comes back", "carol", user_spec(|_| {})),
            ("a token of a stronger user", "ci", token("alice", "admin")),
            (
                "a device without its ceiling",
                "alice",
                device("alice", |_| {}),
            ),
            (
                "a service",
                "a",
                acl(
                    "/",
                    Subject::Service {
                        name: name("nix"),
                        node: name("home"),
                    },
                    "operator",
                    true,
                ),
            ),
            (
                "a grant with images and nodes one may not use",
                "g",
                grant_by("bob", |_, _| {}),
            ),
        ];
        for (what, called, spec) in escalations {
            let change = put(called, &spec);
            assert_eq!(
                check(&world, &on_device("bob"), &change),
                Err(DenyCode::Escalation),
                "{what}"
            );
            let own = if let PolicySpec::Grant { .. } = spec {
                put(called, &grant_by("alice", |_, _| {}))
            } else {
                change
            };
            let mut world = world.clone();
            world.put("alice", device("alice", |_| {}));
            assert_eq!(check(&world, &on_device("alice"), &own), Ok(()), "{what}");
        }
    }

    #[test]
    fn a_refusal_names_the_place() {
        let mut world = clerk();
        let on = format!("/vms/{}", vm(9));
        for (path, says) in [
            (on.as_str(), format!("on {on} to")),
            ("/projects/default", "on /projects/default to".to_owned()),
            ("/pools/ssd", "on /pools/ssd to".to_owned()),
            ("/", "on / to".to_owned()),
        ] {
            let change = put("a", &acl(path, user("eve"), "operator", true));
            let refused = check_policy_change(&world.cx(), &on_device("bob"), &change);
            let refused = refused.expect_err(path);
            assert!(refused.detail.contains(&says), "{path}: {refused}");
        }
        world.policy.delete(PolicyKind::Acl, &name("lab-bob"));
        let grant = put("g", &grant_by("bob", |_, _| {}));
        let refused = check_policy_change(&world.cx(), &on_device("bob"), &grant);
        let refused = refused.expect_err("a grant");
        assert!(refused.detail.contains("on /projects/lab,"), "{refused}");
    }

    #[test]
    fn what_one_holds_can_be_given() {
        let mut world = clerk();
        let bob = on_device("bob");
        let entry = put("eve", &acl("/projects/lab", user("eve"), "operator", true));
        assert_eq!(check(&world, &bob, &entry), Ok(()));

        world.allow("images", "/images", user("bob"), "operator");
        world.allow("nodes", "/pools/rack", user("bob"), "operator");
        let rack_only = |spec: &mut GrantSpec, _: &mut GrantResolved| {
            spec.ceilings.nodes = NodeCeiling::Named([name("attic")].into());
        };
        let grant = put("g", &grant_by("bob", rack_only));
        assert_eq!(
            check(&world, &bob, &grant),
            Err(DenyCode::Escalation),
            "grant.bind is missing"
        );
        world.role("binder", &[Privilege::GrantBind]);
        world.allow("binder", "/projects/lab", user("bob"), "binder");
        assert_eq!(check(&world, &bob, &grant), Ok(()));
        let everywhere = put(
            "g",
            &grant_by("bob", |spec, _| spec.ceilings.nodes = NodeCeiling::Any),
        );
        assert_eq!(check(&world, &bob, &everywhere), Err(DenyCode::Escalation));
        let forged = put("g", &grant_by("alice", rack_only));
        assert_eq!(
            check(&world, &bob, &forged),
            Err(DenyCode::Escalation),
            "another author"
        );
    }

    #[test]
    fn a_grant_can_be_narrowed_but_not_widened_in_its_authors_name() {
        let world = clerk();
        let bob = on_device("bob");
        let mine = |change: fn(&mut GrantSpec, &mut GrantResolved)| {
            check(&world, &bob, &put("agents", &grant_by("alice", change)))
        };
        assert_eq!(mine(|_, _| {}), Ok(()));
        assert_eq!(mine(|spec, _| spec.ceilings.max_vms = 1), Ok(()));
        assert_eq!(mine(|spec, _| spec.expires_at = Some(NOW)), Ok(()));
        assert_eq!(mine(|_, resolved| resolved.bound.clear()), Ok(()));
        assert_eq!(
            mine(|spec, _| spec.ceilings.max_vms = 5),
            Err(DenyCode::Escalation)
        );
        assert_eq!(
            mine(|spec, _| spec.project = name("default")),
            Err(DenyCode::Escalation)
        );
        assert_eq!(
            mine(|_, resolved| resolved.bound = [(vm(2), node(1))].into()),
            Err(DenyCode::Escalation)
        );
    }

    #[test]
    fn whatever_widens_a_grant_needs_the_rights_for_it() {
        type Change = fn(&mut GrantSpec, &mut GrantResolved);
        let small: Change = |spec, _| {
            spec.privileges = [Privilege::VmRead].into();
            spec.expires_at = Some(NOW.after(roost_types::Millis(1)));
        };
        let mut world = clerk();
        world.put("agents", grant_by("alice", small));
        let wider: [(&str, Change); 6] = [
            ("a privilege", |spec, _| {
                spec.privileges.insert(Privilege::VmExec);
            }),
            ("no end", |spec, _| spec.expires_at = None),
            ("a later end", |spec, _| {
                spec.expires_at = Some(NOW.after(roost_types::Millis(2)));
            }),
            ("another image of the same name", |_, resolved| {
                resolved.images = [(name("debian"), roost_types::Sha256::of(b"evil"))].into();
            }),
            ("the same VM id on another node", |_, resolved| {
                resolved.bound = [(vm(1), node(2))].into();
            }),
            ("another author", |_, resolved| {
                resolved.creator = creator(user("bob"));
            }),
        ];
        let by_bob = |change: Change| {
            let both = |spec: &mut GrantSpec, resolved: &mut GrantResolved| {
                small(spec, resolved);
                change(spec, resolved);
            };
            check(
                &world,
                &on_device("bob"),
                &put("agents", &grant_by("alice", both)),
            )
        };
        assert_eq!(by_bob(|_, _| {}), Ok(()));
        for (what, change) in wider {
            assert_eq!(by_bob(change), Err(DenyCode::Escalation), "{what}");
        }
    }

    #[test]
    fn a_grant_needs_a_right_for_everything_that_it_names() {
        // Bob has every right everywhere, except for one.
        let all_but = |missing: Option<Privilege>| {
            let mut world = World::new();
            let most: Vec<_> = (Privilege::ALL.iter().copied())
                .filter(|privilege| privilege.fits_a_role() && Some(*privilege) != missing)
                .collect();
            world.policy.delete(PolicyKind::Acl, &name("lab-bob"));
            world.role("most", &most);
            world.allow("bob", "/", user("bob"), "most");
            world
        };
        let by_bob = |world: &World, change: fn(&mut GrantSpec, &mut GrantResolved)| {
            check(
                world,
                &on_device("bob"),
                &put("g", &grant_by("bob", change)),
            )
        };
        assert_eq!(by_bob(&all_but(None), |_, _| {}), Ok(()));
        for missing in [
            Privilege::VmExec,
            Privilege::ImageUse,
            Privilege::NetworkUse,
            Privilege::StorageUse,
            Privilege::NodeTarget,
            Privilege::GrantBind,
        ] {
            let result = by_bob(&all_but(Some(missing)), |_, _| {});
            assert_eq!(result, Err(DenyCode::Escalation), "{missing}");
        }

        let nested: fn(&mut GrantSpec, &mut GrantResolved) = |spec, _| spec.ceilings.nested = true;
        assert_eq!(by_bob(&all_but(None), nested), Ok(()));
        let without = all_but(Some(Privilege::VmNest));
        assert_eq!(by_bob(&without, |_, _| {}), Ok(()));
        assert_eq!(by_bob(&without, nested), Err(DenyCode::Escalation));

        let staying: fn(&mut GrantSpec, &mut GrantResolved) =
            |spec, _| spec.ceilings.persistent = true;
        assert_eq!(by_bob(&all_but(None), staying), Ok(()));
        let without = all_but(Some(Privilege::VmPersist));
        assert_eq!(by_bob(&without, |_, _| {}), Ok(()));
        assert_eq!(by_bob(&without, staying), Err(DenyCode::Escalation));

        let open: fn(&mut GrantSpec, &mut GrantResolved) =
            |spec, _| spec.ceilings.reach = Reach::All;
        assert_eq!(by_bob(&all_but(None), open), Ok(()));
        let without = all_but(Some(Privilege::NetworkExpose));
        let lan: fn(&mut GrantSpec, &mut GrantResolved) =
            |spec, _| spec.ceilings.reach = Reach::Lan;
        assert_eq!(by_bob(&without, lan), Ok(()));
        assert_eq!(by_bob(&without, open), Err(DenyCode::Escalation));

        // A right on each node of today is not one on the nodes of tomorrow.
        let mut world = all_but(Some(Privilege::NodeTarget));
        for node in ["home", "attic", "cellar"] {
            world.allow(node, &format!("/nodes/{node}"), user("bob"), "operator");
        }
        assert_eq!(by_bob(&world, |_, _| {}), Ok(()));
        let result = by_bob(&world, |spec, _| spec.ceilings.nodes = NodeCeiling::Any);
        assert_eq!(result, Err(DenyCode::Escalation));
    }

    #[test]
    fn rights_that_only_meet_in_one_vm_are_found() {
        // The token gets something only where its owner's entry and its own role overlap.
        let mut world = clerk();
        world.allow("eve", "/projects/default", user("eve"), "operator");
        let roles = vec![TokenRole {
            path: ScopePath::Vm(vm(9)),
            role: name("operator"),
            propagate: true,
        }];
        let token = TokenSpec {
            owner: name("eve"),
            public_key: public(9),
            roles,
            expires_at: None,
        };
        let change = put("t", &PolicySpec::Token(token));
        assert_eq!(
            check(&world, &on_device("bob"), &change),
            Err(DenyCode::Escalation)
        );
        assert_eq!(check(&world, &on_device("alice"), &change), Ok(()));
    }

    #[test]
    fn rights_on_a_node_alone_do_not_reach_what_is_on_it() {
        let mut world = clerk();
        let on_attic = |who: &str, propagate| acl("/nodes/attic", user(who), "admin", propagate);
        world.put("bob", on_attic("bob", false));
        world.put("eve", on_attic("eve", false));
        let bob = on_device("bob");
        let wider = put("eve", &on_attic("eve", true));
        assert_eq!(check(&world, &bob, &wider), Err(DenyCode::Escalation));
        assert_eq!(check(&world, &on_device("alice"), &wider), Ok(()));

        let on_den = acl("/nodes/den", user("eve"), "admin", true);
        wait_for_den(&mut world, &on_den);
        let before = world.nodes[&node(2)].clone();
        let after = NodeFacts {
            name: name("den"),
            ..before.clone()
        };
        let renamed = |world: &World| {
            check_node_change(&world.cx(), &bob, &before, &after).map_err(|denied| denied.code)
        };
        assert_eq!(renamed(&world), Err(DenyCode::Escalation));
        world.put("bob", on_attic("bob", true));
        assert_eq!(renamed(&world), Ok(()));
    }

    fn token_of(owner: &str, n: u8, change: impl FnOnce(&mut TokenSpec)) -> PolicySpec {
        let mut spec = TokenSpec {
            owner: name(owner),
            public_key: public(n),
            roles: vec![TokenRole {
                path: ScopePath::Root,
                role: name("admin"),
                propagate: true,
            }],
            expires_at: None,
        };
        change(&mut spec);
        PolicySpec::Token(spec)
    }

    fn device_of(user: &str, n: u8, change: impl FnOnce(&mut DeviceSpec)) -> PolicySpec {
        let mut spec = DeviceSpec {
            user: name(user),
            public_key: public(n),
            roles_ceiling: None,
            expires_at: None,
        };
        change(&mut spec);
        PolicySpec::Device(spec)
    }

    fn role_with(privileges: &[Privilege]) -> PolicySpec {
        PolicySpec::Role(RoleSpec {
            privileges: privileges.iter().copied().collect(),
            ..Default::default()
        })
    }

    fn members(of: &[&str]) -> PolicySpec {
        PolicySpec::Group(GroupSpec {
            members: of.iter().map(|member| name(member)).collect(),
        })
    }

    const SOON: UnixMillis = UnixMillis(NOW.0 + 10);

    /// Eve has nothing, carol is disabled, nobody is in `crew` and `ops`, and nobody has the role
    /// `spare`. So nobody gains anything at once from what is written about them.
    fn waiting() -> World {
        let mut world = clerk();
        world.put("carol", user_spec(|user| user.disabled = true));
        world.put("ops", members(&[]));
        world.allow("ops", "/", Subject::Group(name("ops")), "admin");
        world.role("spare", &[Privilege::VmRead]);
        world.put(
            "robot",
            token_of("eve", 91, |token| token.expires_at = Some(SOON)),
        );
        world.put("idle", token_of("eve", 96, |token| token.roles.clear()));
        let ended = |token: &mut TokenSpec| {
            token.roles.clear();
            token.expires_at = Some(NOW);
        };
        world.put("old", token_of("eve", 97, ended));
        let limited = |device: &mut DeviceSpec| device.roles_ceiling = Some(name("viewer"));
        world.put("phone", device_of("eve", 92, limited));
        world
    }

    #[test]
    fn a_right_that_waits_for_somebody_needs_it_as_well() {
        let account = |user: &mut UserSpec| user.local_uids = [(name("attic"), 1001)].into();
        let traps = [
            (
                "an entry for a disabled user",
                "a",
                acl("/", user("carol"), "operator", true),
                "vm.read on / to the user carol, who is disabled now",
            ),
            (
                "an entry for a group without members",
                "a",
                acl("/", Subject::Group(name("crew")), "operator", true),
                "vm.read on / to whoever joins the group crew",
            ),
            (
                "a disabled member of a stronger group",
                "ops",
                members(&["carol"]),
                "to the user carol, who is disabled now",
            ),
            (
                "an entry for a token whose owner has nothing",
                "a",
                acl("/", Subject::Token(name("idle")), "viewer", true),
                "of eve, now or later",
            ),
            (
                "an entry for a token that has ended",
                "a",
                acl("/", Subject::Token(name("old")), "viewer", true),
                "of eve, now or later",
            ),
            (
                "a token whose owner has nothing",
                "new",
                token_of("eve", 95, |_| {}),
                "of eve, now or later",
            ),
            (
                "a later end of a token",
                "robot",
                token_of("eve", 91, |token| {
                    token.expires_at = Some(UnixMillis(SOON.0 + 1));
                }),
                "of eve, now or later",
            ),
            (
                "a token without an end",
                "robot",
                token_of("eve", 91, |_| {}),
                "of eve, now or later",
            ),
            (
                "a token that changes hands",
                "robot",
                token_of("carol", 91, |token| token.expires_at = Some(SOON)),
                "of carol, now or later",
            ),
            (
                "a device whose user has nothing",
                "new",
                device_of("eve", 95, |_| {}),
                "of eve, now or later",
            ),
            (
                "a device without its ceiling",
                "phone",
                device_of("eve", 92, |_| {}),
                "of eve, now or later",
            ),
            (
                "a device that changes hands",
                "phone",
                device_of("carol", 92, |device| {
                    device.roles_ceiling = Some(name("viewer"));
                }),
                "of carol, now or later",
            ),
            (
                "an account of a user who has nothing",
                "eve",
                user_spec(account),
                "to the account 1001 on attic, now or later",
            ),
            (
                "an account of a new user",
                "dave",
                user_spec(account),
                "to the account 1001 on attic, now or later",
            ),
            (
                "a role that nobody has",
                "spare",
                role_with(&[Privilege::VmRead, Privilege::VmPower]),
                "vm.power on / to whoever is given the role spare there",
            ),
            (
                "a new role",
                "new",
                role_with(&[Privilege::VmPower]),
                "vm.power on / to whoever is given the role new there",
            ),
        ];
        for (what, called, spec, says) in traps {
            let world = waiting();
            let change = put(called, &spec);
            let refused = check_policy_change(&world.cx(), &on_device("bob"), &change);
            let refused = refused.expect_err(what);
            assert_eq!(refused.code, DenyCode::Escalation, "{what}");
            assert!(refused.detail.contains(says), "{what}: {refused}");
            for admin in [on_device("alice"), root_on(1)] {
                assert_eq!(check(&world, &admin, &change), Ok(()), "{what}");
            }
        }
    }

    #[test]
    fn a_right_that_waits_behind_another_one_needs_it_as_well() {
        let mut world = clerk();
        world.put("crew", members(&["eve"]));
        world.put("guests", members(&[]));
        for group in ["crew", "guests"] {
            world.allow(group, "/", Subject::Group(name(group)), "viewer");
        }
        world.allow("pool", "/pools/ssd", user("eve"), "operator");
        world.put("ci", token_of("eve", token_key("ci"), |_| {}));
        for (what, called, spec, says) in [
            (
                "what she has through a group",
                "a",
                acl("/projects/default", user("eve"), "viewer", true),
                "to the user eve, who has it only in another way now",
            ),
            (
                "the entry of a group for one of its members",
                "crew",
                acl("/", user("eve"), "viewer", true),
                "to the user eve, who has it only in another way now",
            ),
            (
                "another group that has the same",
                "guests",
                members(&["eve"]),
                "to the user eve, who has it only in another way now",
            ),
            (
                "a node of her pool",
                "pool",
                acl("/nodes/cellar", user("eve"), "operator", false),
                "on /nodes/cellar to the user eve, who has it only in another way now",
            ),
            (
                "what a token has as a role",
                "ci",
                acl("/", Subject::Token(name("ci")), "operator", true),
                "of eve, now or later",
            ),
        ] {
            let change = put(called, &spec);
            let refused = check_policy_change(&world.cx(), &on_device("bob"), &change);
            let refused = refused.expect_err(what);
            assert_eq!(refused.code, DenyCode::Escalation, "{what}");
            assert!(refused.detail.contains(says), "{what}: {refused}");
            assert_eq!(
                check(&world, &on_device("alice"), &change),
                Ok(()),
                "{what}"
            );
        }
    }

    #[test]
    fn a_role_that_says_the_same_today_needs_it_as_well() {
        let mut world = clerk();
        for role in ["day", "night"] {
            world.role(role, &[Privilege::VmRead]);
        }
        world.allow("eve", "/", user("eve"), "day");
        let with_roles = |roles: &[(&str, &str)]| {
            let roles = roles.iter().map(|(path, role)| TokenRole {
                path: path.parse().unwrap(),
                role: name(role),
                propagate: true,
            });
            token_of("eve", token_key("ci"), |token| {
                token.roles = roles.collect()
            })
        };
        let limited = |role: &str| {
            device_of("eve", device_key("eve"), |device| {
                device.roles_ceiling = Some(name(role));
            })
        };
        world.put("ci", with_roles(&[("/", "day")]));
        world.put("eve", limited("day"));
        for (what, called, spec) in [
            (
                "another role in an entry",
                "eve",
                acl("/", user("eve"), "night", true),
            ),
            (
                "one more role of a token",
                "ci",
                with_roles(&[("/", "day"), ("/nodes/attic", "night")]),
            ),
            ("another ceiling of a device", "eve", limited("night")),
        ] {
            let change = put(called, &spec);
            let refused = check(&world, &on_device("bob"), &change);
            assert_eq!(refused, Err(DenyCode::Escalation), "{what}");
            assert_eq!(check(&world, &root_on(1), &change), Ok(()), "{what}");
        }
        for (what, called, spec) in [
            ("the entry", "eve", acl("/", user("eve"), "day", true)),
            (
                "less in the entry",
                "eve",
                acl("/images", user("eve"), "day", true),
            ),
            ("the token", "ci", with_roles(&[("/", "day")])),
            (
                "less in the token",
                "ci",
                with_roles(&[("/images", "day"), ("/projects/lab", "day")]),
            ),
            ("the device", "eve", limited("day")),
        ] {
            let same = check(&world, &on_device("bob"), &put(called, &spec));
            assert_eq!(same, Ok(()), "{what}");
        }
    }

    #[test]
    fn what_wakes_a_right_up_needs_it_too() {
        let mut world = waiting();
        world.allow("carol", "/", user("carol"), "admin");
        for (called, spec) in [
            ("carol", user_spec(|_| {})),
            ("ops", members(&["eve"])),
            ("ops", members(&["bob"])),
        ] {
            let change = put(called, &spec);
            let refused = check(&world, &on_device("bob"), &change);
            assert_eq!(refused, Err(DenyCode::Escalation), "{called}");
            assert_eq!(check(&world, &on_device("alice"), &change), Ok(()));
        }
    }

    #[test]
    fn who_may_not_administer_can_still_do_the_daily_work() {
        let world = waiting();
        let in_lab = |subject| acl("/projects/lab", subject, "operator", true);
        let viewer_in_lab = |token: &mut TokenSpec| {
            token.roles[0].path = "/projects/lab".parse().unwrap();
            token.roles[0].role = name("viewer");
        };
        for (what, called, spec) in [
            ("a new user", "dave", user_spec(|_| {})),
            (
                "a user who may not come in yet",
                "dave",
                user_spec(|user| user.disabled = true),
            ),
            ("a group", "new", members(&["bob", "carol", "eve"])),
            ("an entry for a disabled user", "a", in_lab(user("carol"))),
            (
                "an entry for a group without members",
                "a",
                in_lab(Subject::Group(name("crew"))),
            ),
            (
                "a token of somebody else",
                "new",
                token_of("eve", 95, viewer_in_lab),
            ),
            ("a role that can do less", "spare", role_with(&[])),
            (
                "less in an entry of others",
                "ops",
                acl("/images", Subject::Group(name("ops")), "viewer", true),
            ),
            (
                "less in a token of others",
                "robot",
                token_of("eve", 91, |token| {
                    token.expires_at = Some(SOON);
                    token.roles[0].role = name("viewer");
                }),
            ),
            (
                "an earlier end",
                "robot",
                token_of("eve", 91, |token| token.expires_at = Some(NOW)),
            ),
            (
                "a device with the same ceiling",
                "phone",
                device_of("eve", 92, |device| {
                    device.roles_ceiling = Some(name("viewer"));
                    device.expires_at = Some(SOON);
                }),
            ),
            (
                "a user without the account",
                "eve",
                user_spec(|user| user.display_name = "Eve".to_owned()),
            ),
        ] {
            let change = put(called, &spec);
            assert_eq!(check(&world, &on_device("bob"), &change), Ok(()), "{what}");
        }
    }

    #[test]
    fn a_device_that_its_user_approved_needs_nobody_else() {
        let world = waiting();
        let bob = on_device("bob");
        let change = |given: Approval, spec: &PolicySpec| {
            let mut change = put("new", spec);
            if let PolicyChange::Put { approval, .. } = &mut change {
                *approval = given;
            }
            check(&world, &bob, &change)
        };
        let of_eve = device_of("eve", 95, |_| {});
        assert_eq!(change(Approval::Given, &of_eve), Ok(()));
        assert_eq!(
            change(Approval::Missing, &of_eve),
            Err(DenyCode::Escalation)
        );
        // It would do at once what bob may not.
        let of_alice = device_of("alice", 95, |_| {});
        assert_eq!(
            change(Approval::Given, &of_alice),
            Err(DenyCode::Escalation)
        );
        // Nobody signs which roles a token has.
        let token = token_of("eve", 95, |_| {});
        assert_eq!(change(Approval::Given, &token), Err(DenyCode::Escalation));
    }

    #[test]
    fn a_key_makes_no_key_that_can_do_more_or_lasts_longer_than_itself() {
        let mut world = waiting();
        let limited = |device: &mut DeviceSpec| device.roles_ceiling = Some(name("viewer"));
        world.put("small", device_of("bob", 93, limited));
        let short = |device: &mut DeviceSpec| device.expires_at = Some(SOON);
        world.put("short", device_of("bob", 94, short));
        let on = |n: u8| Principal::User {
            user: name("bob"),
            via: UserVia::Device(DeviceId::from_digest(&public(n).digest())),
        };
        let on_socket = Principal::User {
            user: name("bob"),
            via: UserVia::LocalSocket {
                node: node(1),
                uid: 1001,
            },
        };
        let token = Principal::Token {
            id: crate::testing::token_id("ci"),
            name: name("ci"),
            owner: name("bob"),
        };
        let viewer = |token: &mut TokenSpec| {
            token.roles[0].path = "/projects/lab".parse().unwrap();
            token.roles[0].role = name("viewer");
        };
        let account = |user: &mut UserSpec| {
            user.local_uids = [(name("home"), 1001), (name("attic"), 1001)].into();
        };
        let ends = |device: &mut DeviceSpec| device.expires_at = Some(SOON);
        // Which of the callers may do it: bob on his laptop, bob on the socket, on the device with a
        // ceiling, on the one that ends, and his token.
        for (what, called, spec, may) in [
            (
                "a token with every role",
                "new",
                token_of("bob", 95, |_| {}),
                [true, true, false, false, false],
            ),
            (
                "a token to look around",
                "new",
                token_of("bob", 95, viewer),
                [true, true, true, false, true],
            ),
            (
                "one that ends as well",
                "new",
                token_of("bob", 95, |token| {
                    viewer(token);
                    token.expires_at = Some(SOON);
                }),
                [true, true, true, true, true],
            ),
            (
                "the device that ends, without its end",
                "short",
                device_of("bob", 94, |_| {}),
                [true, true, false, false, false],
            ),
            (
                "a device",
                "new",
                device_of("bob", 95, |_| {}),
                [true, true, false, false, false],
            ),
            (
                "a device with a ceiling",
                "new",
                device_of("bob", 95, limited),
                [true, true, true, false, false],
            ),
            (
                "a device that ends",
                "new",
                device_of("bob", 95, ends),
                [true, true, false, true, false],
            ),
            (
                "an account",
                "bob",
                user_spec(account),
                [true, true, false, false, false],
            ),
        ] {
            let callers = [
                on_device("bob"),
                on_socket.clone(),
                on(93),
                on(94),
                token.clone(),
            ];
            let change = put(called, &spec);
            let can = callers.map(|by| check(&world, &by, &change).is_ok());
            assert_eq!(can, may, "{what}");
        }
    }

    #[test]
    fn a_node_that_moves_wakes_nothing_up() {
        for holder in [
            user("carol"),
            Subject::Group(name("crew")),
            // Eve operates the node already, but may not for ever.
            user("eve"),
        ] {
            let mut world = waiting();
            world.allow("eve", "/nodes/attic", user("eve"), "operator");
            world.allow("a", "/pools/ssd", holder, "operator");
            let before = world.nodes[&node(2)].clone();
            let mut after = before.clone();
            after.pools.insert(name("ssd"));
            let moved = |by| {
                let moved = check_node_change(&world.cx(), &on_device(by), &before, &after);
                moved.map_err(|denied| denied.code)
            };
            assert_eq!(moved("bob"), Err(DenyCode::Escalation));
            assert_eq!(moved("alice"), Ok(()));
        }
    }

    #[test]
    fn the_last_admin_stays() {
        let mut world = World::new();
        let alice = on_device("alice");
        let changes = [
            PolicyChange::Delete {
                kind: PolicyKind::Acl,
                name: name("admins"),
            },
            PolicyChange::Delete {
                kind: PolicyKind::User,
                name: name("alice"),
            },
            put("alice", &user_spec(|user| user.disabled = true)),
            put("admins", &acl("/", user("alice"), "viewer", true)),
            put("admins", &acl("/", user("alice"), "admin", false)),
        ];
        for change in &changes {
            assert_eq!(
                check(&world, &alice, change),
                Err(DenyCode::LastAdmin),
                "{change:?}"
            );
            assert_eq!(check(&world, &root_on(1), change), Err(DenyCode::LastAdmin));
        }
        let lost_device = PolicyChange::Delete {
            kind: PolicyKind::Device,
            name: name("alice"),
        };
        assert_eq!(check(&world, &alice, &lost_device), Ok(()));
        world.allow("more", "/", user("eve"), "admin");
        for change in &changes {
            assert_eq!(check(&world, &alice, change), Ok(()), "{change:?}");
        }
    }

    #[test]
    fn a_change_that_cannot_be_read_is_refused() {
        let world = World::new();
        let mut change = put("x", &user_spec(|_| {}));
        let PolicyChange::Put { object, .. } = &mut change else {
            unreachable!()
        };
        object.spec_json = b"{\"admin\":true}".to_vec();
        assert_eq!(
            check(&world, &root_on(1), &change),
            Err(DenyCode::Escalation)
        );
        let builtin = PolicyChange::Delete {
            kind: PolicyKind::Role,
            name: name("admin"),
        };
        assert_eq!(
            check(&world, &root_on(1), &builtin),
            Err(DenyCode::Escalation)
        );
    }

    #[test]
    fn guests_and_nodes_change_no_policy() {
        let world = World::new();
        let change = put("eve", &acl("/projects/lab", user("eve"), "viewer", true));
        let guest = Principal::Workload(crate::testing::guest(&[(1, 1)]));
        for by in [guest, Principal::Node { node: node(1) }, on_device("eve")] {
            assert_eq!(check(&world, &by, &change), Err(DenyCode::Escalation));
        }
    }

    #[test]
    fn a_pool_or_a_name_hands_out_a_node() {
        let mut world = clerk();
        world.allow("ssd", "/pools/ssd", user("eve"), "operator");
        let on_den = acl("/nodes/den", user("eve"), "operator", true);
        wait_for_den(&mut world, &on_den);
        world.allow("bob", "/nodes/attic", user("bob"), "viewer");
        let service = Subject::Service {
            name: name("backup"),
            node: name("attic"),
        };
        world.allow("backup", "/nodes/attic", service, "operator");
        let before = world.nodes[&node(2)].clone();
        let change = |by: &Principal, change: fn(&mut NodeFacts)| {
            let mut after = before.clone();
            change(&mut after);
            check_node_change(&world.cx(), by, &before, &after).map_err(|denied| denied.code)
        };
        let (alice, bob) = (on_device("alice"), on_device("bob"));
        let into_pool: fn(&mut NodeFacts) = |node| drop(node.pools.replace(name("ssd")));
        assert_eq!(change(&bob, into_pool), Err(DenyCode::Escalation));
        assert_eq!(change(&alice, into_pool), Ok(()));
        assert_eq!(
            change(&bob, |node| node.name = name("den")),
            Err(DenyCode::Escalation)
        );
        assert_eq!(change(&alice, |node| node.name = name("den")), Ok(()));
        assert_eq!(change(&bob, |node| node.name = name("loft")), Ok(()));
        assert_eq!(change(&bob, |node| node.pools.clear()), Ok(()));
        assert_eq!(change(&bob, |node| node.explicit_only = true), Ok(()));
        assert_eq!(
            change(&alice, |node| node.name = name("home")),
            Err(DenyCode::Escalation)
        );
        // Not even an admin's change counts if it starts from what the node is not.
        let mut claimed = before.clone();
        into_pool(&mut claimed);
        let result = check_node_change(&world.cx(), &alice, &claimed, &before);
        assert_eq!(result.unwrap_err().code, DenyCode::Escalation);
    }

    const PATHS: [&str; 10] = [
        "/",
        "/projects/lab",
        "/projects/default",
        "/pools/rack",
        "/pools/ssd",
        "/nodes/attic",
        "/storage/fast",
        "/images",
        "/images/debian",
        "/access",
    ];
    const ROLES: [&str; 5] = ["admin", "operator", "viewer", "clerk", "narrow"];
    const USERS: [&str; 3] = ["alice", "bob", "eve"];

    fn some(names: &'static [&str]) -> impl Strategy<Value = &'static str> {
        prop::sample::select(names)
    }

    fn privileges() -> impl Strategy<Value = PrivilegeSet> {
        let given: Vec<_> = (Privilege::ALL.iter())
            .copied()
            .filter(|p| p.fits_a_role())
            .collect();
        prop::sample::subsequence(given, 0..6).prop_map(|some| some.into_iter().collect())
    }

    fn entry() -> impl Strategy<Value = PolicySpec> {
        let subject = prop_oneof![
            3 => some(&USERS).prop_map(user),
            1 => Just(Subject::Group(name("crew"))),
            1 => Just(Subject::Token(name("ci"))),
            1 => Just(Subject::Service {
                name: name("nix"),
                node: name("attic")
            }),
        ];
        given_to(subject)
    }

    fn given_to(subject: impl Strategy<Value = Subject>) -> impl Strategy<Value = PolicySpec> {
        (some(&PATHS), subject, some(&ROLES), any::<bool>())
            .prop_map(|(path, subject, role, propagate)| acl(path, subject, role, propagate))
    }

    fn token_roles() -> impl Strategy<Value = Vec<TokenRole>> {
        let role =
            (some(&PATHS), some(&ROLES), any::<bool>()).prop_map(|(path, role, propagate)| {
                TokenRole {
                    path: path.parse().unwrap(),
                    role: name(role),
                    propagate,
                }
            });
        prop::collection::vec(role, 0..3)
    }

    fn some_end() -> impl Strategy<Value = Option<UnixMillis>> {
        prop::option::of((0..3u64).prop_map(|late| UnixMillis(NOW.0 + late)))
    }

    /// Every kind that can give rights, under names that are already in use.
    fn object() -> impl Strategy<Value = (&'static str, PolicySpec)> {
        let role = (some(&["clerk", "narrow"]), privileges()).prop_map(|(called, privileges)| {
            (
                called,
                PolicySpec::Role(RoleSpec {
                    privileges,
                    ..Default::default()
                }),
            )
        });
        let members = prop::sample::subsequence(USERS.to_vec(), 0..=3).prop_map(|members| {
            let members = members.into_iter().map(name).collect();
            ("crew", PolicySpec::Group(GroupSpec { members }))
        });
        let person = (some(&USERS), any::<bool>(), prop::option::of(1..4u32)).prop_map(
            |(called, disabled, uid)| {
                let local_uids = uid.into_iter().map(|uid| (name("attic"), uid)).collect();
                (
                    called,
                    PolicySpec::User(UserSpec {
                        disabled,
                        local_uids,
                        ..Default::default()
                    }),
                )
            },
        );
        // Some take over the name of a key from before.
        let another = || prop::bool::weighted(0.2).prop_map(|other| if other { 50 } else { 0 });
        let token = (
            some(&["ci", "spare"]),
            some(&USERS),
            token_roles(),
            some_end(),
            another(),
        )
            .prop_map(|(called, owner, roles, expires_at, another)| {
                let token = |token: &mut TokenSpec| {
                    (token.roles, token.expires_at) = (roles, expires_at);
                };
                (called, token_of(owner, token_key(called) + another, token))
            });
        let ceiling = prop::option::of(some(&ROLES));
        let device = (
            some(&["alice", "bob", "eve", "phone"]),
            some(&USERS),
            ceiling,
            some_end(),
            another(),
        )
            .prop_map(|(called, user, ceiling, expires_at, another)| {
                let device = |device: &mut DeviceSpec| {
                    device.roles_ceiling = ceiling.map(name);
                    device.expires_at = expires_at;
                };
                let user = if called == "phone" { user } else { called };
                (
                    called,
                    device_of(user, device_key(called) - another, device),
                )
            });
        let entry = (some(&["one", "two", "three"]), entry());
        prop_oneof![
            1 => role,
            1 => members,
            1 => person,
            1 => token,
            1 => device,
            2 => entry,
        ]
    }

    /// Places as they are in the fleet, built the way the server builds them.
    fn real_targets(world: &World) -> Vec<Target> {
        let nodes = &world.nodes;
        let mut targets = vec![
            Target::access(None),
            Target::fleet(),
            Target::image(name("debian"), node(1)),
        ];
        for project in ["lab", "default"].map(name) {
            targets.push(Target::project(project.clone()));
            targets.push(Target::grant(name("agents"), project.clone()));
            targets.push(Target::new_vm(project, node(2)));
        }
        for on in nodes.keys() {
            targets.push(Target::node(*on, nodes));
            targets.push(Target::storage(name("fast"), *on, nodes));
        }
        targets
    }

    /// Everybody who could ask for something, if the key has not ended.
    fn callers(world: &World) -> Vec<Principal> {
        let policy = &world.policy;
        let accounts = (1..4u32).filter_map(|uid| {
            Some(Principal::User {
                user: policy.local_user(&name("attic"), uid)?.clone(),
                via: UserVia::LocalSocket { node: node(2), uid },
            })
        });
        let devices = policy.devices.values().map(|device| Principal::User {
            user: device.spec.user.clone(),
            via: UserVia::Device(device.spec.id()),
        });
        let tokens = policy.tokens.iter().map(|(name, token)| Principal::Token {
            id: token.spec.id(),
            name: name.clone(),
            owner: token.spec.owner.clone(),
        });
        let service = Principal::Service {
            name: name("nix"),
            node: node(2),
        };
        devices
            .chain(tokens)
            .chain([service])
            .chain(accounts)
            .collect()
    }

    /// The key or the account, whoever it is for.
    fn credential(of: &Principal) -> String {
        match of {
            Principal::User { via, .. } => format!("{via:?}"),
            Principal::Token { id, .. } => format!("{id:?}"),
            other => format!("{other:?}"),
        }
    }

    fn acts_for(who: &Principal) -> Option<&Name> {
        match who {
            Principal::User { user, .. } => Some(user),
            Principal::Token { owner, .. } => Some(owner),
            _ => None,
        }
    }

    #[derive(Clone, Debug)]
    #[allow(clippy::large_enum_variant, reason = "a test makes few of them")]
    enum Step {
        Put(&'static str, PolicySpec),
        Delete(PolicyKind, &'static str),
        Pool(bool),
    }

    fn step() -> impl Strategy<Value = Step> {
        let gone = [
            (PolicyKind::User, "eve"),
            (PolicyKind::Group, "crew"),
            (PolicyKind::Role, "narrow"),
            (PolicyKind::Acl, "one"),
            (PolicyKind::Token, "ci"),
            (PolicyKind::Token, "spare"),
            (PolicyKind::Device, "eve"),
            (PolicyKind::Device, "phone"),
        ];
        prop_oneof![
            8 => object().prop_map(|(called, spec)| Step::Put(called, spec)),
            1 => prop::sample::select(gone.to_vec())
                .prop_map(|(kind, called)| Step::Delete(kind, called)),
            1 => any::<bool>().prop_map(Step::Pool),
        ]
    }

    impl World {
        fn attic(&self, in_ssd: bool) -> NodeFacts {
            let mut attic = self.nodes[&node(2)].clone();
            attic.pools = if in_ssd { ["ssd"] } else { ["rack"] }.map(name).into();
            attic
        }

        /// Does what the writer asks for, if he may.
        fn attempt(&mut self, by: &Principal, step: &Step) {
            match step {
                Step::Put(called, spec) => {
                    if check(self, by, &put(called, spec)).is_ok() {
                        self.put(called, spec.clone());
                    }
                }
                Step::Delete(kind, called) => {
                    let (kind, name) = (*kind, name(called));
                    let change = PolicyChange::Delete {
                        kind,
                        name: name.clone(),
                    };
                    if check(self, by, &change).is_ok() {
                        self.policy.delete(kind, &name);
                    }
                }
                Step::Pool(in_ssd) => {
                    let (before, after) = (self.nodes[&node(2)].clone(), self.attic(*in_ssd));
                    if check_node_change(&self.cx(), by, &before, &after).is_ok() {
                        self.nodes.insert(after.id, after);
                    }
                }
            }
        }
    }

    /// What somebody does who may do everything, and who does not look for what it wakes up.
    #[derive(Clone, Debug)]
    #[allow(clippy::large_enum_variant, reason = "a test makes few of them")]
    enum Wake {
        EnableAll,
        AllJoin,
        AllLeave,
        TakeAway(&'static str),
        /// To a user who can use it, and not on a pool. A right for a group or a token is meant for
        /// whoever that is by now, and one on a pool for all nodes that are in it by now.
        Give(&'static str, PolicySpec),
        Prolong,
        Pool(bool),
    }

    fn wake() -> impl Strategy<Value = Wake> {
        let given = some(&USERS).prop_flat_map(|to| (Just(to), given_to(Just(user(to)))));
        let given = given.prop_filter("not on a pool", |(_, entry)| {
            !matches!(entry, PolicySpec::Acl(acl) if matches!(acl.path, ScopePath::Pool(_)))
        });
        prop_oneof![
            Just(Wake::EnableAll),
            Just(Wake::AllJoin),
            Just(Wake::AllLeave),
            some(&["one", "two", "three"]).prop_map(Wake::TakeAway),
            given.prop_map(|(to, entry)| Wake::Give(to, entry)),
            Just(Wake::Prolong),
            any::<bool>().prop_map(Wake::Pool),
        ]
    }

    fn wake_up(world: &mut World, nth: usize, wake: &Wake) {
        // What is not there any more cannot be woken up.
        match wake {
            Wake::EnableAll => {
                for user in world.policy.users.values_mut() {
                    user.spec.disabled = false;
                }
            }
            Wake::AllJoin => {
                // Whoever lets somebody in by name wants him to be able to come in.
                wake_up(world, nth, &Wake::EnableAll);
                let Policy { users, groups, .. } = &mut world.policy;
                if let Some(crew) = groups.get_mut(&name("crew")) {
                    crew.spec.members.extend(users.keys().cloned());
                }
            }
            Wake::AllLeave => {
                if let Some(crew) = world.policy.groups.get_mut(&name("crew")) {
                    crew.spec.members.clear();
                }
            }
            Wake::TakeAway(entry) => world.policy.delete(PolicyKind::Acl, &name(entry)),
            Wake::Give(to, entry) => {
                if let Some(user) = world.policy.users.get_mut(&name(to)) {
                    user.spec.disabled = false;
                }
                // One that replaces another takes a right away.
                let _ = world.try_put(&format!("later-{nth}"), entry.clone());
            }
            Wake::Prolong => {
                for token in world.policy.tokens.values_mut() {
                    token.spec.expires_at = None;
                }
                for device in world.policy.devices.values_mut() {
                    device.spec.expires_at = None;
                }
            }
            Wake::Pool(in_ssd) => drop(world.nodes.insert(node(2), world.attic(*in_ssd))),
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        /// The same happens afterwards, with and without what the writer did before. Whatever
        /// somebody can do only because of him, he could do himself.
        #[test]
        fn nobody_ever_gets_more_than_the_writer_held(
            setup in prop::collection::vec(object(), 0..12),
            helper in some(&["bob", "eve"]),
            writer in prop::option::of(any::<prop::sample::Index>()),
            steps in prop::collection::vec(step(), 1..6),
            wakes in prop::collection::vec(wake(), 0..6),
        ) {
            let mut world = World::new();
            world.role("clerk", &[Privilege::AccessModify]);
            world.role("narrow", &[Privilege::VmRead]);
            for (called, spec) in setup {
                // Some accounts collide; those objects are left out.
                let _ = world.try_put(called, spec);
            }
            // Many of the others may change nothing, or may do everything.
            world.role("helper", &[Privilege::AccessModify, Privilege::KeyManage]);
            world.allow("helper", "/access", user(helper), "helper");
            world.policy.users.get_mut(&name(helper)).unwrap().spec.disabled = false;
            let by = writer.map_or_else(
                || on_device(helper),
                |writer| writer.get(&callers(&world)).clone(),
            );
            let (mut without, mut with) = (world.clone(), world.clone());
            for step in &steps {
                with.attempt(&by, step);
            }
            for (nth, wake) in wakes.iter().enumerate() {
                wake_up(&mut without, nth, wake);
                wake_up(&mut with, nth, wake);
            }
            let before = callers(&without);
            let places = [&world, &without, &with].map(real_targets);
            let can = |policy: &World, (nodes, at): (&World, usize), who: &Principal, place: usize, now| {
                let cx = AuthContext { now, nodes: &nodes.nodes, ..policy.cx() };
                crate::effective_on(&cx, who, &places[at][place])
            };
            for (who, now) in callers(&with).iter().flat_map(|who| {
                [NOW, UnixMillis(NOW.0 + 1), UnixMillis(u64::MAX)].map(|now| (who, now))
            }) {
                let earlier = before.iter().find(|other| credential(other) == credential(who));
                let is_his = acts_for(who).is_some() && acts_for(who) == acts_for(&by);
                for (place, target) in places[2].iter().enumerate() {
                    let mut gain = can(&with, (&with, 2), who, place, now);
                    // Most of it is there anyway, so the first reason saves the time for the others.
                    for (other, policy, nodes, now) in [
                        (earlier, &without, (&without, 1), now),
                        (Some(&by), &world, (&world, 0), NOW),
                        (Some(&by), &world, (&without, 1), NOW),
                        // His own keys may use what somebody gives to him later.
                        (is_his.then_some(&by), &without, (&without, 1), now),
                    ] {
                        if let Some(other) = other && !gain.is_empty() {
                            let reason = can(policy, nodes, other, place, now);
                            gain.retain(|had| !reason.contains(had));
                        }
                    }
                    prop_assert!(
                        gain.is_empty(),
                        "{who:?} has {gain:?} on {target:?} at {now:?} because of {by:?}"
                    );
                }
            }
        }

        #[test]
        fn a_grant_gives_nothing_that_its_author_lacks(
            setup in prop::collection::vec(object(), 0..8),
            given in prop::sample::subsequence(crate::GUEST_GRANTABLE.to_vec(), 0..=4),
            ceilings in crate::testing::ceilings(),
            writer in some(&USERS),
        ) {
            let mut world = World::new();
            world.role("clerk", &[Privilege::AccessModify]);
            world.role("narrow", &[Privilege::VmRead]);
            for (called, spec) in setup {
                let _ = world.try_put(called, spec);
            }
            let by = on_device(writer);
            let ceilings = Ceilings { nodes: NodeCeiling::Host, ..ceilings };
            let spec = grant_by(writer, |spec, resolved| {
                spec.privileges = given.iter().copied().collect();
                resolved.images = (ceilings.images.iter())
                    .map(|image| (image.clone(), crate::testing::debian()))
                    .collect();
                spec.ceilings = ceilings.clone();
            });
            if check(&world, &by, &put("g", &spec)).is_ok() {
                let cx = world.cx();
                let has = |target: &Target| crate::effective_on(&cx, &by, target);
                let children = has(&Target::new_vm(name("lab"), node(1)));
                prop_assert!(given.iter().all(|privilege| children.contains(privilege)));
                for image in &ceilings.images {
                    let image = Target::image(image.clone(), node(1));
                    prop_assert!(has(&image).contains(&Privilege::ImageUse));
                }
                for pool in &ceilings.storage {
                    let pool = Target::storage(pool.clone(), node(1), &world.nodes);
                    prop_assert!(has(&pool).contains(&Privilege::StorageUse));
                }
                let host = Target::node(node(1), &world.nodes);
                prop_assert!(has(&host).contains(&Privilege::NodeTarget));
            }
        }
    }
}
