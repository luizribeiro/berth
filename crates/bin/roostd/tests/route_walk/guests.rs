//! VMs that guests create, with the real count of what their grants have left.

use std::time::Duration;

use http::StatusCode;
use roost_api::{
    List, MANAGER_HEADER, PlanReply, Problem, ProblemCode, Verdict, Vm, VmCreated, ops,
};
use roost_auth::{DenyCode, PolicySpec};
use roost_service::FanoutReply;
use roost_transport::PeerIdentity;
use roost_types::VmId;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use crate::{
    order::{EMPTY, new_image, new_pool, new_volume},
    world::{Answer, Caller, World, code, name, request, root},
};

/// Fits the grant that [`granted`] makes.
fn child(called: &str) -> Value {
    json!({ "name": called, "project": "lab", "spec": {
        "deleteAfterSeconds": 60, "nics": {}, "cpu": { "vcpus": 1 }, "memory": { "mib": 128 },
    } })
}

/// A VM that may have one child at a time.
async fn granted(world: &World) -> PeerIdentity {
    granted_on(world, json!("any")).await
}

async fn granted_on(world: &World, nodes: Value) -> PeerIdentity {
    let web = world.vm("web").await;
    grant(world, &web, nodes).await;
    world.guest_is(&web).await
}

async fn grant(world: &World, to: &Vm, nodes: Value) {
    grant_with(world, to, &["vm.delete"], json!({ "nodes": nodes })).await;
}

/// Room for one [`child`], with other `ceilings` as well.
pub async fn grant_with(world: &World, to: &Vm, more: &[&str], other: Value) {
    let mut ceilings = json!({
        "maxVms": 1, "totalVcpus": 1, "totalMemory": 128, "vmVcpus": 1, "vmMemory": 128,
        "maxTtlSeconds": 60, "maxDepth": 2,
    });
    let other = other.as_object().unwrap().clone();
    ceilings.as_object_mut().unwrap().extend(other);
    let privileges = [&["vm.create"], more].concat();
    let grant = json!({ "spec": {
        "project": "lab", "bind": [to.metadata.id], "privileges": privileges, "ceilings": ceilings,
    } });
    let put = request("PUT", "/v1/access/grants/agents", &grant);
    let put = world.send(root(), put).await;
    assert!(put.status.is_success(), "{}", put.body);
}

async fn create(world: &World, guest: PeerIdentity, body: &Value) -> Answer {
    world.send(guest, request("POST", "/v1/vms", body)).await
}

pub async fn created(world: &World, guest: PeerIdentity, called: &str) -> Vm {
    let answer = create(world, guest, &child(called)).await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{}", answer.body);
    let created: VmCreated = serde_json::from_value(answer.body).unwrap();
    world.idle(&created.vm).await
}

async fn plans(world: &World) -> usize {
    let records = world.audit().await;
    let plan = ops::PLACEMENT_PLAN.spec.id;
    records.iter().filter(|record| record.op == plan).count()
}

async fn refusals(world: &World) -> Vec<(String, DenyCode)> {
    let records = world.audit().await.into_iter();
    let denied = records.filter_map(|record| match record.verdict {
        Verdict::Deny { code } => Some((record.op, code)),
        _ => None,
    });
    denied.collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_creates_vms_until_its_grant_is_used_up() {
    let world = World::with_ledger().await;
    let guest = granted(&world).await;
    let first = created(&world, guest, "first").await;
    assert_eq!(first.metadata.name.as_str(), "first");

    let mut large = child("large");
    large["spec"]["cpu"]["vcpus"] = 2.into();
    let mut heavy = child("heavy");
    heavy["spec"]["cpu"]["weight"] = 101.into();
    for (body, field) in [
        (large, "vmVcpus"),
        (heavy, "vmCpuWeight"),
        (child("second"), "maxVms"),
    ] {
        let refused = create(&world, guest, &body).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
        let field = field.to_owned();
        let code = DenyCode::CeilingExceeded { field };
        let last = refusals(&world).await.pop();
        assert_eq!(last, Some(("vm.create".to_owned(), code)));
    }
    let delete = format!("/v1/vms/{}?force=true", first.metadata.id);
    let deleted = request("DELETE", &delete, &Value::Null);
    let deleted = world.send(guest, deleted).await;
    assert!(deleted.status.is_success(), "{}", deleted.body);
    // The grant has room again once the VM is gone.
    let deadline = Instant::now() + Duration::from_secs(20);
    while create(&world, guest, &child("second")).await.status != StatusCode::ACCEPTED {
        assert!(Instant::now() < deadline, "the capacity never came back");
        sleep(Duration::from_millis(100)).await;
    }
}

/// With `persistent` in its grant, the guest needs no other right to keep a VM.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_keeps_a_vm_only_if_its_grant_says_so() {
    let world = World::with_ledger().await;
    let web = world.vm("web").await;
    let guest = world.guest_is(&web).await;
    let with = |called: &str, words: &Value| {
        let mut child = child(called);
        let spec = child["spec"].as_object_mut().unwrap();
        spec.remove("deleteAfterSeconds").unwrap();
        spec.extend(words.as_object().unwrap().clone());
        child
    };
    let lasting = [
        json!({ "persistent": true }),
        json!({ "ttlSeconds": 30 }),
        json!({ "onExpire": "stop" }),
    ];
    grant_with(&world, &web, &[], json!({})).await;
    for (words, field) in (lasting.iter().map(|words| (words.clone(), "persistent")))
        .chain([(json!({ "deleteAfterSeconds": 61 }), "maxTtlSeconds")])
    {
        let refused = create(&world, guest, &with("no", &words)).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
        let field = field.to_owned();
        let code = DenyCode::CeilingExceeded { field };
        let last = refusals(&world).await.pop();
        assert_eq!(last, Some(("vm.create".to_owned(), code)), "{words}");
    }
    let some = json!({
        "maxVms": 12, "totalVcpus": 12, "totalMemory": 9999, "networks": ["user"],
    });
    grant_with(&world, &web, &[], some.clone()).await;
    for (called, words) in [
        ("plain", json!({ "nics": { "lan": {} } })),
        (
            "ephemeral",
            json!({ "persistent": false, "nics": { "lan": {} } }),
        ),
    ] {
        let made = create(&world, guest, &with(called, &words)).await;
        assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
        let vm = &made.body["vm"];
        assert_eq!(vm["spec"]["persistent"], false);
        assert_eq!(vm["spec"]["deleteAfterSeconds"], 60);
        assert_eq!(vm["spec"]["protected"], false);
        assert_eq!(vm["spec"]["nics"]["lan"]["reach"], "internet");
        let origin = &vm["status"]["origins"]["deleteAfterSeconds"];
        assert_eq!(*origin, json!({ "from": "limit", "cutBy": "grant" }));
    }

    // Its hard end comes on top of the timers that it asks for.
    let words = json!({ "idleTimeoutSeconds": 300, "keepStoppedSeconds": 0 });
    let made = create(&world, guest, &with("timed", &words)).await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
    let spec = &made.body["vm"]["spec"];
    assert_eq!(spec["idleTimeoutSeconds"], 300);
    assert_eq!(spec["keepStoppedSeconds"], 0);
    assert_eq!(spec["deleteAfterSeconds"], 60);

    let mut open = some.clone();
    open["reach"] = json!("lan");
    grant_with(&world, &web, &[], open).await;
    for (called, words, reach) in [
        ("open", json!({ "nics": { "lan": {} } }), "lan"),
        (
            "short",
            json!({ "deleteAfterSeconds": 60, "nics": { "lan": {} } }),
            "internet",
        ),
    ] {
        let made = create(&world, guest, &with(called, &words)).await;
        assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
        assert_eq!(made.body["vm"]["spec"]["nics"]["lan"]["reach"], reach);
    }

    let mut staying = some;
    staying["persistent"] = json!(true);
    grant_with(&world, &web, &[], staying).await;
    let silent = [(json!({}), false)];
    let stays = lasting.into_iter().map(|words| (words, true));
    for (n, (words, stays)) in stays.chain(silent).enumerate() {
        let made = create(&world, guest, &with(&format!("may-stay-{n}"), &words)).await;
        assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
        assert_eq!(made.body["vm"]["spec"]["persistent"], stays, "{words}");
    }

    // The grant only allows a VM that stays, and what the guest leaves open the project says.
    let defaults = json!({ "defaults": { "persistent": false, "idleTimeoutSeconds": 900 } });
    let of_lab = serde_json::from_value(defaults).unwrap();
    world.fleet.put("lab", &PolicySpec::Project(of_lab));
    let made = create(&world, guest, &with("by-default", &json!({}))).await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
    let spec = &made.body["vm"]["spec"];
    assert_eq!(
        (&spec["persistent"], &spec["idleTimeoutSeconds"]),
        (&json!(false), &json!(900))
    );
    assert_eq!(spec["deleteAfterSeconds"], Value::Null);
    let stays = with("still-stays", &json!({ "persistent": true }));
    let made = create(&world, guest, &stays).await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
    assert_eq!(made.body["vm"]["spec"]["persistent"], true);

    // A grant gives nothing that a limit takes from everybody.
    let limits = json!({ "limits": { "vm": { "persistent": false, "deleteAfterSeconds": 30 } } });
    let settings = serde_json::from_value(limits).unwrap();
    world.fleet.put("fleet", &PolicySpec::Settings(settings));
    let made = create(&world, guest, &with("limited", &json!({}))).await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
    assert_eq!(made.body["vm"]["spec"]["deleteAfterSeconds"], 30);
    let origin = &made.body["vm"]["status"]["origins"]["deleteAfterSeconds"];
    assert_eq!(*origin, json!({ "from": "limit", "cutBy": "fleet" }));
    let refused = create(&world, guest, &with("no", &json!({ "persistent": true }))).await;
    let status = StatusCode::UNPROCESSABLE_ENTITY;
    assert_eq!(refused.status, status, "{}", refused.body);
}

/// It would belong to the project and count against no grant, so a guest could fill the pool one VM
/// after the other.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_cannot_leave_disks_behind() {
    let world = World::with_ledger().await;
    let guest = granted(&world).await;
    let first = created(&world, guest, "first").await;
    let path = format!("/v1/vms/{}?force=true&keepVolumes=true", first.metadata.id);
    let refused = world.send(guest, request("DELETE", &path, &Value::Null));
    assert_eq!(refused.await.status, StatusCode::FORBIDDEN);
    let last = refusals(&world).await.pop();
    assert_eq!(last, Some(("vm.delete".to_owned(), DenyCode::GuestNever)));
    let records = world.audit().await.into_iter();
    let deletions = records.filter(|record| record.op == "vm.delete");
    assert_eq!(deletions.count(), 1, "nothing says that it was allowed");
    // Whoever is no guest answers for the space.
    let deleted = world.send(root(), request("DELETE", &path, &Value::Null));
    assert!(deleted.await.status.is_success());
}

/// Its node asks for it, with the grant that covers the VM and room for that VM alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_does_not_ask_for_capacity_itself() {
    let world = World::with_ledger().await;
    let web = world.vm("web").await;
    grant(&world, &web, json!("any")).await;
    let guest = world.guest_is(&web).await;
    let op = ops::NODERPC_LEASE.spec;
    let refused = world.send(guest, world.call(op, &web)).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    let expected = (op.id.to_owned(), DenyCode::GuestNever);
    assert_eq!(refusals(&world).await, [expected]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_does_with_its_child_what_its_grant_gives() {
    let world = World::with_ledger().await;
    let web = world.vm("web").await;
    let given = ["vm.read", "vm.exec", "vm.power"];
    grant_with(&world, &web, &given, json!({})).await;
    let guest = world.guest_is(&web).await;
    let child = created(&world, guest, "first").await;
    let of_child = format!("/v1/vms/{}", child.metadata.id);
    for held in given {
        grant_with(&world, &web, &[held], json!({})).await;
        for (op, query) in [
            (ops::VM_GET.spec, ""),
            (ops::VM_EXEC.spec, ""),
            (ops::VM_STOP.spec, "/stop?force=true"),
            (ops::VM_START.spec, "/start"),
        ] {
            let request = match query {
                "" => world.call(op, &child),
                query => request("POST", &format!("{of_child}{query}"), &Value::Null),
            };
            let answer = world.ask(Caller::Guest, op, request).await;
            let (status, body) = (answer.status, answer.body);
            if op.privilege.unwrap().to_string() == held {
                let is_done = status.is_success() || status == StatusCode::SWITCHING_PROTOCOLS;
                assert!(is_done, "{held} {}: {status} {body}", op.id);
                world.idle(&child).await;
            } else {
                assert_eq!(status, StatusCode::FORBIDDEN, "{held} {}: {body}", op.id);
                let last = refusals(&world).await.pop();
                assert_eq!(last, Some((op.id.to_owned(), DenyCode::NoGrant)));
            }
        }
    }
}

/// No grant gives a right on volumes, so a guest cannot take over the disk of somebody else.
#[tokio::test(flavor = "multi_thread")]
#[cfg(target_os = "linux")]
async fn a_guest_makes_its_disks_of_what_its_grant_names() {
    let world = World::with_ledger().await;
    let web = world.vm("web").await;
    for pool in ["fast", "slow"] {
        new_pool(&world, pool).await;
    }
    for image in ["debian", "other"] {
        new_image(&world, image).await;
    }
    new_volume(&world, "data").await;
    let ceilings = json!({
        "images": ["debian"], "storage": ["fast"], "vmDisk": 1, "totalDisk": 1,
    });
    grant_with(&world, &web, &[], ceilings).await;
    let guest = world.guest_is(&web).await;
    let with_disk = |disk: Value| {
        let mut child = child("first");
        if let Some(image) = disk["source"]["image"].as_str() {
            child["pins"] = json!({ image: EMPTY });
        }
        child["spec"]["disks"] = json!({ "root": disk });
        child
    };
    let exceeded = |field: &str| DenyCode::CeilingExceeded {
        field: field.to_owned(),
    };
    for (disk, code) in [
        (
            json!({ "source": { "image": "other" }, "storage": "fast" }),
            exceeded("images"),
        ),
        (
            json!({ "source": { "image": "debian" }, "storage": "slow" }),
            exceeded("storage"),
        ),
        (
            json!({ "source": "blank", "size": 2, "storage": "fast" }),
            exceeded("vmDisk"),
        ),
        (
            json!({ "source": { "volume": "data" } }),
            DenyCode::UseDenied { index: 0 },
        ),
    ] {
        let refused = create(&world, guest, &with_disk(disk.clone())).await;
        assert_eq!(
            refused.status,
            StatusCode::FORBIDDEN,
            "{disk}: {}",
            refused.body
        );
        let last = refusals(&world).await.pop();
        assert_eq!(last, Some(("vm.create".to_owned(), code)), "{disk}");
    }
    let disk = json!({ "source": { "image": "debian" }, "storage": "fast" });
    let made = create(&world, guest, &with_disk(disk)).await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
}

/// The VM would fit on another node as well, and nobody who only asks for one says where.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_gets_vms_where_its_grant_lets_it() {
    let world = World::with_ledger().await;
    let guest = granted_on(&world, json!("host")).await;
    let mut plan = child("any");
    plan.as_object_mut().unwrap().remove("name");
    let planned = world.send(guest, request("POST", "/v1/placement/plan", &plan));
    let planned = planned.await;
    assert_eq!(planned.status, StatusCode::OK, "{}", planned.body);
    let planned: PlanReply = serde_json::from_value(planned.body).unwrap();
    let chosen: Vec<_> = (planned.decision.chosen.iter())
        .map(|node| node.node)
        .collect();
    assert_eq!(chosen, [world.me()]);
    assert!(planned.decision.rejected.is_empty());

    let mut fussy = child("fussy");
    fussy["spec"]["placement"] = json!({ "require": { "nodeLabels": { "disk": "tape" } } });
    let refused = create(&world, guest, &fussy).await;
    assert_eq!(code(&refused.body), Some(ProblemCode::NoCapacity));
    // Nothing is held for a VM that fits nowhere, or the grant would be used up.
    created(&world, guest, "first").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_hears_of_no_node_that_its_grant_does_not_name() {
    let world = World::with_ledger().await;
    let list = async |who| {
        world.fleet.asked.lock().unwrap().clear();
        world.fleet.replies.lock().unwrap().push(FanoutReply {
            node: world.attic,
            name: name("attic"),
            reply: Err(Problem::new(ProblemCode::Unreachable, "no answer in time")),
        });
        let answer = world
            .send(who, request("GET", "/v1/vms", &Value::Null))
            .await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        let list: List<Vm> = serde_json::from_value(answer.body).unwrap();
        world.fleet.replies.lock().unwrap().clear();
        let asked = world.fleet.asked.lock().unwrap().len();
        (asked, list.unreachable.len())
    };
    let web = world.vm("web").await;
    let guest = world.guest_is(&web).await;
    // It may have VMs elsewhere from the time when its grant named more nodes.
    for (nodes, heard) in [
        (json!("any"), 1),
        (json!("host"), 0),
        (json!({ "named": [] }), 0),
    ] {
        grant(&world, &web, nodes).await;
        assert_eq!(list(guest).await, (1, heard));
    }
    assert_eq!(list(root()).await, (1, 1));
    let delete = async || {
        let delete = request("DELETE", "/v1/access/grants/agents", &Value::Null);
        assert!(world.send(root(), delete).await.status.is_success());
    };
    delete().await;
    assert_eq!(list(guest).await, (0, 0));
    let nobody = "/v1/vms/01900000-0000-7000-8000-000000000000";
    world.fleet.silent.send_replace(true);
    let refused = world.send(guest, request("GET", nobody, &Value::Null));
    assert_eq!(refused.await.status, StatusCode::FORBIDDEN);
    world.fleet.silent.send_replace(false);
}

/// A VM that is refused for a limit takes nothing from the grant, which has room for one.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_is_held_to_the_limits_whatever_its_grant_allows() {
    let world = World::with_ledger().await;
    let guest = granted(&world).await;
    let short = json!({ "vm": { "ttlSeconds": 30 } });
    for limits in [
        json!({ "limits": short }),
        json!({ "projectLimits": { "lab": short } }),
    ] {
        let limits = PolicySpec::Settings(serde_json::from_value(limits).unwrap());
        world.fleet.put("fleet", &limits);
        let refused = create(&world, guest, &child("first")).await;
        assert_eq!(code(&refused.body), Some(ProblemCode::Unprocessable));
        assert_eq!(refused.body["fields"][0]["path"], "deleteAfterSeconds");
    }
    let mut fits = child("first");
    fits["spec"]["deleteAfterSeconds"] = 30.into();
    let made = create(&world, guest, &fits).await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
}

/// How full the nodes are is not for everybody who may talk to roost.
#[tokio::test(flavor = "multi_thread")]
async fn no_node_is_asked_about_a_vm_that_a_grant_has_no_room_for() {
    let world = World::with_ledger().await;
    let guest = granted(&world).await;
    let mut plan = child("any");
    plan.as_object_mut().unwrap().remove("name");
    let plan = async |guest| {
        let plan = request("POST", "/v1/placement/plan", &plan);
        world.send(guest, plan).await
    };
    // A plan takes nothing from the grant.
    for _ in 0..3 {
        let planned = plan(guest).await;
        assert_eq!(planned.status, StatusCode::OK, "{}", planned.body);
    }
    let first = created(&world, guest, "first").await;
    let asked = plans(&world).await;

    let nobody_passed_on = world.guest_is(&first).await;
    let refused = [(guest, "maxVms"), (nobody_passed_on, "passed no grant on")];
    for (guest, why) in refused {
        for answer in [
            create(&world, guest, &child("second")).await,
            plan(guest).await,
        ] {
            assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
            assert_eq!(code(&answer.body), Some(ProblemCode::Forbidden));
            let detail = answer.body["detail"].as_str().unwrap();
            assert!(detail.contains(why), "{detail}");
        }
    }
    assert_eq!(plans(&world).await, asked);
}

/// The name of a managed VM leads to that VM, and nobody asks a guest for a right to see it.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_is_no_manager() {
    let world = World::with_ledger().await;
    let guest = granted(&world).await;
    let create = |id: Option<VmId>| {
        let mut create = child("first");
        if let Some(id) = id {
            create["id"] = json!(id);
        }
        let mut create = request("POST", "/v1/vms", &create);
        let headers = create.headers_mut();
        headers.insert(MANAGER_HEADER, "tofu".parse().unwrap());
        create
    };
    let id = VmId::new(world.deps.clock.now(), rand::random());
    let made = world.send(root(), create(Some(id))).await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
    let refused = world.send(guest, create(None)).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    assert_eq!(refused.body["detail"], "a guest cannot be a manager");
}
