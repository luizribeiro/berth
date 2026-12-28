//! Whoever lacks several rights hears of the first one, and the audit log has its position. So the
//! order in which an operation asks for them is part of what it answers.

use bytes::Bytes;
use http::{Request, StatusCode};
use roost_api::{AuditRecord, OpSpec, Verdict, Vm, ops};
use roost_auth::{AclSpec, BuiltinRole, DenyCode, PolicySpec, Principal, Privilege, RoleSpec};
use roost_service::FleetService as _;
use roost_types::VmId;
use serde_json::{Value, json};

use crate::world::{Answer, Caller, World, acl, name, request, root, user};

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

async fn new_pool(world: &World, called: &str) {
    let path = format!("/v1/storage-pools/{called}");
    let pool = json!({ "spec": { "path": null } });
    as_root(world, "PUT", &path, &pool).await;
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

fn image(digit: &str) -> String {
    format!("sha256:{}", digit.repeat(64))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_vm_needs_its_disks_first_and_its_node_last() {
    let world = World::new().await;
    let spec = json!({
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
    });
    let digest = "3".repeat(64);
    let body = json!({
        "id": VmId::new(world.deps.clock.now(), [1; 10]), "name": "web", "project": "lab", "spec": spec,
        "pins": { "debian": digest, "alpine": digest },
    });
    give(&world, "vm.create", "/projects/lab");
    let ask = || request("POST", "/v1/vms", &body);
    let (needed, _) = all_missing(&world, ops::VM_CREATE.spec, ask).await;
    let expected = [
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
        "12 node.target /nodes/home",
    ];
    assert_eq!(needed, expected);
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
        "disks": { "root": { "source": "blank", "size": 1 } },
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
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{}", answer.body);
    let ops: Vec<_> = log[2..].iter().map(|(op, _)| &**op).collect();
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
        "ttlSeconds": 90_000,
        "onExpire": "delete",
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
