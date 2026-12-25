//! The rule that nobody hands out what they do not hold. It compares what everyone can do before
//! and after a change, so it needs no list of the ways in which a change can give rights away.

use std::collections::{BTreeMap, BTreeSet};

use berth_types::{DeviceId, Name, NodeId, TokenId, VmId, VolumeRef};

use crate::{
    AuthContext, Creator, Denied, DenyCode, GrantResolved, GrantSpec, NodeCeiling, NodeFacts,
    Policy, PolicyChange, PolicyError, PolicySpec, Principal, Privilege, PrivilegeSet, ScopePath,
    Subject, Target, UserVia, node::node_named, rights::Rights,
};

/// Whoever may gain something. Keys are known by their id, because a key that takes over the name
/// of another one is somebody else.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Party {
    User(Name),
    Device(DeviceId),
    Token(TokenId),
    Service { name: Name, node: Name },
    Account { node: NodeId, uid: u32 },
}

fn refused(error: &PolicyError) -> Denied {
    Denied::new(DenyCode::Escalation, error.to_string())
}

/// Nobody may hand out what they do not hold, and the last admin cannot be removed.
pub fn check_policy_change(
    cx: &AuthContext<'_>,
    by: &Principal,
    change: &PolicyChange,
) -> Result<(), Denied> {
    let writer = Rights::of(cx, by)?;
    let mut policy = cx.policy.clone();
    let none = BTreeMap::new();
    let projects = match change {
        PolicyChange::Put { object, projects } => {
            let spec = object.spec().map_err(|error| refused(&error))?;
            (policy.check(&object.name, &spec, cx.nodes)).map_err(|error| refused(&error))?;
            if let PolicySpec::Grant { spec, resolved } = &spec {
                check_grant(cx, by, &writer, &object.name, spec, resolved, projects)?;
            }
            policy.put(object, spec, cx.now);
            projects
        }
        PolicyChange::Delete { kind, name } => {
            (policy.check_delete(*kind, name)).map_err(|error| refused(&error))?;
            policy.delete(*kind, name);
            &none
        }
    };
    let after = AuthContext {
        policy: &policy,
        ..*cx
    };
    for party in parties(cx).union(&parties(&after)) {
        let (had, has) = (rights_of(cx, party), rights_of(&after, party));
        if had == has {
            continue;
        }
        let paths = [&had, &has, &Some(writer.clone())]
            .into_iter()
            .flatten()
            .flat_map(Rights::paths)
            .cloned()
            .collect();
        for place in places(&paths, cx, projects) {
            let gain = gained(had.as_ref(), (cx, &place), has.as_ref(), (&after, &place));
            check_gain(cx, &writer, party, &gain, &place)?;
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

/// Pools and names decide who controls a node, so changing them hands out rights as well.
pub fn check_node_change(
    cx: &AuthContext<'_>,
    by: &Principal,
    before: &NodeFacts,
    after: &NodeFacts,
) -> Result<(), Denied> {
    let writer = Rights::of(cx, by)?;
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
    for party in &parties(cx) {
        let had = rights_of(cx, party);
        // A service is known by the name of its node, which is what may have changed.
        let party = match party {
            Party::Service { name, node } if *node == before.name => Party::Service {
                name: name.clone(),
                node: after.name.clone(),
            },
            party => party.clone(),
        };
        let has = rights_of(&then, &party);
        let paths: BTreeSet<_> = [&had, &has]
            .into_iter()
            .flatten()
            .flat_map(Rights::paths)
            .collect();
        let storage = paths.into_iter().filter_map(|path| match path {
            ScopePath::Storage(name) => Some(name),
            _ => None,
        });
        for pool in storage.map(Some).chain([None]) {
            let places = on_node(cx, before.id, pool);
            for (was, is) in places.iter().zip(&on_node(&then, before.id, pool)) {
                let gain = gained(had.as_ref(), (cx, was), has.as_ref(), (&then, is));
                check_gain(cx, &writer, &party, &gain, was)?;
            }
        }
    }
    Ok(())
}

fn gained(
    had: Option<&Rights>,
    (before, was): (&AuthContext<'_>, &Target),
    has: Option<&Rights>,
    (after, is): (&AuthContext<'_>, &Target),
) -> PrivilegeSet {
    let had = had.map(|rights| rights.on(before, was)).unwrap_or_default();
    let has = has.map(|rights| rights.on(after, is)).unwrap_or_default();
    has.difference(&had).copied().collect()
}

fn check_gain(
    cx: &AuthContext<'_>,
    writer: &Rights,
    party: &Party,
    gain: &PrivilegeSet,
    place: &Target,
) -> Result<(), Denied> {
    if gain.is_empty() {
        return Ok(());
    }
    let own = writer.on(cx, place);
    gain.iter()
        .find(|privilege| !own.contains(privilege))
        .map_or(Ok(()), |privilege| {
            Err(escalation(format!(
                "this gives {privilege} on {} to {party}, which you do not have there yourself",
                place.paths.first().unwrap_or(&place.own),
            )))
        })
}

fn escalation(detail: impl Into<String>) -> Denied {
    Denied::new(DenyCode::Escalation, detail)
}

impl std::fmt::Display for Party {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::User(name) => write!(f, "the user {name}"),
            Self::Device(id) => write!(f, "the device {id}"),
            Self::Token(id) => write!(f, "the token {id}"),
            Self::Service { name, node } => write!(f, "the service {name} on {node}"),
            Self::Account { node, uid } => write!(f, "the account {uid} on {node}"),
        }
    }
}

fn parties(cx: &AuthContext<'_>) -> BTreeSet<Party> {
    let Policy {
        users,
        acl,
        tokens,
        devices,
        ..
    } = cx.policy;
    let accounts = users.values().flat_map(|user| {
        (user.spec.local_uids.iter()).filter_map(|(node, uid)| {
            let node = node_named(cx.nodes, node)?.id;
            Some(Party::Account { node, uid: *uid })
        })
    });
    let services = acl.values().filter_map(|acl| match &acl.spec.subject {
        Subject::Service { name, node } => Some(Party::Service {
            name: name.clone(),
            node: node.clone(),
        }),
        _ => None,
    });
    (users.keys().cloned().map(Party::User))
        .chain(
            devices
                .values()
                .map(|device| Party::Device(device.spec.id())),
        )
        .chain(tokens.values().map(|token| Party::Token(token.spec.id())))
        .chain(accounts)
        .chain(services)
        .collect()
}

/// `None` for whoever does not exist or may do nothing at all.
fn rights_of(cx: &AuthContext<'_>, party: &Party) -> Option<Rights> {
    match party {
        Party::User(name) => {
            Rights::of_creator(cx, &Creator::Subject(Subject::User(name.clone()))).ok()
        }
        Party::Device(id) => {
            let (_, device) = cx.policy.device(id)?;
            let user = device.spec.user.clone();
            let via = UserVia::Device(*id);
            Rights::of(cx, &Principal::User { user, via }).ok()
        }
        Party::Token(id) => {
            let (name, token) = cx.policy.token(id)?;
            let (name, owner) = (name.clone(), token.spec.owner.clone());
            let id = *id;
            Rights::of(cx, &Principal::Token { id, name, owner }).ok()
        }
        Party::Service { name, node } => Rights::of_creator(
            cx,
            &Creator::Subject(Subject::Service {
                name: name.clone(),
                node: node.clone(),
            }),
        )
        .ok(),
        Party::Account { node, uid } => {
            let user = cx.policy.local_user(&cx.nodes.get(node)?.name, *uid)?;
            rights_of(cx, &Party::User(user.clone()))
        }
    }
}

fn admins(cx: &AuthContext<'_>) -> usize {
    (cx.policy.users.keys())
        .filter_map(|user| rights_of(cx, &Party::User(user.clone())))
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
    if by.creator(cx.nodes).as_ref() != Some(&resolved.creator) {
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
        .chain(storage)
        .chain(targets)
        .chain(bound);
    gives
        .find(|(privilege, on)| !writer.on(cx, on).contains(privilege))
        .map_or(Ok(()), |(privilege, on)| {
            Err(escalation(format!(
                "the grant gives {privilege} on {}, which you do not have there yourself",
                on.paths.first().unwrap_or(&on.own),
            )))
        })
}

#[cfg(test)]
mod tests {
    use berth_types::{Labels, UnixMillis};
    use proptest::prelude::*;

    use super::*;
    use crate::{
        AclSpec, BuiltinRole, Ceilings, DeviceSpec, GroupSpec, PolicyKind, PolicyObject, RoleSpec,
        TokenRole, TokenSpec, UserSpec,
        testing::{
            NOW, World, acl, device_key, grant, name, node, on_device, public, root_on, token_key,
            user, vm,
        },
    };

    fn put(called: &str, spec: &PolicySpec) -> PolicyChange {
        let object = PolicyObject::new(name(called), Labels::default(), None, spec).unwrap();
        PolicyChange::Put {
            object: Box::new(object),
            projects: [(vm(1), name("lab"))].into(),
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
        world.policy.put(&object, entry.clone(), NOW);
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
        } = grant(Creator::Subject(user(who)))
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
            spec.expires_at = Some(NOW.after(berth_types::Millis(1)));
        };
        let mut world = clerk();
        world.put("agents", grant_by("alice", small));
        let wider: [(&str, Change); 6] = [
            ("a privilege", |spec, _| {
                spec.privileges.insert(Privilege::VmExec);
            }),
            ("no end", |spec, _| spec.expires_at = None),
            ("a later end", |spec, _| {
                spec.expires_at = Some(NOW.after(berth_types::Millis(2)));
            }),
            ("another image of the same name", |_, resolved| {
                resolved.images = [(name("debian"), berth_types::Sha256::of(b"evil"))].into();
            }),
            ("the same VM id on another node", |_, resolved| {
                resolved.bound = [(vm(1), node(2))].into();
            }),
            ("another author", |_, resolved| {
                resolved.creator = Creator::Subject(user("bob"));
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

    const PATHS: [&str; 9] = [
        "/",
        "/projects/lab",
        "/projects/default",
        "/pools/rack",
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
            some(&USERS).prop_map(user),
            Just(Subject::Group(name("crew"))),
            Just(Subject::Token(name("ci"))),
            Just(Subject::Service {
                name: name("nix"),
                node: name("attic")
            }),
        ];
        (some(&PATHS), subject, some(&ROLES), any::<bool>()).prop_map(
            |(path, subject, role, propagate)| {
                PolicySpec::Acl(AclSpec {
                    path: path.parse().unwrap(),
                    subject,
                    role: name(role),
                    propagate,
                })
            },
        )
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
        let token = (some(&USERS), token_roles(), prop::option::of(0..2u64)).prop_map(
            |(owner, roles, late)| {
                (
                    "ci",
                    PolicySpec::Token(TokenSpec {
                        owner: name(owner),
                        public_key: public(token_key("ci")),
                        roles,
                        expires_at: late.map(|late| UnixMillis(NOW.0 + late)),
                    }),
                )
            },
        );
        let device = (some(&USERS), prop::option::of(some(&ROLES))).prop_map(|(of, ceiling)| {
            (
                of,
                PolicySpec::Device(DeviceSpec {
                    user: name(of),
                    public_key: public(device_key(of)),
                    roles_ceiling: ceiling.map(name),
                    expires_at: None,
                }),
            )
        });
        let entry = (some(&["one", "two", "three"]), entry());
        prop_oneof![role, members, person, token, device, entry]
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

    fn callers(world: &World) -> Vec<Principal> {
        let accounts = (1..4u32).filter_map(|uid| {
            let user = world.policy.local_user(&name("attic"), uid)?.clone();
            Some(Principal::User {
                user,
                via: UserVia::LocalSocket { node: node(2), uid },
            })
        });
        let ci = &world.policy.tokens[&name("ci")].spec;
        let token = Principal::Token {
            id: ci.id(),
            name: name("ci"),
            owner: ci.owner.clone(),
        };
        let service = Principal::Service {
            name: name("nix"),
            node: node(2),
        };
        USERS
            .map(on_device)
            .into_iter()
            .chain([token, service])
            .chain(accounts)
            .collect()
    }

    /// The same caller before the change. A local account may have been somebody else.
    fn earlier(world: &World, now: &Principal) -> Option<Principal> {
        match now {
            Principal::User {
                via: via @ UserVia::LocalSocket { uid, .. },
                ..
            } => {
                let user = world.policy.local_user(&name("attic"), *uid)?.clone();
                Some(Principal::User { user, via: *via })
            }
            Principal::Token {
                id, name: called, ..
            } => {
                let owner = world.policy.tokens[called].spec.owner.clone();
                Some(Principal::Token {
                    id: *id,
                    name: called.clone(),
                    owner,
                })
            }
            other => Some(other.clone()),
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn nobody_gives_more_than_they_hold(
            setup in prop::collection::vec(object(), 0..12),
            (called, spec) in object(),
            writer in some(&USERS),
        ) {
            let mut world = World::new();
            world.role("clerk", &[Privilege::AccessModify]);
            world.role("narrow", &[Privilege::VmRead]);
            for (called, spec) in setup {
                // Some accounts collide; those objects are left out.
                let _ = world.try_put(called, spec);
            }
            let by = on_device(writer);
            let change = put(called, &spec);
            if check(&world, &by, &change).is_ok() {
                let before = world.clone();
                world.put(called, spec);
                for who in callers(&world) {
                    for place in real_targets(&world) {
                        let had = earlier(&before, &who).map(|who| {
                            crate::effective_on(&before.cx(), &who, &place)
                        }).unwrap_or_default();
                        let has = crate::effective_on(&world.cx(), &who, &place);
                        let own = crate::effective_on(&before.cx(), &by, &place);
                        let gain: PrivilegeSet = has.difference(&had).copied().collect();
                        prop_assert!(
                            gain.is_subset(&own),
                            "{who:?} gained {gain:?} on {place:?} from {by:?}"
                        );
                    }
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
