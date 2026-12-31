//! A service does only what its permit is for, whatever the pipeline hands it.

use std::collections::BTreeSet;

use http::StatusCode;
use roost_api::{Asked, OPS, OpSpec, RevokeQuery, Rule, Verdict, Vm, ops};
use roost_auth::{
    AccessRequest, BuiltinRole, GroupSpec, GuestExposure, Permit, PolicyKind, PolicySpec,
    Principal, Privilege, RoleSpec, Signer as _, Subject, Target, Use, authorize,
};
use roost_service::{
    FleetService as _, ImportImage, PowerVerb, StreamRequest, WriteOptions, testing::key,
};
use roost_types::{ImageFormat, Labels, Sha256, VmRef};
use serde_json::json;

use crate::{
    json,
    world::{Caller, World, acl, name, request, user},
};

/// As if root had asked for the operation, which root may do to everything.
pub fn permit(world: &World, op: &'static OpSpec, target: &Target) -> Permit {
    permit_also(world, op, target, &[])
}

pub fn permit_also(
    world: &World,
    op: &'static OpSpec,
    target: &Target,
    uses: &[Use<'_>],
) -> Permit {
    let roster = world.fleet.roster();
    let context = roster.auth(world.me(), world.deps.clock.now());
    let request = AccessRequest {
        op: op.id,
        privilege: op.privilege.unwrap(),
        principal: &Principal::LocalAdmin {
            node: world.me(),
            uid: 0,
            manifest: None,
        },
        target,
        guest: GuestExposure::Never,
        uses,
        demand: None,
        grant: None,
        manager: None,
    };
    authorize(&context, &request).unwrap()
}

macro_rules! refuses {
    ($permit:ident: $($call:expr),* $(,)?) => {
        $(match $call.await {
            Ok(_) => panic!("{} takes any permit", stringify!($call)),
            Err(problem) => {
                let expected = format!("the permit is for {}", $permit.op());
                assert!(problem.detail.contains(&expected), "{}: {problem:?}", stringify!($call));
            }
        })*
    };
}

fn unchanged(before: &Vm, after: &Vm) {
    assert_eq!(before.metadata, after.metadata);
    assert_eq!(before.spec, after.spec);
    assert_eq!(before.status.phase, after.status.phase);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_service_takes_the_permit_of_another_operation() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let late = &world.deps.late;
    let options = WriteOptions::default;

    let vms = late.vms().unwrap();
    let lab = name("lab");
    let target = vms.target(&VmRef::Name(name("web")), &lab).await.unwrap();
    // Whoever may look at a VM may do nothing else with it.
    let get = &permit(&world, ops::VM_GET.spec, &target);
    refuses!(get:
        vms.put(get, json(json!({ "spec": {} })), options()),
        vms.patch(get, Default::default(), options()),
        vms.delete(get, Default::default()),
        vms.power(get, PowerVerb::Stop, Default::default()),
        vms.unlock(get),
        vms.clone_vm(get, json(json!({ "name": "copy" })), "1"),
        vms.stream(get, StreamRequest::Connect { port: 22 }),
        vms.operation(get),
    );
    let delete = &permit(&world, ops::VM_DELETE.spec, &target);
    refuses!(delete: vms.get(delete), vms.power(delete, PowerVerb::Start, Default::default()));
    unchanged(&web, &world.idle(&web).await);

    let access = late.access().unwrap();
    let before = world.fleet.roster().head();
    let project = PolicySpec::Project(Default::default());
    let get = &permit(&world, ops::PROJECT_GET.spec, &Target::project(lab.clone()));
    let its_id = world.fleet.unique(PolicyKind::Project, "lab");
    let ask = json(json!({ "project": its_id, "createdAt": 0, "askedAt": 0, "step": "close" }));
    refuses!(get:
        access.put(get, Labels::default(), project, None, options()),
        access.delete(get, options()),
        access.revoke_key(get, RevokeQuery::default()),
        access.audit_list(get, Default::default()),
        access.answer_project(get, ask),
    );
    let delete = &permit(&world, ops::PROJECT_DELETE.spec, &Target::project(lab));
    refuses!(delete: access.get(delete));
    assert_eq!(world.fleet.roster().head(), before);

    let (storage, placement) = (late.storage().unwrap(), late.placement().unwrap());
    let digest = Sha256::new([0; 32]);
    let import = ImportImage {
        sha256: digest,
        format: ImageFormat::Raw,
        arch: None,
        storage: name("default"),
    };
    let image = json(json!({ "spec": { "sha256": "0".repeat(64), "format": "raw" } }));
    let volume = json(json!({ "spec": { "size": 1 } }));
    let plan = json(json!({ "project": "lab", "spec": {} }));
    refuses!(get:
        storage.image(get),
        storage.put_image(get, image, options()),
        storage.import_image(get, import, Box::pin(tokio::io::empty()), options()),
        storage.delete_image(get, options()),
        storage.open_content(get, &digest, None),
        storage.volume(get),
        storage.put_volume(get, volume, options()),
        storage.delete_volume(get, options()),
        storage.pool(get),
        storage.put_pool(get, json(json!({ "spec": {} })), options()),
        storage.delete_pool(get, options()),
        placement.plan(get, plan, None),
    );
}

/// No permit has a right that is asked for outside of it, so whoever asks has to refuse those who have
/// all others.
#[tokio::test(flavor = "multi_thread")]
async fn each_owner_of_a_check_refuses_whoever_lacks_only_that_right() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let role = |lacks: Option<Privilege>| {
        let all = BuiltinRole::Admin.privileges().into_iter();
        PolicySpec::Role(RoleSpec {
            description: String::new(),
            privileges: all.filter(|held| Some(*held) != lacks).collect(),
        })
    };
    let (mut asked, mut elsewhere) = (Vec::new(), BTreeSet::new());
    for op in OPS.iter() {
        for rule in op.rules {
            let Rule::Outside(Asked::Right(right, _)) = rule else {
                continue;
            };
            let spec = match op.id {
                "grant.put" => json!({ "project": "lab", "bind": [web.metadata.id] }),
                other => {
                    elsewhere.insert((other, right.key()));
                    continue;
                }
            };
            world.fleet.put("nearly", &role(Some(*right)));
            world
                .fleet
                .put("oscar-nearly", &acl("/", user("oscar"), "nearly"));
            let ask = async || {
                let path = op.path.replace("{name}", "agents");
                let request = request(op.method.key(), &path, &json!({ "spec": spec }));
                world.ask(Caller::ForeignOperator, op, request).await
            };
            let refused = ask().await;
            assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
            // `Refused` is what a service says about a request that had its permit.
            let log = world.audit().await;
            let verdicts = (log.iter().filter(|record| record.op == op.id))
                .filter(|record| !record.is_allowed())
                .map(|record| &record.verdict);
            let verdicts: Vec<_> = verdicts.collect();
            let [Verdict::Refused { reason }] = verdicts[..] else {
                panic!("{op:?}: {verdicts:?}");
            };
            assert!(reason.contains(right.key()), "{op:?}: {reason}");

            world.fleet.put("nearly", &role(None));
            let allowed = ask().await;
            assert!(allowed.status.is_success(), "{op:?}: {}", allowed.body);
            asked.push(op.id);
        }
    }
    assert_eq!(asked, ["grant.put"]);
    // Each of these takes a request of its own, and has a test that refuses it.
    let expected = [
        // `whoever_cannot_read_the_policy_asks_only_about_themselves`
        ("access.effective", "access.read"),
        // `a_digest_alone_gives_nobody_an_image` in `roost-storage`
        ("image.put", "image.use"),
        // `private_addresses_are_for_who_configures_storage` in `roost-storage`
        ("image.put", "storage.modify"),
        // `whoever_sees_a_project_sees_what_counts_there_and_why`
        ("settings.show", "node.read"),
        // `the_vm_that_a_manager_has_is_shown_only_to_whoever_may_read_it`
        ("vm.create", "vm.read"),
        // `whoever_restores_over_a_vm_has_rights_on_both`
        ("vm.restore", "backup.restore"),
    ];
    assert_eq!(elsewhere, expected.into());
}

/// Oscar may do everything but `vm.exec`. What a change gives depends on all that is there, so its rule
/// names no right, and only the service can tell that each of these gives somebody that one.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_gives_a_right_that_they_lack_in_any_write_that_can() {
    let world = World::new().await;
    let mut privileges = BuiltinRole::Admin.privileges();
    privileges.remove(&Privilege::VmExec);
    let nearly = RoleSpec {
        privileges,
        ..RoleSpec::default()
    };
    world.fleet.put("nearly", &PolicySpec::Role(nearly));
    let crew = PolicySpec::Group(GroupSpec::default());
    world.fleet.put("crew", &crew);
    for (entry, path, subject, role) in [
        ("oscar-nearly", "/", user("oscar"), "nearly"),
        ("crew", "/", Subject::Group(name("crew")), "admin"),
    ] {
        world.fleet.put(entry, &acl(path, subject, role));
    }
    let gives = [
        (
            "acl.put",
            json!({ "path": "/", "subject": { "user": "vera" }, "role": "admin" }),
        ),
        (
            "device.put",
            json!({ "user": "alice", "publicKey": key(51).public() }),
        ),
        (
            "grant.put",
            json!({ "project": "lab", "privileges": ["vm.exec"] }),
        ),
        ("group.put", json!({ "members": ["vera"] })),
        ("role.put", json!({ "privileges": ["vm.exec"] })),
        (
            "token.put",
            json!({
                "owner": "alice",
                "publicKey": key(50).public(),
                "roles": [{ "path": "/", "role": "admin" }],
            }),
        ),
        ("user.put", json!({ "localUids": { "home": 1001 } })),
    ];
    let of_handouts = |op: &&&OpSpec| op.rules.contains(&Rule::Outside(Asked::Handout));
    let mut others: BTreeSet<_> = OPS.iter().filter(of_handouts).map(|op| op.id).collect();
    for (id, spec) in gives {
        assert!(others.remove(id), "{id} has no rule about what it gives");
        let op = OPS.iter().find(|op| op.id == id).unwrap();
        let path = op.path.replace("{name}", "crew");
        let request = request(op.method.key(), &path, &json!({ "spec": spec }));
        let answer = world.ask(Caller::ForeignOperator, op, request).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
        let log = world.audit().await;
        let last = log.iter().rfind(|record| record.op == id).unwrap();
        let Verdict::Refused { reason } = &last.verdict else {
            panic!("{id}: {:?}", last.verdict);
        };
        assert!(reason.contains("vm.exec"), "{id}: {reason}");
    }
    // The service asks the same about these, but only `node.put` can give anybody anything, and the
    // fleet here has no real nodes.
    let expected = [
        "acl.delete",
        "device.delete",
        "fleet.settings.put",
        "grant.delete",
        "group.delete",
        "key.revoke",
        "node.put",
        "project.delete",
        "project.put",
        "role.delete",
        "token.delete",
        "user.delete",
    ];
    assert_eq!(others, expected.into());
}
