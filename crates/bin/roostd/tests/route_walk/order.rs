//! Whoever lacks several rights hears of the first one, and the audit log has its position. So the
//! order in which an operation asks for them is part of what it answers.

use std::sync::Arc;

use bytes::Bytes;
use http::{Request, StatusCode, header::IF_MATCH};
use roost_api::{AuditRecord, OpSpec, ProblemCode, Verdict, Vm, VmCreated, openapi, ops};
use roost_auth::{
    AclSpec, BuiltinRole, DenyCode, PolicySpec, Principal, Privilege, RequestTarget, RoleSpec,
};
use roost_fleet_core::RosterOp;
use roost_service::{FleetService as _, NodeConfig};
use roost_spec::VmPhase;
use roost_types::{Labels, UnixMillis, VmId};
use serde_json::{Value, json};

use crate::{
    fakes::Pictures,
    world::{Answer, BACKUP, Caller, World, acl, code, name, present, request, root, user},
};

/// Has no rights in the project `lab` but those that a test gives him.
const OSCAR: Caller = Caller::ForeignOperator;

/// Gives `privilege` on exactly the object that has this path, or on everything in a project.
fn give(world: &World, privilege: &str, path: &str) {
    let right = format!("right-{}", world.fleet.roster().policy().acl.len());
    let role: RoleSpec = serde_json::from_value(json!({ "privileges": [privilege] })).unwrap();
    world.fleet.put(&right, &PolicySpec::Role(role));
    let entry = AclSpec {
        path: path.parse().unwrap(),
        subject: user("oscar"),
        role: name(&right),
        // What a project will have has no path of its own.
        propagate: path.starts_with("/projects/"),
    };
    world.fleet.put(&right, &PolicySpec::Acl(entry));
}

/// The position of the right that was missing, and which one it was on what. The log counts refusals
/// with the same position on the same object as one, which this does not find a second time.
async fn missing(world: &World, op: &OpSpec, answer: &Answer) -> Option<(usize, String, String)> {
    if answer.status != StatusCode::FORBIDDEN {
        return None;
    }
    let log = world.audit().await;
    let of_this =
        |record: &&AuditRecord| answer.body["requestId"] == record.request_id && record.op == op.id;
    let positions = log
        .iter()
        .filter(of_this)
        .map(|record| match record.verdict {
            Verdict::Deny {
                code: DenyCode::UseDenied { index },
            } => index,
            _ => panic!("{record:?}: {}", answer.body),
        });
    // Whoever may not read a VM is refused at 0 already when somebody looks for it.
    let index = positions.max().unwrap();
    let detail = answer.body["detail"].as_str().unwrap();
    let what = detail.strip_suffix(" is not allowed").unwrap();
    let (privilege, path) = what.split_once(" on ").unwrap();
    Some((index, privilege.to_owned(), path.to_owned()))
}

/// Asks again and again, each time with the right that was missing before, until nothing is. Returns
/// all of them. A position that is not there is that of a right which an earlier one includes.
async fn all_missing(
    world: &World,
    op: &OpSpec,
    ask: impl Fn() -> Request<Bytes>,
) -> (Vec<String>, Answer) {
    let mut all = Vec::new();
    loop {
        let answer = world.ask(OSCAR, op, ask()).await;
        let Some((index, privilege, path)) = missing(world, op, &answer).await else {
            let log = world.audit().await;
            let last = log.iter().rfind(|record| record.op == op.id);
            let is_allowed = last.is_some_and(|last| last.is_allowed());
            assert!(is_allowed, "{all:?} {last:?}: {}", answer.body);
            return (all, answer);
        };
        give(world, &privilege, &path);
        let right = format!("{index} {privilege} {path}");
        assert!(!all.contains(&right), "{right} is missing twice");
        all.push(right);
    }
}

/// The VM that the backup is of.
fn former() -> String {
    format!("/vms/{}", VmId::new(UnixMillis(5), [5; 10]))
}

/// The path and the body of a request for a new VM in `project` from the backup. A proof names the
/// node by its id.
fn restore(world: &World, vm: &Vm, project: &str) -> (String, Value) {
    let call = world.call(ops::BACKUP_RESTORE.spec, vm);
    let node = format!("/nodes/{}/", world.me());
    let path = call.uri().to_string().replace("/nodes/home/", &node);
    let mut body: Value = serde_json::from_slice(call.body()).unwrap();
    body["project"] = json!(project);
    (path, body)
}

/// These rights, where `VM` is the path of one.
fn on(path: &str, rights: &[&str]) -> Vec<String> {
    let right = |right: &&str| right.replace("VM", path);
    rights.iter().map(right).collect()
}

async fn as_root(world: &World, method: &str, path: &str, body: &Value) -> Answer {
    let answer = world.send(root(), request(method, path, body)).await;
    assert!(answer.status.is_success(), "{path}: {}", answer.body);
    answer
}

pub async fn new_pool(world: &World, called: &str) {
    let path = format!("/v1/storage-pools/{called}");
    let pool = json!({ "spec": { "path": null } });
    as_root(world, "PUT", &path, &pool).await;
}

pub async fn new_volume(world: &World, called: &str) {
    let path = format!("/v1/volumes/{called}?project=lab");
    as_root(world, "PUT", &path, &json!({ "spec": { "size": 1 } })).await;
}

/// It has the digest [`EMPTY`].
pub async fn new_image(world: &World, called: &str) {
    let import = format!("/v1/images/{called}/content?format=raw&sha256={EMPTY}");
    let import = request("POST", &import, &Value::Null).map(|_| Bytes::from(vec![0; 1 << 20]));
    let imported = world.send(root(), import).await;
    assert_eq!(imported.status, StatusCode::CREATED, "{}", imported.body);
}

/// The VM `web` in the project `lab`, which nobody protects.
async fn web(world: &World, mut create: Value) -> Vm {
    create["name"] = json!("web");
    create["project"] = json!("lab");
    create["spec"]["protected"] = json!(false);
    as_root(world, "POST", "/v1/vms", &create).await;
    let vm = world.vm_named("web").await;
    world.idle(&vm).await
}

/// `web` has disks in these pools and in no other one.
async fn web_in(world: &World, pools: &[&str]) -> String {
    for pool in pools.iter().filter(|pool| **pool != "default") {
        new_pool(world, pool).await;
    }
    let disk = |pool: &&str| {
        let disk = json!({ "source": "blank", "size": 1, "storage": pool });
        ((*pool).to_owned(), disk)
    };
    let disks: serde_json::Map<_, _> = pools.iter().map(disk).collect();
    let spec = json!({ "disks": disks, "nics": {} });
    let web = web(world, json!({ "spec": spec })).await;
    format!("/vms/{}", web.metadata.id)
}

/// The digest of a MiB of zeros.
pub const EMPTY: &str = "30e14955ebf1352266dc2ff8067e68104607e750abb9d3b36582b8af909fcb58";

fn image(digit: &str) -> String {
    format!("sha256:{}", digit.repeat(64))
}

/// The spec of a VM that takes something of every kind, in the project `lab`.
fn takes_everything() -> Value {
    json!({
        "persistent": true,
        "memory": { "mib": 128 },
        "cpu": { "nested": true },
        "disks": {
            "a": { "source": { "image": image("1") }, "size": 1, "storage": "slow" },
            "b": { "source": { "volume": "data" } },
            "c": { "source": { "image": image("2") }, "size": 1 },
            "d": { "source": { "image": "debian" }, "size": 1 },
            "e": { "source": { "volume": "more" } },
            "f": { "source": { "image": "alpine" }, "size": 1 },
            "g": { "source": "blank", "size": 1, "storage": "fast" },
        },
        "nics": { "lan": { "forwards": {
            "web": { "guestPort": 80, "hostAddress": "0.0.0.0" },
        } } },
        "placement": { "target": { "node": "home" } },
    })
}

const FOR_EVERYTHING: [&str; 13] = [
    "0 image.use /images",
    "1 volume.use /volumes/data",
    // The image of the third disk needs the same right as that of the first.
    "3 volume.use /volumes/more",
    "4 image.use /images/alpine",
    "5 image.use /images/debian",
    "6 storage.use /storage/default",
    "7 storage.use /storage/fast",
    "8 storage.use /storage/slow",
    "9 network.use /projects/lab",
    "10 network.expose /projects/lab",
    "11 vm.nest /projects/lab",
    "12 vm.persist /projects/lab",
    "13 node.target /nodes/home",
];

#[tokio::test(flavor = "multi_thread")]
async fn a_new_vm_needs_its_disks_first_and_its_node_last() {
    let world = World::new().await;
    let digest = "3".repeat(64);
    let body = json!({
        "id": VmId::new(world.deps.clock.now(), [1; 10]), "name": "web", "project": "lab",
        "spec": takes_everything(), "pins": { "debian": digest, "alpine": digest },
    });
    give(&world, "vm.create", "/projects/lab");
    let ask = || request("POST", "/v1/vms", &body);
    let (needed, _) = all_missing(&world, ops::VM_CREATE.spec, ask).await;
    assert_eq!(needed, FOR_EVERYTHING);
}

/// Otherwise it would show what somebody may not use.
#[tokio::test(flavor = "multi_thread")]
async fn a_plan_needs_all_that_the_new_vm_does() {
    let world = World::new().await;
    let body = json!({ "project": "lab", "spec": takes_everything() });
    give(&world, "vm.create", "/projects/lab");
    let ask = || request("POST", "/v1/placement/plan", &body);
    let (needed, _) = all_missing(&world, ops::PLACEMENT_PLAN.spec, ask).await;
    assert_eq!(needed, FOR_EVERYTHING);
}

/// Nobody on a local socket says where the VM may run, so the plan for it decides first.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_vm_of_a_caller_without_a_key_is_refused_with_its_plan() {
    let world = World::new().await;
    let make = |world: &World, privilege: &str, path: &str| {
        let role: RoleSpec = serde_json::from_value(json!({ "privileges": [privilege] })).unwrap();
        let called = privilege.replace('.', "-");
        world.fleet.put(&called, &PolicySpec::Role(role));
        world.fleet.put(&called, &acl(path, user("vera"), &called));
    };
    make(&world, "vm.create", "/projects/lab");
    let body = json!({ "name": "web", "project": "lab", "spec": {
        "persistent": true, "disks": { "root": { "source": "blank", "size": 1 } },
    } });
    let decided = async || {
        let create = request("POST", "/v1/vms", &body);
        let answer = world.ask(Caller::LocalViewer, ops::VM_CREATE.spec, create);
        let answer = answer.await;
        let log = world.audit().await;
        let of_vera = log.into_iter().filter(|record| {
            matches!(&record.principal, Some(Principal::User { user, .. }) if *user == name("vera"))
        });
        let all = of_vera.map(|record| (record.op, record.verdict));
        (answer, all.collect::<Vec<_>>())
    };
    let refused = |index| Verdict::Deny {
        code: DenyCode::UseDenied { index },
    };
    let (answer, log) = decided().await;
    let detail = "storage.use on /storage/default is not allowed";
    assert_eq!(answer.body["detail"], detail, "{}", answer.body);
    assert_eq!(log, [("placement.plan".to_owned(), refused(0))]);

    make(&world, "storage.use", "/storage/default");
    let (answer, log) = decided().await;
    let detail = "network.use on /projects/lab is not allowed";
    assert_eq!(answer.body["detail"], detail, "{}", answer.body);
    assert_eq!(log[1..], [("placement.plan".to_owned(), refused(1))]);

    make(&world, "network.use", "/projects/lab");
    let (answer, log) = decided().await;
    let detail = "vm.persist on /projects/lab is not allowed";
    assert_eq!(answer.body["detail"], detail, "{}", answer.body);
    assert_eq!(log[2..], [("placement.plan".to_owned(), refused(2))]);

    make(&world, "vm.persist", "/projects/lab");
    let (answer, log) = decided().await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{}", answer.body);
    let ops: Vec<_> = log[3..].iter().map(|(op, _)| &**op).collect();
    assert_eq!(ops, ["placement.plan", "vm.create"]);
}

/// A change that adds something of every kind to a VM.
fn everything() -> Value {
    json!({
        "cpu": { "nested": true },
        "disks": {
            "a": { "source": { "image": image("1") }, "size": 1, "storage": "slow" },
            "b": { "source": { "volume": "data" } },
            "c": { "source": { "image": image("2") }, "size": 1 },
            "d": { "source": { "image": "debian" }, "size": 1 },
            "e": { "source": { "volume": "more" } },
            "g": { "source": "blank", "size": 1, "storage": "fast" },
        },
        "nics": { "lan": { "reach": "all" } },
        "cloudInit": { "user": "oscar" },
        "persistent": false,
        "deleteAfterSeconds": 90_000,
        "placement": { "target": { "node": "home" } },
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_needs_what_it_adds_and_then_rights_on_the_vm() {
    for op in [ops::VM_PUT.spec, ops::VM_PATCH.spec] {
        let world = World::new().await;
        let web = web(&world, json!({ "spec": { "nics": {} } })).await;
        let path = format!("/vms/{}", web.metadata.id);
        let mut spec = json!({});
        if op.id == "vm.put" {
            spec = serde_json::to_value(&web.spec).unwrap();
        }
        for (field, value) in everything().as_object().unwrap() {
            spec[field] = value.clone();
        }
        let ask = || {
            let body = json!({ "spec": spec });
            request(op.method.key(), &format!("/v1{path}"), &body)
        };
        give(&world, "vm.configure", &path);
        give(&world, "vm.read", &path);
        let (needed, _) = all_missing(&world, op, ask).await;
        let expected = on(
            &path,
            &[
                "0 image.use /images",
                "1 volume.use /volumes/data",
                "3 volume.use /volumes/more",
                "4 image.use /images/debian",
                "5 storage.use /storage/default",
                "6 storage.use /storage/fast",
                "7 storage.use /storage/slow",
                "8 network.use /projects/lab",
                "9 network.expose /projects/lab",
                "10 node.target /nodes/home",
                "11 vm.credentials VM",
                "12 vm.nest VM",
                // The right to expose the network of the project includes that for the VM.
                "14 vm.delete VM",
            ],
        );
        assert_eq!(needed, expected, "{}", op.id);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_that_keeps_a_vm_needs_that_right_after_nesting() {
    for op in [ops::VM_PUT.spec, ops::VM_PATCH.spec] {
        let world = World::new().await;
        let job = json!({ "spec": { "nics": {}, "deleteAfterSeconds": 90_000 } });
        let web = web(&world, job).await;
        let path = format!("/vms/{}", web.metadata.id);
        let mut spec = json!({
            "cpu": { "nested": true }, "nics": { "lan": { "reach": "all" } },
            "persistent": true, "ttlSeconds": 3600,
        });
        if op.id == "vm.patch" {
            spec["deleteAfterSeconds"] = Value::Null;
        }
        give(&world, "vm.configure", &path);
        give(&world, "vm.read", &path);
        let ask = || {
            let body = json!({ "spec": spec });
            request(op.method.key(), &format!("/v1{path}"), &body)
        };
        let (needed, _) = all_missing(&world, op, ask).await;
        let expected = [
            "0 network.use /projects/lab",
            "1 network.expose /projects/lab",
            "2 vm.nest VM",
            "3 vm.persist VM",
            "5 vm.power VM",
        ];
        assert_eq!(needed, on(&path, &expected), "{}", op.id);
    }
}

/// Whoever changes a VM gets it back, so they need the right to read it, which comes last.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_that_shows_the_vm_needs_the_right_to_read_it_last() {
    for op in [ops::VM_PUT.spec, ops::VM_PATCH.spec] {
        let world = World::new().await;
        let path = web_in(&world, &["default"]).await;
        let mut privileges = BuiltinRole::Admin.privileges();
        privileges.remove(&Privilege::VmRead);
        let blind = RoleSpec {
            privileges,
            ..RoleSpec::default()
        };
        world.fleet.put("blind", &PolicySpec::Role(blind));
        world.fleet.put("blind", &acl("/", user("oscar"), "blind"));
        let ask = async || {
            let body = json!({ "spec": everything() });
            let change = request(op.method.key(), &format!("/v1{path}"), &body);
            let answer = world.ask(OSCAR, op, change).await;
            missing(&world, op, &answer).await
        };
        let unread = |index| Some((index, "vm.read".to_owned(), path.clone()));
        // Before anybody looks at what the change needs, it is the only right in question.
        assert_eq!(ask().await, unread(0), "{}", op.id);

        world
            .fleet
            .put("sight", &acl(&path, user("oscar"), "viewer"));
        let fleet = world.fleet.clone();
        *world.meanwhile.lock().unwrap() = Some(Box::pin(async move {
            let elsewhere = acl("/projects/yard", user("oscar"), "viewer");
            fleet.put("sight", &elsewhere);
        }));
        assert_eq!(ask().await, unread(15), "{}", op.id);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_switch_of_the_backend_needs_the_power_first() {
    let world = World::new().await;
    let path = web_in(&world, &["default"]).await;
    give(&world, "vm.configure", &path);
    give(&world, "vm.read", &path);
    let ask = || {
        let body = json!({ "switchBackend": { "to": "vz" } });
        request("PATCH", &format!("/v1{path}?dryRun=true"), &body)
    };
    let (needed, _) = all_missing(&world, ops::VM_PATCH.spec, ask).await;
    let expected = on(&path, &["0 vm.power VM", "1 vm.credentials VM"]);
    assert_eq!(needed, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn another_name_needs_the_right_to_create_it_and_then_to_see_the_vm() {
    let world = World::new().await;
    let path = web_in(&world, &["default"]).await;
    give(&world, "vm.configure", &path);
    let ask = || {
        let rename = json!({ "name": "db" });
        request("POST", &format!("/v1{path}/rename"), &rename)
    };
    let (needed, renamed) = all_missing(&world, ops::VM_RENAME.spec, ask).await;
    let expected = on(&path, &["0 vm.create /projects/lab", "1 vm.read VM"]);
    assert_eq!(needed, expected);
    assert_eq!(renamed.status, StatusCode::OK, "{}", renamed.body);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(target_os = "linux")]
async fn a_copy_needs_what_it_takes_and_then_rights_on_the_original() {
    let world = World::new().await;
    new_pool(&world, "fast").await;
    new_pool(&world, "slow").await;
    new_volume(&world, "data").await;
    new_image(&world, "debian").await;
    let create = json!({
        "pins": { "debian": EMPTY },
        "spec": {
            "persistent": true,
            "cpu": { "nested": true },
            "disks": {
                "a": { "source": { "volume": "data" } },
                "b": { "source": "blank", "size": 1, "storage": "slow" },
                "c": { "source": { "image": "debian" }, "storage": "fast" },
                "d": { "source": { "image": format!("sha256:{EMPTY}") }, "storage": "fast" },
            },
            "nics": { "lan": { "reach": "all" } },
            "placement": { "target": { "node": "home" } },
        },
    });
    let web = web(&world, create).await;
    let path = format!("/vms/{}", web.metadata.id);
    let stop = format!("/v1{path}/stop?force=true");
    as_root(&world, "POST", &stop, &Value::Null).await;
    world.idle(&web).await;
    let clone = json!({ "name": "copy" });
    let ask = || request("POST", &format!("/v1{path}/clone"), &clone);
    give(&world, "vm.read", &path);
    let (needed, copied) = all_missing(&world, ops::VM_CLONE.spec, ask).await;
    let expected = on(
        &path,
        &[
            "0 storage.use /storage/fast",
            "1 storage.use /storage/slow",
            "2 network.use /projects/lab",
            "3 network.expose /projects/lab",
            "4 vm.nest /projects/lab",
            "5 vm.persist /projects/lab",
            "6 vm.configure VM",
            "7 vm.credentials VM",
            "8 vm.create /projects/lab",
        ],
    );
    assert_eq!(needed, expected);
    // The volume becomes a blank disk in `default`.
    assert_eq!(copied.status, StatusCode::ACCEPTED, "{}", copied.body);
    let copy = world.idle(&world.vm_named("copy").await).await;
    let disk = serde_json::to_value(&copy.spec.disks[&name("a")]).unwrap();
    assert_eq!(disk["source"], "blank");
    assert_eq!(disk["storage"], "default");
}

/// The disks of a backup say `blank`, so nothing that they were made of can be asked for, and a VM
/// from a backup runs on the node that has it.
#[tokio::test(flavor = "multi_thread")]
async fn a_vm_from_a_backup_needs_what_a_copy_does_and_can_name_nothing_else() {
    let world = World::new().await;
    let web = web(&world, json!({ "spec": { "nics": {} } })).await;
    let op = ops::BACKUP_RESTORE.spec;
    let (restore, mut body) = restore(&world, &web, "lab");
    body["spec"] = json!({
        "persistent": true,
        "cpu": { "nested": true },
        "disks": {
            "a": { "source": "blank", "size": 1, "storage": "fast" },
            "b": { "source": "blank", "size": 1 },
        },
        "nics": { "lan": { "forwards": {
            "web": { "guestPort": 80, "hostAddress": "0.0.0.0" },
        } } },
    });
    let path = former();
    give(&world, "backup.restore", &path);
    let ask = || request("POST", &restore, &body);
    let (needed, _) = all_missing(&world, op, ask).await;
    let expected = on(
        &path,
        &[
            "0 storage.use /storage/default",
            "1 storage.use /storage/fast",
            "2 network.use /projects/lab",
            "3 network.expose /projects/lab",
            "4 vm.nest /projects/lab",
            "5 vm.persist /projects/lab",
            "6 vm.configure VM",
            "7 vm.credentials VM",
            "8 vm.create /projects/lab",
        ],
    );
    assert_eq!(needed, expected);

    for (field, value, wrong) in [
        (
            "disks",
            json!({ "a": { "source": { "image": "debian" }, "size": 1 } }),
            "spec.disks.a",
        ),
        (
            "disks",
            json!({ "a": { "source": { "image": image("1") }, "size": 1 } }),
            "spec.disks.a",
        ),
        (
            "disks",
            json!({ "a": { "source": { "volume": "data" } } }),
            "spec.disks.a",
        ),
        (
            "placement",
            json!({ "target": { "node": "home" } }),
            "spec.placement.target",
        ),
        (
            "placement",
            json!({ "target": { "pool": "all" } }),
            "spec.placement.target",
        ),
    ] {
        let decided = async || {
            let log = world.audit().await;
            log.iter().filter(|record| record.op == op.id).count()
        };
        let before = decided().await;
        let mut body = body.clone();
        body["spec"][field] = value;
        // He lacks `image.use`, `volume.use` and `node.target`, and an administrator does not.
        for caller in [OSCAR, Caller::Admin] {
            let answer = world
                .ask(caller, op, request("POST", &restore, &body))
                .await;
            let refused = StatusCode::UNPROCESSABLE_ENTITY;
            assert_eq!(answer.status, refused, "{}", answer.body);
            assert_eq!(answer.body["fields"][0]["path"], wrong, "{}", answer.body);
        }
        assert_eq!(decided().await, before, "{wrong}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_needs_the_power_then_the_node_and_what_the_vm_takes_there() {
    let same = [
        "0 vm.power VM",
        "1 vm.create /projects/lab",
        "2 node.target /nodes/attic",
        // The volume goes along, and is in this pool.
        "3 storage.use /storage/default",
        "4 storage.use /storage/fast",
        "5 network.use /projects/lab",
        "6 network.expose /projects/lab",
        "7 vm.nest /projects/lab",
    ];
    let other = [
        "0 vm.power VM",
        "1 vm.create /projects/lab",
        "2 node.target /nodes/attic",
        "3 vm.credentials VM",
        "4 storage.use /storage/default",
        "5 storage.use /storage/fast",
        "6 network.use /projects/lab",
        "7 network.expose /projects/lab",
        "8 vm.nest /projects/lab",
    ];
    for (how, expected) in [
        (json!({ "dryRun": true }), &same[..]),
        (json!({}), &same),
        (
            json!({ "dryRun": true, "switchBackend": { "to": "vz" } }),
            &other,
        ),
    ] {
        let world = World::new().await;
        new_pool(&world, "fast").await;
        new_volume(&world, "data").await;
        let spec = json!({
            "cpu": { "nested": true },
            "disks": {
                "a": { "source": "blank", "size": 1, "storage": "fast" },
                "b": { "source": { "volume": "data" } },
            },
            "nics": { "lan": { "reach": "all" } },
        });
        let web = web(&world, json!({ "spec": spec })).await;
        let path = format!("/vms/{}", web.metadata.id);
        let mut body = how;
        body["to"] = json!(world.attic);
        let ask = || request("POST", &format!("/v1{path}/move"), &body);
        give(&world, "vm.configure", &path);
        let (needed, _) = all_missing(&world, ops::VM_MOVE.spec, ask).await;
        assert_eq!(needed, on(&path, expected), "{body}");
    }
}

/// The disks go along with all that is on them, and the images that they began with can be gone.
#[tokio::test(flavor = "multi_thread")]
#[cfg(target_os = "linux")]
async fn a_move_needs_no_right_to_the_images_of_the_disks() {
    let world = World::new().await;
    new_image(&world, "debian").await;
    let disk = |image: &str| json!({ "source": { "image": image }, "size": 1 });
    let spec = json!({
        "disks": { "a": disk("debian"), "b": disk(&format!("sha256:{EMPTY}")) }, "nics": {},
    });
    let web = web(&world, json!({ "spec": spec, "pins": { "debian": EMPTY } })).await;
    let path = format!("/vms/{}", web.metadata.id);
    let body = json!({ "to": world.attic, "dryRun": true });
    let ask = || request("POST", &format!("/v1{path}/move"), &body);
    give(&world, "vm.configure", &path);
    let (needed, _) = all_missing(&world, ops::VM_MOVE.spec, ask).await;
    let expected = [
        "0 vm.power VM",
        "1 vm.create /projects/lab",
        "2 node.target /nodes/attic",
        "3 storage.use /storage/default",
    ];
    assert_eq!(needed, on(&path, &expected));
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_gives_a_move_up_needs_only_the_power() {
    let world = World::new().await;
    let path = web_in(&world, &["default"]).await;
    let body = json!({ "to": world.attic, "cancel": true });
    let ask = || request("POST", &format!("/v1{path}/move"), &body);
    give(&world, "vm.configure", &path);
    let (needed, _) = all_missing(&world, ops::VM_MOVE.spec, ask).await;
    assert_eq!(needed, on(&path, &["0 vm.power VM"]));
}

/// The variables of UEFI are in the default pool, wherever the disks are.
#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_needs_rights_on_the_vm_and_then_every_pool() {
    for (op, own, expected) in [
        (
            ops::VM_SNAPSHOT_CREATE.spec,
            "backup.create",
            &[
                "0 vm.credentials VM",
                "1 storage.use /storage/default",
                "2 storage.use /storage/fast",
                "3 storage.use /storage/slow",
            ][..],
        ),
        (
            ops::VM_SNAPSHOT_RESTORE.spec,
            "backup.restore",
            &[
                "0 vm.configure VM",
                "1 vm.power VM",
                "2 vm.credentials VM",
                "3 storage.use /storage/default",
                "4 storage.use /storage/fast",
                "5 storage.use /storage/slow",
            ],
        ),
        (
            ops::VM_SNAPSHOT_DELETE.spec,
            "vm.configure",
            &["0 vm.credentials VM"],
        ),
    ] {
        let world = World::new().await;
        let path = web_in(&world, &["slow", "fast"]).await;
        let web = world.vm_named("web").await;
        give(&world, own, &path);
        let (needed, _) = all_missing(&world, op, || world.call(op, &web)).await;
        assert_eq!(needed, on(&path, expected), "{}", op.id);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_is_restored_only_by_whoever_may_use_all_of_its_pools() {
    let op = ops::VM_SNAPSHOT_RESTORE.spec;
    for (may_use, needed) in [
        ("/storage/default", "4 storage.use /storage/fast"),
        ("/storage/fast", "3 storage.use /storage/default"),
    ] {
        for in_pools in [&["default", "fast"][..], &["fast"]] {
            let world = World::new().await;
            let path = web_in(&world, in_pools).await;
            let web = world.vm_named("web").await;
            for privilege in [
                "backup.restore",
                "vm.configure",
                "vm.power",
                "vm.credentials",
            ] {
                give(&world, privilege, &path);
            }
            give(&world, "storage.use", may_use);
            let (missing, _) = all_missing(&world, op, || world.call(op, &web)).await;
            assert_eq!(missing, [needed], "{in_pools:?}");
        }
    }
}

/// refuses vm.snapshot.create vm.snapshot.restore vm.snapshot.delete on any
#[tokio::test(flavor = "multi_thread")]
async fn a_required_version_is_asked_for_after_the_permit() {
    let world = World::new().await;
    let spec = json!({ "runStrategy": "manual", "nics": {} });
    let web = web(&world, json!({ "spec": spec })).await;
    let mut gone = web.clone();
    gone.metadata.id = VmId::new(UnixMillis(5), [6; 10]).to_string();
    let request = |op: &OpSpec, vm: &Vm, version: Option<&str>| {
        let mut request = world.call(op, vm);
        if let Some(version) = version {
            let tag = format!("\"{version}\"").parse().unwrap();
            request.headers_mut().insert(IF_MATCH, tag);
        }
        request
    };
    let said = |answer: Answer| {
        let mut body = answer.body;
        body["requestId"] = "".into();
        (answer.status, body)
    };
    for op in [
        ops::VM_SNAPSHOT_CREATE.spec,
        ops::VM_SNAPSHOT_RESTORE.spec,
        ops::VM_SNAPSHOT_DELETE.spec,
    ] {
        assert!(op.requires_version());
        let current = world.idle(&web).await.metadata.resource_version;
        let current = current.as_str();
        let ask = async |caller, vm: &Vm, version: Option<&str>| {
            let request = request(op, vm, version);
            said(world.ask(caller, op, request).await)
        };
        for (caller, vm, refused) in [
            (OSCAR, &web, StatusCode::FORBIDDEN),
            (OSCAR, &gone, StatusCode::FORBIDDEN),
            (Caller::Viewer, &web, StatusCode::FORBIDDEN),
            (Caller::Keyless, &web, StatusCode::FORBIDDEN),
            (Caller::Admin, &gone, StatusCode::NOT_FOUND),
        ] {
            let without = ask(caller, vm, None).await;
            assert_eq!(without.0, refused, "{op:?} {caller:?}: {}", without.1);
            for version in ["7-7", current] {
                let with = ask(caller, vm, Some(version)).await;
                assert_eq!(with, without, "{op:?} {caller:?} {version}");
            }
        }
        let unsigned = async |version: Option<&str>| {
            let request = request(op, &web, version);
            said(world.send(world.peer(Caller::Admin), request).await)
        };
        let without = unsigned(None).await;
        assert_eq!(without.0, StatusCode::UNAUTHORIZED, "{op:?}: {}", without.1);
        assert_eq!(unsigned(Some(current)).await, without, "{op:?}");

        for (version, expected) in [
            (
                None,
                "changing a snapshot requires If-Match with the VM's current resource version",
            ),
            (
                Some("7-7"),
                "the object is not at the version that the request expects",
            ),
        ] {
            let (status, body) = ask(Caller::Admin, &web, version).await;
            assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{op:?}: {body}");
            assert_eq!(code(&body), Some(ProblemCode::PreconditionFailed));
            assert_eq!(body["detail"], expected, "{op:?}");
        }
        // The service of this world takes no snapshots, and says so only when it is asked.
        let (_, body) = ask(Caller::Admin, &web, Some(current)).await;
        let reached = Some(ProblemCode::NotImplemented);
        assert_eq!(code(&body), reached, "{op:?}: {body}");
    }
}

/// shows volume.put on any
/// refuses volume.put on any
#[tokio::test(flavor = "multi_thread")]
async fn a_new_volume_needs_its_pool_and_then_a_look_as_the_document_says() {
    let world = World::new().await;
    let op = ops::VOLUME_PUT.spec;
    let volume = json!({ "spec": { "size": 1 } });
    let ask = || request("PUT", "/v1/volumes/data?project=lab", &volume);
    give(&world, "volume.create", "/projects/lab");
    let (needed, made) = all_missing(&world, op, ask).await;
    let expected = [
        "0 storage.use /storage/default",
        "1 volume.read /volumes/data",
    ];
    assert_eq!(needed, expected);
    assert!(made.status.is_success(), "{}", made.body);
    let rights = needed.iter().filter_map(|needed| needed.split(' ').nth(1));
    let listed = &openapi()["paths"][op.path]["put"]["x-roost-uses"];
    assert_eq!(*listed, json!(rights.collect::<Vec<_>>()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_of_a_vm_needs_rights_on_that_vm() {
    let backup = format!("/vms/{}", VmId::new(UnixMillis(5), [5; 10]));
    let access = json!({ "door": "age1pq1", "key": "" });
    for (op, action, own, body, expected) in [
        (
            ops::VM_BACKUP.spec,
            "backup",
            "backup.create",
            json!({ "stop": true }),
            &["0 vm.power VM"][..],
        ),
        (
            ops::VM_BACKUP.spec,
            "backup",
            "backup.create",
            json!({ "stop": false }),
            &[],
        ),
        (
            ops::VM_RESTORE.spec,
            "restore",
            "backup.restore",
            json!({ "backup": BACKUP, "access": access }),
            &["0 vm.configure VM", "1 vm.credentials VM"],
        ),
    ] {
        let world = World::new().await;
        let path = web_in(&world, &["default"]).await;
        give(&world, own, &path);
        give(&world, "backup.restore", &backup);
        let ask = || request("POST", &format!("/v1{path}/{action}"), &body);
        let (needed, _) = all_missing(&world, op, ask).await;
        assert_eq!(needed, on(&path, expected), "{} {body}", op.id);
    }
}

/// Whether somebody may write grants is decided before anybody looks at what this one gives. So the
/// log says first that he may, and then why he was refused after all.
#[tokio::test(flavor = "multi_thread")]
async fn a_grant_needs_every_right_that_it_gives() {
    let world = World::new().await;
    let path = web_in(&world, &["default"]).await;
    let vm = path.strip_prefix("/vms/").unwrap();
    let grant = json!({ "spec": {
        "project": "lab",
        "bind": [vm],
        "privileges": ["vm.create", "vm.exec"],
        "ceilings": {
            "networks": ["user"],
            "nested": true,
            "persistent": true,
            "nodes": { "named": ["home"] },
            "reach": "all",
            "storage": ["default"],
        },
    } });
    let op = ops::GRANT_PUT.spec;
    give(&world, "grant.modify", "/projects/lab");
    give(&world, "grant.read", "/projects/lab");
    let ask = || {
        let put = request("PUT", "/v1/access/grants/agents", &grant);
        world.ask(OSCAR, op, put)
    };
    // The reason names what there is, which not everybody may know who may write grants.
    let silent = ask().await;
    assert_eq!(silent.status, StatusCode::FORBIDDEN, "{}", silent.body);
    assert!(!silent.body.to_string().contains("vm.create"));

    give(&world, "access.read", "/access");
    let mut needed = Vec::new();
    loop {
        let answer = ask().await;
        if answer.status == StatusCode::OK {
            break;
        }
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
        assert!(world.fleet.roster().policy().grants.is_empty());
        let detail = answer.body["detail"].as_str().unwrap();
        let log = world.audit().await;
        let of_this = |record: &&AuditRecord| answer.body["requestId"] == record.request_id;
        let verdicts = log.iter().filter(of_this).map(|record| &record.verdict);
        let verdicts: Vec<_> = verdicts.collect();
        let [Verdict::Allow { .. }, Verdict::Refused { reason }] = verdicts[..] else {
            panic!("{verdicts:?}");
        };
        assert_eq!(reason, detail);
        let what = detail.strip_prefix("the grant gives ").unwrap();
        let what = what.strip_suffix(", which you do not have there yourself");
        let (privilege, on) = what.unwrap().split_once(" on ").unwrap();
        give(&world, privilege, on);
        needed.push(format!("{privilege} {on}"));
    }
    let expected = on(
        &path,
        &[
            "vm.create /projects/lab",
            "vm.exec /projects/lab",
            "network.use /projects/lab",
            "vm.nest /projects/lab",
            "vm.persist /projects/lab",
            "network.expose /projects/lab",
            "storage.use /storage/default",
            "node.target /nodes/home",
            "grant.bind VM",
        ],
    );
    assert_eq!(needed, expected);
    assert_eq!(world.fleet.roster().policy().grants.len(), 1);
}

/// Oscar is an operator in `yard`, and has rights in `lab` only on this VM and this backup.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_for_another_project_needs_rights_there() {
    let world = World::new().await;
    let web = web(&world, json!({ "spec": { "nics": { "lan": {} } } })).await;
    let path = format!("/vms/{}", web.metadata.id);
    let stop = format!("/v1{path}/stop?force=true");
    as_root(&world, "POST", &stop, &Value::Null).await;
    world.idle(&web).await;
    for right in ["vm.read", "vm.configure", "vm.credentials"] {
        give(&world, right, &path);
    }
    let clone = json!({ "name": "copy", "project": "yard" });
    let ask = || request("POST", &format!("/v1{path}/clone"), &clone);
    let (needed, copied) = all_missing(&world, ops::VM_CLONE.spec, ask).await;
    assert_eq!(needed, [""; 0]);
    assert_eq!(copied.status, StatusCode::ACCEPTED, "{}", copied.body);

    let (restore, body) = restore(&world, &web, "yard");
    for right in ["backup.restore", "vm.configure", "vm.credentials"] {
        give(&world, right, &former());
    }
    let ask = || request("POST", &restore, &body);
    let (needed, _) = all_missing(&world, ops::BACKUP_RESTORE.spec, ask).await;
    assert_eq!(needed, ["0 storage.use /storage/default"]);
}

/// Whoever may read the VM that a backup is of may not read another VM because of that.
#[tokio::test(flavor = "multi_thread")]
async fn a_restored_vm_is_shown_to_whoever_may_read_that_one() {
    let world = World::new().await;
    let web = web(&world, json!({ "spec": { "nics": {} } })).await;
    for right in ["backup.restore", "vm.configure", "vm.credentials"] {
        give(&world, right, &former());
    }
    give(&world, "storage.use", "/storage/default");
    let phase = async |project: &str| {
        let (path, body) = restore(&world, &web, project);
        let ask = request("POST", &path, &body);
        let made = world.ask(OSCAR, ops::BACKUP_RESTORE.spec, ask).await;
        assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
        let made: VmCreated = serde_json::from_value(made.body).unwrap();
        made.vm.status.phase
    };
    // He is an operator there, and may not read the backup.
    assert_ne!(phase("yard").await, VmPhase::Unknown);
    for right in ["vm.create", "network.use", "vm.persist"] {
        give(&world, right, "/projects/lab");
    }
    give(&world, "vm.read", &former());
    assert_eq!(phase("lab").await, VmPhase::Unknown);
}

/// The proof names the nodes that may run the VM.
#[tokio::test(flavor = "multi_thread")]
async fn a_signed_create_needs_the_right_to_choose_each_node_that_it_names() {
    let world = World::new().await;
    let op = ops::VM_CREATE.spec;
    for right in ["vm.create", "vm.persist"] {
        give(&world, right, "/projects/lab");
    }
    let id = VmId::new(world.deps.clock.now(), rand::random());
    let create = json!({ "id": id, "name": "web", "project": "lab", "spec": {
        "nics": {}, "placement": { "target": { "node": "home" } },
    } });
    for (chosen, expected) in [
        ("/nodes/home", StatusCode::FORBIDDEN),
        ("/nodes/attic", StatusCode::ACCEPTED),
    ] {
        give(&world, "node.target", chosen);
        let mut create = request("POST", "/v1/vms", &create);
        let mut proof = world.proof(OSCAR.signer().unwrap(), op, &create);
        proof.target = RequestTarget::Place {
            via: world.me(),
            nodes: vec![world.me(), world.attic],
        };
        present(&mut create, &proof, &OSCAR.key().unwrap());
        let answer = world.send(world.peer(OSCAR), create).await;
        assert_eq!(answer.status, expected, "{chosen}: {}", answer.body);
    }
}

/// The plan needs the same rights, but somebody can lose one before the VM is made.
#[tokio::test(flavor = "multi_thread")]
async fn a_create_is_decided_for_each_node_that_its_plan_chose() {
    let pictures = Arc::new(Pictures::default());
    let world = World::build(NodeConfig::default(), Some(pictures.clone())).await;
    pictures.add(world.me(), "debian", vec![]);
    let cellar = world.fleet.add_node("cellar", 3);
    for (node, called) in [(world.attic, "attic"), (cellar, "cellar")] {
        world.fleet.apply(RosterOp::SetNode {
            node,
            name: name(called),
            labels: Labels::default(),
            pools: [name("rack")].into(),
            explicit_only: false,
            managed_by: None,
        });
    }
    for (privileges, path) in [
        (&["vm.create", "vm.persist"][..], "/projects/lab"),
        (&["image.use"], "/images/debian"),
        (&["storage.use"], "/storage/default"),
        (&["node.target"], "/nodes/home"),
        (&["node.target"], "/nodes/attic"),
        (&["node.target"], "/nodes/cellar"),
    ] {
        let role: RoleSpec = serde_json::from_value(json!({ "privileges": privileges })).unwrap();
        let called = name(&path.replace('/', "-")[1..]);
        world.fleet.put(called.as_str(), &PolicySpec::Role(role));
        let entry = acl(path, user("vera"), called.as_str());
        world.fleet.put(called.as_str(), &entry);
    }
    let fleet = world.fleet.clone();
    let loses = move || {
        let elsewhere = acl("/nodes/home", user("vera"), "nodes-attic");
        fleet.put("nodes-attic", &elsewhere);
    };
    // The first look at the images is for the plan.
    *pictures.after_looks.lock().unwrap() = Some((1, Box::new(loses)));
    let create = json!({
        "name": "web", "project": "lab", "pins": { "debian": EMPTY },
        "spec": {
            "disks": { "root": { "source": { "image": "debian" } } },
            "nics": {}, "placement": { "target": { "pool": "rack" } },
        },
    });
    let create = request("POST", "/v1/vms", &create);
    let refused = world
        .ask(Caller::LocalViewer, ops::VM_CREATE.spec, create)
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    let detail = refused.body["detail"].as_str().unwrap();
    assert!(detail.starts_with("node.target on /nodes/"), "{detail}");
    let log = world.audit().await;
    let decided = |op: &str| {
        let last = log.iter().rfind(|record| record.op == op);
        last.unwrap().is_allowed()
    };
    assert!(decided("placement.plan"));
    assert!(!decided("vm.create"));
}
