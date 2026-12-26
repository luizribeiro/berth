//! What this version makes of a policy that a newer one wrote.

use berth_types::{Labels, Name};
use serde_json::{Value, json};

use crate::{
    AccessRequest, DenyCode, GuestExposure, PolicyChange, PolicyError, PolicyKind, PolicyObject,
    PolicySpec, Principal, Privilege, Subject, Target, authorize, check_policy_change,
    effective_on,
    testing::{
        NOW, World, acl, chain, creator, demand, grant, guest, name, node, on_device, project,
        root_on, token_id, user, vm,
    },
};

/// Every kind of object is in use: carol gets something through a group and through a role.
fn world() -> World {
    let mut world = World::new();
    let carol = json!({ "displayName": "Carol", "localUids": { "home": 1003 } });
    put(&mut world, PolicyKind::User, "carol", &carol);
    let crew = json!({ "members": ["carol"] });
    put(&mut world, PolicyKind::Group, "crew", &crew);
    let few = json!({ "vm": { "vcpus": 4 } });
    let limits = json!({ "limits": few, "projectLimits": { "lab": few } });
    put(&mut world, PolicyKind::Settings, "fleet", &limits);
    world.role("hands", &[Privilege::VmExec, Privilege::VmRead]);
    world.put(
        "crew",
        acl("/projects/lab", Subject::Group(name("crew")), "hands", true),
    );
    world.put(
        "ci",
        acl("/projects/lab", Subject::Token(name("ci")), "hands", true),
    );
    world
}

fn object(kind: PolicyKind, called: &str, spec: &Value) -> PolicyObject {
    PolicyObject {
        kind,
        name: name(called),
        labels: Labels::default(),
        managed_by: None,
        spec_json: spec.to_string().into_bytes(),
        resolved_json: Vec::new(),
    }
}

fn put(world: &mut World, kind: PolicyKind, called: &str, spec: &Value) {
    let object = object(kind, called, spec);
    let id = world.next_id();
    world.policy.put_read(&object, object.read(), id, NOW);
}

/// The object as the home node would sign it.
fn signed(world: &World, kind: PolicyKind, called: &Name) -> PolicyObject {
    let policy = &world.policy;
    let spec = match kind {
        PolicyKind::Project => PolicySpec::Project(policy.projects[called].spec.clone()),
        PolicyKind::User => PolicySpec::User(policy.users[called].spec.clone()),
        PolicyKind::Group => PolicySpec::Group(policy.groups[called].spec.clone()),
        PolicyKind::Role => PolicySpec::Role(policy.roles[called].spec.clone()),
        PolicyKind::Acl => PolicySpec::Acl(policy.acl[called].spec.clone()),
        PolicyKind::Token => PolicySpec::Token(policy.tokens[called].spec.clone()),
        PolicyKind::Device => PolicySpec::Device(policy.devices[called].spec.clone()),
        PolicyKind::Grant => PolicySpec::Grant {
            spec: Box::new(policy.grants[called].entry.spec.clone()),
            resolved: policy.grants[called].resolved.clone(),
        },
        PolicyKind::Settings => PolicySpec::Settings(policy.settings[called].spec.clone()),
    };
    PolicyObject::new(called.clone(), Labels::default(), None, &spec).unwrap()
}

fn principals() -> Vec<Principal> {
    let mut all: Vec<_> = ["alice", "bob", "eve"].map(on_device).into();
    all.push(Principal::Token {
        id: token_id("ci"),
        name: name("ci"),
        owner: name("bob"),
    });
    all.push(Principal::User {
        user: name("carol"),
        via: crate::UserVia::LocalSocket {
            node: node(1),
            uid: 1003,
        },
    });
    all.push(Principal::Workload(guest(&[(1, 1)])));
    all.push(root_on(1));
    all
}

fn a_vm() -> Target {
    let chain = chain(&[(1, 1), (2, 1)]);
    Target::vm(vm(2), node(1), project("lab"), chain)
}

/// Who may do what to a VM of the project `lab`, a child of VM 1.
fn allowed(world: &World) -> Vec<(usize, Privilege)> {
    let target = a_vm();
    let decide = |who: &Principal, privilege| {
        let request = AccessRequest {
            op: "test",
            privilege,
            guest: GuestExposure::Granted,
            principal: who,
            target: &target,
            uses: &[],
            demand: None,
            grant: None,
            manager: None,
        };
        authorize(&world.cx(), &request).is_ok()
    };
    let who = principals();
    (who.iter().enumerate())
        .flat_map(|(at, who)| {
            Privilege::ALL
                .iter()
                .map(move |privilege| (at, who, *privilege))
        })
        .filter(|(_, who, privilege)| decide(who, *privilege))
        .map(|(at, _, privilege)| (at, privilege))
        .collect()
}

fn is_subset<T: PartialEq>(less: &[T], more: &[T]) -> bool {
    less.iter().all(|one| more.contains(one))
}

/// Calls `with` for every place in the value where a newer version could have added a field.
fn each_struct(value: &Value, with: &mut impl FnMut(Value)) {
    fn walk(at: &mut Vec<String>, value: &Value, all: &Value, with: &mut impl FnMut(Value)) {
        match value {
            Value::Object(fields) => {
                let mut changed = all.clone();
                let here = format!("/{}", at.join("/"));
                let here = if at.is_empty() { "" } else { &here };
                changed.pointer_mut(here).unwrap()["later"] = json!({ "only": "sundays" });
                with(changed);
                for (name, field) in fields {
                    at.push(name.clone());
                    walk(at, field, all, with);
                    at.pop();
                }
            }
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    at.push(index.to_string());
                    walk(at, item, all, with);
                    at.pop();
                }
            }
            _ => {}
        }
    }
    walk(&mut Vec::new(), value, value, with);
}

const OBJECTS: [(PolicyKind, &str); 14] = [
    (PolicyKind::Project, "lab"),
    (PolicyKind::User, "alice"),
    (PolicyKind::User, "bob"),
    (PolicyKind::User, "carol"),
    (PolicyKind::Group, "crew"),
    (PolicyKind::Role, "hands"),
    (PolicyKind::Acl, "admins"),
    (PolicyKind::Acl, "crew"),
    (PolicyKind::Acl, "ci"),
    (PolicyKind::Token, "ci"),
    (PolicyKind::Device, "bob"),
    (PolicyKind::Device, "eve"),
    (PolicyKind::Grant, "agents"),
    (PolicyKind::Settings, "fleet"),
];

#[test]
fn something_unknown_never_gives_anybody_more() {
    let before = world();
    let could = allowed(&before);
    let mut places = 0;
    for (kind, called) in OBJECTS {
        let whole = signed(&before, kind, &name(called));
        let mut check = |object: PolicyObject| {
            places += 1;
            let mut world = before.clone();
            assert!(object.spec().is_err(), "a caller must not send {object:?}");
            let id = world.next_id();
            world.policy.put_read(&object, object.read(), id, NOW);
            let can = allowed(&world);
            assert!(is_subset(&can, &could), "{kind} {called}");
            if could.len() == can.len() {
                // Eve has no rights that could go, and what is said about another project takes
                // none in this one.
                let mut unknown = world.policy.unknown();
                let of_another = unknown.all(|(.., path)| path.starts_with("projectLimits.later."));
                assert!(called == "eve" || of_another, "{kind} {called}: {object:?}");
            }
            assert!(
                world
                    .policy
                    .unknown()
                    .any(|(of, at, _)| (of, at.as_str()) == (kind, called))
            );

            // The next version of the object that is known in full brings everything back.
            let id = world.next_id();
            world.policy.put(&whole, whole.spec().unwrap(), id, NOW);
            assert_eq!(allowed(&world), could, "{kind} {called}");
            assert_eq!(world.policy.unknown().count(), 0);
        };
        each_struct(
            &serde_json::from_slice(&whole.spec_json).unwrap(),
            &mut |spec| {
                check(PolicyObject {
                    spec_json: spec.to_string().into_bytes(),
                    ..whole.clone()
                });
            },
        );
        if kind == PolicyKind::Grant {
            each_struct(
                &serde_json::from_slice(&whole.resolved_json).unwrap(),
                &mut |resolved| {
                    check(PolicyObject {
                        resolved_json: resolved.to_string().into_bytes(),
                        ..whole.clone()
                    });
                },
            );
        }
        // Not a single field of it makes sense here.
        check(PolicyObject {
            spec_json: b"7".to_vec(),
            ..whole.clone()
        });
    }
    assert!(places > 30, "{places}");
}

#[test]
fn a_privilege_that_nobody_knows_leaves_the_others() {
    let mut world = world();
    let could = allowed(&world);
    let hands = json!({ "privileges": ["vm.exec", "vm.migrate", "vm.read"] });
    put(&mut world, PolicyKind::Role, "hands", &hands);
    assert_eq!(allowed(&world), could);
    let unknown: Vec<_> = world.policy.unknown().map(|(_, _, path)| path).collect();
    assert_eq!(unknown, ["privileges[vm.migrate]"]);
}

#[test]
fn a_default_that_nobody_knows_is_ignored_and_a_limit_is_not() {
    let known = world();
    let could = allowed(&known);
    let mut world = known.clone();
    put(
        &mut world,
        PolicyKind::Project,
        "lab",
        &json!({ "defaults": { "weather": "rain" } }),
    );
    assert_eq!(allowed(&world), could);

    put(
        &mut world,
        PolicyKind::Project,
        "lab",
        &json!({ "access": { "hours": [9, 17] } }),
    );
    assert_ne!(allowed(&world), could);

    put(
        &mut world,
        PolicyKind::Project,
        "lab",
        &json!({ "quota": { "vms": 3 } }),
    );
    let lost: Vec<_> = (could.iter())
        .filter(|one| !allowed(&world).contains(one))
        .map(|(_, privilege)| *privilege)
        .collect();
    assert!(!lost.is_empty() && lost.iter().all(|privilege| privilege.has_limits()));
    // Whatever runs can still be seen, stopped and removed, also by an administrator.
    let admin = principals().len() - 1;
    for privilege in [Privilege::VmRead, Privilege::VmPower, Privilege::VmDelete] {
        assert!(allowed(&world).contains(&(admin, privilege)));
    }
    assert!(!allowed(&world).contains(&(admin, Privilege::VmExec)));

    let (who, target) = (root_on(1), Target::new_vm(name("lab"), node(1)));
    let create = |target: &Target, uses: &[crate::Use<'_>]| {
        let request = AccessRequest {
            op: "vm.create",
            privilege: Privilege::VmCreate,
            guest: GuestExposure::Granted,
            principal: &who,
            target,
            uses,
            demand: None,
            grant: None,
            manager: None,
        };
        authorize(&world.cx(), &request)
    };
    let refused = create(&target, &[]).unwrap_err();
    assert_eq!(refused.code, DenyCode::NeedsUpdate);
    assert_eq!(
        refused.detail,
        "this node cannot enforce quota of the project lab; update berth on it"
    );
    // Another project has nothing to do with it, unless something of this one is used.
    let elsewhere = Target::new_vm(name("default"), node(1));
    create(&elsewhere, &[]).unwrap();
    let source = a_vm();
    let clone = [crate::Use {
        privilege: Privilege::VmConfigure,
        target: &source,
    }];
    assert_eq!(
        create(&elsewhere, &clone).unwrap_err().code,
        DenyCode::NeedsUpdate
    );
}

/// Whoever asks about one project does not hear that there are others.
#[test]
fn what_is_unknown_about_a_project_names_no_other_one() {
    let mut world = world();
    let limits = json!({ "vm": { "gpus": 1 } });
    let settings = json!({
        "defaults": { "disk": "fast" },
        "projectLimits": { "lab": limits, "web": limits },
    });
    put(&mut world, PolicyKind::Settings, "fleet", &settings);
    for called in ["lab", "web"] {
        let project = json!({ called: 9 });
        put(&mut world, PolicyKind::Project, called, &project);
    }
    let lab = name("lab");
    let about: Vec<_> = world.policy.unknown_about(&lab).collect();
    assert_eq!(
        about,
        [
            (PolicyKind::Project, "lab"),
            (PolicyKind::Settings, "defaults.disk"),
            (PolicyKind::Settings, "projectLimits.lab.vm.gpus"),
        ]
    );
}

/// What the settings of a newer fleet stop in two projects, of making VMs and of using them.
#[test]
fn an_unknown_limit_of_the_fleet_stops_only_what_it_may_be_about() {
    use Privilege as P;
    let stopped = |called: &str, spec: Value| {
        let mut world = world();
        put(&mut world, PolicyKind::Settings, called, &spec);
        let stopped = |project: &str| {
            let project = name(project);
            let all = Privilege::ALL.iter().copied();
            let stops = |privilege: &P| world.policy.unknown_limit(&project, *privilege).is_some();
            all.filter(stops).collect::<Vec<_>>()
        };
        (stopped("lab"), stopped("web"))
    };
    let nothing: Vec<P> = Vec::new();
    let making = vec![P::VmCreate, P::VmConfigure];
    let using: Vec<_> = P::ALL.iter().copied().filter(|p| p.has_limits()).collect();
    assert!(using.len() > making.len() && making.iter().all(|privilege| using.contains(privilege)));

    let lab = |limits: Value| json!({ "projectLimits": { "lab": limits } });
    for (spec, expected) in [
        (
            json!({ "defaults": { "disk": "fast" } }),
            (&nothing, &nothing),
        ),
        (
            json!({ "limits": { "vm": { "gpus": 1 } } }),
            (&making, &making),
        ),
        (
            json!({ "limits": { "perNode": { "gpus": 9 } } }),
            (&making, &making),
        ),
        (
            json!({ "limits": { "agent": { "parts": [] } } }),
            (&using, &using),
        ),
        (json!({ "access": { "hours": [9, 17] } }), (&using, &using)),
        (json!({ "projectLimits": 7 }), (&using, &using)),
        (lab(json!({ "vm": { "gpus": 1 } })), (&making, &nothing)),
        (lab(json!({ "nested": [false] })), (&using, &nothing)),
        (lab(json!({ "vm": "small" })), (&using, &using)),
    ] {
        let (in_lab, in_web) = stopped("fleet", spec.clone());
        assert_eq!((&in_lab, &in_web), expected, "{spec}");
    }
    // This version knows only one object of the kind, and cannot tell what another one is for.
    let limits = json!({ "limits": { "vm": { "vcpus": 1 } }, "until": 9 });
    assert_eq!(stopped("second", limits), (using.clone(), using));

    let mut world = world();
    put(
        &mut world,
        PolicyKind::Settings,
        "fleet",
        &lab(json!({ "vm": { "gpus": 1 } })),
    );
    let root = root_on(1);
    let request = |target| AccessRequest {
        op: "vm.create",
        privilege: P::VmCreate,
        guest: GuestExposure::Granted,
        principal: &root,
        target,
        uses: &[],
        demand: None,
        grant: None,
        manager: None,
    };
    let target = Target::new_vm(name("lab"), node(1));
    let refused = authorize(&world.cx(), &request(&target)).unwrap_err();
    assert_eq!(refused.code, DenyCode::NeedsUpdate);
    assert_eq!(
        refused.detail,
        "this node cannot enforce projectLimits.lab.vm.gpus of the settings of the fleet; update \
         berth on it"
    );
    let target = Target::new_vm(name("default"), node(1));
    authorize(&world.cx(), &request(&target)).unwrap();
}

#[test]
fn whoever_does_not_know_everything_gives_nothing_away() {
    let mut world = world();
    let role = json!({ "privileges": ["vm.migrate"] });
    put(&mut world, PolicyKind::Role, "hands", &role);
    let more = PolicySpec::Project(Default::default());
    let change = PolicyChange::Put {
        object: Box::new(PolicyObject::new(name("web"), Labels::default(), None, &more).unwrap()),
        projects: [].into(),
        approval: crate::Approval::NotNeeded,
    };
    let refused = check_policy_change(&world.cx(), &on_device("alice"), &change).unwrap_err();
    assert_eq!(refused.code, DenyCode::NeedsUpdate);

    let delete = PolicyChange::Delete {
        kind: PolicyKind::Role,
        name: name("hands"),
    };
    check_policy_change(&world.cx(), &on_device("alice"), &delete).unwrap();
    world.policy.delete(PolicyKind::Role, &name("hands"));
    check_policy_change(&world.cx(), &on_device("alice"), &change).unwrap();
}

#[test]
fn what_was_unknown_goes_with_its_object() {
    let mut world = world();
    let entry = json!({ "path": "/projects/lab", "role": "viewer", "subject": { "robot": "r2" } });
    put(&mut world, PolicyKind::Acl, "robots", &entry);
    let known = json!({ "path": "/", "role": "viewer", "subject": { "user": "carol" }, "from": 9 });
    put(&mut world, PolicyKind::Acl, "carol", &known);
    assert!(world.policy.contains(PolicyKind::Acl, &name("robots")));
    assert!(!world.policy.acl.contains_key(&name("robots")));

    world.policy.delete(PolicyKind::User, &name("carol"));
    let left: Vec<_> = world
        .policy
        .unknown()
        .map(|(_, name, _)| name.as_str())
        .collect();
    assert_eq!(left, ["robots"]);
    world
        .policy
        .check_delete(PolicyKind::Acl, &name("robots"))
        .unwrap();
    world.policy.delete(PolicyKind::Acl, &name("robots"));
    assert_eq!(world.policy.unknown().count(), 0);
    assert!(matches!(
        world.policy.check_delete(PolicyKind::Acl, &name("robots")),
        Err(PolicyError::Unknown { .. })
    ));
}

#[test]
fn a_key_is_still_revoked_when_something_about_it_is_unknown() {
    let mut world = world();
    let bob = world.policy.devices[&name("bob")].spec.clone();
    let mut spec = serde_json::to_value(bob).unwrap();
    spec["hours"] = json!([9, 17]);
    put(&mut world, PolicyKind::Device, "bob", &spec);
    assert!(effective_on(&world.cx(), &on_device("bob"), &a_vm()).is_empty());
    world.policy.delete(PolicyKind::Device, &name("bob"));
    assert!(world.policy.devices[&name("bob")].revoked);
    assert!(world.policy.gives_nothing(PolicyKind::Device, &name("bob")));
}

/// `demand` and `grant` are what a guest would get, had its grant not changed.
#[test]
fn a_grant_with_an_unknown_ceiling_creates_nothing() {
    let mut world = world();
    let agents = grant(creator(user("alice")));
    let whole = PolicyObject::new(name("agents"), Labels::default(), None, &agents).unwrap();
    let who = Principal::Workload(guest(&[(1, 1)]));
    let (target, demand) = (Target::new_vm(name("lab"), node(1)), demand());
    let ask = |world: &World| {
        let request = AccessRequest {
            op: "vm.create",
            privilege: Privilege::VmCreate,
            guest: GuestExposure::Granted,
            principal: &who,
            target: &target,
            uses: &[],
            demand: Some(&demand),
            grant: None,
            manager: None,
        };
        authorize(&world.cx(), &request).unwrap_err().code
    };
    // Only the uses are missing.
    assert!(matches!(ask(&world), DenyCode::UseDenied { .. }));
    let mut spec: Value = serde_json::from_slice(&whole.spec_json).unwrap();
    spec["ceilings"]["maxGpus"] = json!(0);
    let newer = PolicyObject {
        spec_json: spec.to_string().into_bytes(),
        ..whole
    };
    let id = world.next_id();
    world.policy.put_read(&newer, newer.read(), id, NOW);
    assert_eq!(ask(&world), DenyCode::NoGrant);
}
