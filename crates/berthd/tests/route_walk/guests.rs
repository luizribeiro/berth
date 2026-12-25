//! VMs that guests create, with the real count of what their grants have left.

use std::time::Duration;

use berth_api::{ProblemCode, Verdict, Vm, VmCreated, ops};
use berth_auth::DenyCode;
use berth_transport::PeerIdentity;
use http::StatusCode;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use crate::world::{Answer, World, code, request, root};

/// Fits the grant that [`granted`] makes.
fn child(called: &str) -> Value {
    json!({ "name": called, "project": "lab", "spec": {
        "onExpire": "delete", "ttlSeconds": 60, "nics": {}, "cpu": { "vcpus": 1 }, "memory": { "mib": 128 },
    } })
}

/// A VM that may have one child at a time.
async fn granted(world: &World) -> PeerIdentity {
    let web = world.vm("web").await;
    let grant = json!({ "spec": {
        "project": "lab", "bind": [web.metadata.id], "privileges": ["vm.create", "vm.delete"],
        "ceilings": {
            "maxVms": 1, "totalVcpus": 1, "totalMemory": 128, "vmVcpus": 1, "vmMemory": 128,
            "maxTtlSeconds": 60, "maxDepth": 2, "nodes": "any",
        },
    } });
    let put = request("PUT", "/v1/access/grants/agents", &grant);
    let put = world.send(root(), put).await;
    assert!(put.status.is_success(), "{}", put.body);
    world.guest_is(&web).await
}

async fn create(world: &World, guest: PeerIdentity, body: &Value) -> Answer {
    world.send(guest, request("POST", "/v1/vms", body)).await
}

async fn created(world: &World, guest: PeerIdentity, called: &str) -> Vm {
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
    for (body, field) in [(large, "vmVcpus"), (child("second"), "maxVms")] {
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

/// How full the nodes are is not for everybody who may talk to berth.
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
