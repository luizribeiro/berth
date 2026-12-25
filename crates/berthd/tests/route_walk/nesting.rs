//! A guest that runs VMs of its own reaches more of the host than others, so it takes `vm.nest`,
//! whichever way somebody tries it.

use berth_api::{ProblemCode, Vm, ops};
use berth_auth::{PolicySpec, Privilege, RoleSpec};
use http::StatusCode;
use serde_json::{Value, json};

use crate::world::{Answer, Caller, World, acl, code, request, user};

/// Operates everything, and has no `vm.nest`.
const OPERATOR: Caller = Caller::Keyless;

fn nested(nested: impl Into<Value>) -> Value {
    json!({ "cpu": { "nested": nested.into() } })
}

fn assert_refused(answer: &Answer) {
    assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
    assert_eq!(code(&answer.body), Some(ProblemCode::Forbidden));
    let detail = answer.body["detail"].as_str().unwrap();
    assert!(detail.contains("vm.nest"), "{detail}");
}

impl World {
    async fn create_as(&self, caller: Caller, called: &str, cpu: &Value) -> Answer {
        let id = berth_types::VmId::new(self.deps.clock.now(), rand::random());
        let spec = json!({ "memory": { "mib": 128 }, "cpu": cpu["cpu"] });
        let body = json!({ "id": id, "name": called, "project": "lab", "spec": spec });
        let create = request("POST", "/v1/vms", &body);
        self.ask(caller, ops::VM_CREATE.spec, create).await
    }

    async fn change_as(&self, caller: Caller, vm: &Vm, spec: &Value) -> Answer {
        self.idle(vm).await;
        let path = format!("/v1/vms/{}", vm.metadata.id);
        let patch = request("PATCH", &path, &json!({ "spec": spec }));
        self.ask(caller, ops::VM_PATCH.spec, patch).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_vm_that_runs_vms_takes_a_right_of_its_own() {
    let world = World::new().await;
    assert_refused(&world.create_as(OPERATOR, "web", &nested(true)).await);
    for (called, cpu) in [("silent", json!({ "cpu": {} })), ("off", nested(false))] {
        let made = world.create_as(OPERATOR, called, &cpu).await;
        assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
    }
    let made = world.create_as(Caller::Admin, "db", &nested(true)).await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_change_that_lets_a_vm_run_vms_takes_the_right() {
    let world = World::new().await;
    let web = world.vm("web").await;
    assert_eq!(web.spec.cpu.nested, Some(false));
    let hidden = json!({ "cpu": { "nested": true, "vcpus": 3 } });
    for change in [nested(true), hidden] {
        assert_refused(&world.change_as(OPERATOR, &web, &change).await);
    }
    let changed = world.change_as(Caller::Admin, &web, &nested(true)).await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);

    // Whoever may not switch it on may still change the rest, and switch it off.
    for change in [json!({ "cpu": { "vcpus": 3 } }), nested(true)] {
        let changed = world.change_as(OPERATOR, &web, &change).await;
        assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
        assert_eq!(changed.body["object"]["spec"]["cpu"]["nested"], true);
    }
    let changed = world.change_as(OPERATOR, &web, &nested(Value::Null)).await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
    assert_eq!(changed.body["object"]["spec"]["cpu"]["nested"], false);
    assert_refused(&world.change_as(OPERATOR, &web, &nested(true)).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_right_on_one_vm_is_enough_for_that_vm() {
    let world = World::new().await;
    let (web, db) = (world.vm("web").await, world.vm("db").await);
    let role = RoleSpec {
        privileges: [Privilege::VmNest].into(),
        ..RoleSpec::default()
    };
    world.fleet.put("nester", &PolicySpec::Role(role));
    let path = format!("/vms/{}", web.metadata.id);
    world
        .fleet
        .put("kay-web", &acl(&path, user("kay"), "nester"));
    let changed = world.change_as(OPERATOR, &web, &nested(true)).await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
    assert_refused(&world.change_as(OPERATOR, &db, &nested(true)).await);

    // A copy is another VM. The operator needs all the rest for it, too.
    let entry = acl("/projects/lab", user("kay"), "operator");
    world.fleet.put("kay-lab", &entry);
    let clone = |vm: &Vm| {
        let path = format!("/v1/vms/{}/clone", vm.metadata.id);
        request("POST", &path, &json!({ "name": "copy" }))
    };
    world.idle(&web).await;
    let copy = world.ask(OPERATOR, ops::VM_CLONE.spec, clone(&web)).await;
    assert_refused(&copy);
    let running = world.ask(OPERATOR, ops::VM_CLONE.spec, clone(&db)).await;
    assert_eq!(running.status, StatusCode::CONFLICT, "{}", running.body);
}
