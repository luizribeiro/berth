//! Getting into a guest that exists takes `vm.credentials`, whichever way somebody tries it.

use berth_api::{ProblemCode, Verdict, Vm, ops};
use berth_auth::{ChannelPrincipal, DenyCode, PolicySpec, UserSpec};
use http::StatusCode;
use serde_json::{Value, json};

use crate::world::{ATTIC, Answer, Caller, World, acl, code, name, present, request, user};

/// Patches that let somebody in, or keep somebody out.
fn credentials() -> [Value; 5] {
    [
        json!({ "userData": "password: other" }),
        json!({ "userData": null }),
        json!({ "userData": null, "sshAuthorizedKeys": ["ssh-ed25519 AAAA kay"] }),
        json!({ "userData": null, "user": "kay" }),
        json!(null),
    ]
}

impl World {
    async fn patch_as(&self, caller: Caller, vm: &Vm, spec: &Value) -> Answer {
        let path = format!("/v1/vms/{}", vm.metadata.id);
        let patch = request("PATCH", &path, &json!({ "spec": spec }));
        self.ask(caller, ops::VM_PATCH.spec, patch).await
    }

    async fn put_as(&self, caller: Caller, vm: &Vm, spec: &Value) -> Answer {
        let path = format!("/v1/vms/{}", vm.metadata.id);
        let put = request("PUT", &path, &json!({ "spec": spec }));
        self.ask(caller, ops::VM_PUT.spec, put).await
    }
}

/// The spec with another part for cloud-init.
fn with(vm: &Vm, cloud_init: &Value) -> Value {
    let mut spec = serde_json::to_value(&vm.spec).unwrap();
    match cloud_init.as_object() {
        None => spec["cloudInit"] = Value::Null,
        Some(fields) => {
            for (field, value) in fields {
                spec["cloudInit"][field] = value.clone();
            }
        }
    }
    spec
}

fn assert_refused(answer: &Answer) {
    assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
    assert_eq!(code(&answer.body), Some(ProblemCode::Forbidden));
    let detail = answer.body["detail"].as_str().unwrap();
    assert!(detail.contains("vm.credentials"), "{detail}");
}

#[tokio::test(flavor = "multi_thread")]
async fn who_gets_into_a_vm_takes_a_right_of_its_own() {
    let world = World::new().await;
    let web = world.vm("web").await;
    for change in credentials() {
        let patch = json!({ "cloudInit": change });
        assert_refused(&world.patch_as(Caller::Keyless, &web, &patch).await);
        // Somebody could hide it in a change that they may make.
        let patch = json!({ "cloudInit": change, "cpu": { "vcpus": 3 } });
        assert_refused(&world.patch_as(Caller::Keyless, &web, &patch).await);
        let spec = with(&web, &change);
        assert_refused(&world.put_as(Caller::Keyless, &web, &spec).await);
    }
    let after = world.idle(&web).await;
    assert_eq!(after.spec, web.spec);
    let log = world.audit().await;
    for op in ["vm.patch", "vm.put"] {
        let refused = log.iter().find(|record| record.op == op).unwrap();
        let code = DenyCode::UseDenied { index: 0 };
        assert_eq!(refused.verdict, Verdict::Deny { code });
        assert!(refused.target.contains(&web.metadata.id));
    }

    // Everything else is still theirs to change.
    let patch = json!({ "cpu": { "vcpus": 3 }, "cloudInit": { "hostname": "web2" } });
    let changed = world.patch_as(Caller::Keyless, &web, &patch).await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
    let mut spec = with(&world.idle(&web).await, &json!({ "hostname": "web3" }));
    spec["cpu"]["vcpus"] = json!(4);
    let changed = world.put_as(Caller::Keyless, &web, &spec).await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);

    for change in credentials() {
        let patch = json!({ "cloudInit": change });
        let web = world.idle(&web).await;
        let changed = world.patch_as(Caller::Admin, &web, &patch).await;
        assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
        assert_eq!(changed.body["changed"], true);
        // With nothing left to change, nobody needs a right for it.
        let web = world.idle(&web).await;
        let again = world.patch_as(Caller::Keyless, &web, &patch).await;
        assert_eq!(again.status, StatusCode::OK, "{}", again.body);
        assert_eq!(again.body["changed"], false);
    }
}

/// The copy has everything that is on the disks, and whoever may run commands in it reads that.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_takes_the_right_on_the_original() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let path = format!("/v1/vms/{}/clone", web.metadata.id);
    let copy = async |caller, to: &str| {
        let body = json!({ "name": "copy", "project": to });
        let clone = request("POST", &path, &body);
        world.ask(caller, ops::VM_CLONE.spec, clone).await
    };
    for project in ["lab", "yard"] {
        assert_refused(&copy(Caller::Keyless, project).await);
    }
    // On the copy's side it does not count.
    let entry = acl("/projects/yard", user("kay"), "operator");
    world.fleet.put("kay-yard", &entry);
    assert_refused(&copy(Caller::Keyless, "yard").await);
    let entry = acl("/projects/lab", user("kay"), "operator");
    world.fleet.put("kay-lab", &entry);
    let running = copy(Caller::Keyless, "yard").await;
    assert_eq!(running.status, StatusCode::CONFLICT, "{}", running.body);
}

/// A caller of another node has no key, so that node says who it is. What it may do is decided here.
#[tokio::test(flavor = "multi_thread")]
async fn another_node_cannot_let_its_callers_in() {
    let world = World::new().await;
    let web = world.vm("web").await;
    for (whom, uid) in [("alice", 1000), ("kay", 1001)] {
        let spec = UserSpec {
            local_uids: [(name("attic"), uid)].into(),
            ..UserSpec::default()
        };
        world.fleet.put(whom, &PolicySpec::User(spec));
    }
    let speak = async |whom: &str, method: &str, spec: &Value| {
        let path = format!("/v1/vms/{}", web.metadata.id);
        let mut request = request(method, &path, &json!({ "spec": spec }));
        let signer = Caller::Node.signer().unwrap();
        let mut proof = world.proof(signer, ops::VM_PATCH.spec, &request);
        proof.on_behalf = Some(ChannelPrincipal::LocalUser {
            uid: if whom == "alice" { 1000 } else { 1001 },
            user: name(whom),
        });
        present(&mut request, &proof, &berth_service::testing::key(ATTIC));
        world.send(world.peer(Caller::Node), request).await
    };
    let patch = json!({ "cloudInit": { "userData": "password: other" } });
    let spec = with(&web, &patch["cloudInit"]);
    assert_refused(&speak("kay", "PATCH", &patch).await);
    assert_refused(&speak("kay", "PUT", &spec).await);
    let changed = speak("kay", "PATCH", &json!({ "cpu": { "vcpus": 3 } })).await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
    world.idle(&web).await;
    let changed = speak("alice", "PATCH", &patch).await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
}

/// A guest answers for the VMs that it creates, and still has no way into them but the ones that
/// its grant names.
#[tokio::test(flavor = "multi_thread")]
async fn no_guest_changes_who_gets_into_its_children() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let guest = world.guest_is(&web).await;
    for (method, path, body) in [
        ("PATCH", "", json!({ "spec": {} })),
        ("PUT", "", json!({ "spec": {} })),
        ("POST", "/clone", json!({ "name": "copy" })),
    ] {
        let path = format!("/v1/vms/{}{path}", web.metadata.id);
        let answer = world.send(guest, request(method, &path, &body)).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
    }
    for privilege in ["vm.credentials", "vm.configure"] {
        let grant = json!({ "spec": {
            "project": "lab", "bind": [web.metadata.id], "privileges": ["vm.create", privilege],
        } });
        let put = request("PUT", "/v1/access/grants/agents", &grant);
        let put = world.ask(Caller::Admin, ops::GRANT_PUT.spec, put).await;
        let refused = StatusCode::UNPROCESSABLE_ENTITY;
        assert_eq!(put.status, refused, "{}", put.body);
        assert_eq!(put.body["fields"][0]["path"], "spec.privileges");
    }
}
