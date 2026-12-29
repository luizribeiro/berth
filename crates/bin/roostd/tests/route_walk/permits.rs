//! A service does only what its permit is for, whatever the pipeline hands it.

use http::StatusCode;
use roost_api::{OPS, OpSpec, Owner, RevokeQuery, Rule, Verdict, Vm, ops};
use roost_auth::{
    AccessRequest, BuiltinRole, GuestExposure, Permit, PolicyKind, PolicySpec, Principal,
    Privilege, RoleSpec, Target, Use, authorize,
};
use roost_service::{FleetService as _, ImportImage, PowerVerb, StreamRequest, WriteOptions};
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
        placement.plan(get, plan),
    );
}

/// No permit has a right that is checked in a service, so its owner has to refuse whoever has all others.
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
    let mut asked = Vec::new();
    for op in OPS {
        for rule in op.rules {
            let Rule::InService(right, owner) = rule else {
                continue;
            };
            world.fleet.put("nearly", &role(Some(*right)));
            world
                .fleet
                .put("oscar-nearly", &acl("/", user("oscar"), "nearly"));
            let ask = async || {
                let request = match owner {
                    Owner::Handout => {
                        let grant = json!({ "project": "lab", "bind": [web.metadata.id] });
                        let path = op.path.replace("{name}", "agents");
                        request(op.method.key(), &path, &json!({ "spec": grant }))
                    }
                };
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
}
