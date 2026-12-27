//! Getting into a guest that exists takes `vm.credentials`, whichever way somebody tries it.
//! So does reading the user data, which often holds passwords.

use http::StatusCode;
use roost_api::{ProblemCode, Verdict, Vm, ops};
use roost_auth::{ChannelPrincipal, DenyCode, PolicySpec, Privilege, RoleSpec, UserSpec};
use serde_json::{Value, json};

use crate::world::{ATTIC, Answer, Caller, SECRET, World, acl, code, name, present, request, user};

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
    let path = format!("/v1/vms/{}", web.metadata.id);
    let get = request("GET", &path, &Value::Null);
    let seen = world.ask(Caller::Keyless, ops::VM_GET.spec, get).await;
    let written_back = world
        .put_as(Caller::Keyless, &web, &seen.body["spec"])
        .await;
    assert_refused(&written_back);
    let hint = written_back.body["hint"].as_str().unwrap();
    assert!(hint.contains("user data"), "{hint}");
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
    assert!(!changed.body.to_string().contains(SECRET));
    world.idle(&web).await;

    for change in credentials() {
        let patch = json!({ "cloudInit": change });
        let web = world.idle(&web).await;
        let changed = world.patch_as(Caller::Admin, &web, &patch).await;
        assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
        assert_eq!(changed.body["changed"], true);
        // With nothing left to change it takes no right, unless the answer would confirm a guess.
        let web = world.idle(&web).await;
        let again = world.patch_as(Caller::Keyless, &web, &patch).await;
        if change.get("userData").is_some() {
            assert_refused(&again);
        } else {
            assert_eq!(again.status, StatusCode::OK, "{}", again.body);
            assert_eq!(again.body["changed"], false);
        }
    }

    // A whole spec without user data is theirs to write as well, once there is none.
    let web = world.idle(&web).await;
    let mut spec = with(&web, &json!({ "hostname": "web3" }));
    spec["cpu"]["vcpus"] = json!(4);
    let changed = world.put_as(Caller::Keyless, &web, &spec).await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
}

/// Whoever reads a password can log in with it, so configuring a VM is not enough.
#[tokio::test(flavor = "multi_thread")]
async fn no_change_tells_which_user_data_a_vm_has() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let path = format!("/v1/vms/{}?dryRun=true", web.metadata.id);
    for guess in ["password: guess", SECRET] {
        let change = json!({ "userData": guess });
        let patch = json!({ "spec": { "cloudInit": change } });
        let put = json!({ "spec": with(&web, &change) });
        for (op, body) in [(&ops::VM_PATCH.spec, patch), (&ops::VM_PUT.spec, put)] {
            let guess = request(op.method.key(), &path, &body);
            assert_refused(&world.ask(Caller::Keyless, op, guess).await);
        }
    }
    let unlocker = RoleSpec {
        privileges: [Privilege::VmUnlock].into(),
        ..RoleSpec::default()
    };
    world.fleet.put("unlocker", &PolicySpec::Role(unlocker));
    let entry = acl("/projects/lab", user("kay"), "unlocker");
    world.fleet.put("kay-unlocks", &entry);
    let unlock = format!("/v1/vms/{}/unlock", web.metadata.id);
    for (caller, sees) in [(Caller::Admin, true), (Caller::Keyless, false)] {
        let patched = world.patch_as(caller, &web, &json!({})).await;
        let unlock = request("POST", &unlock, &Value::Null);
        let unlocked = world.ask(caller, ops::VM_UNLOCK.spec, unlock).await;
        for answer in [patched, unlocked] {
            assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
            assert_eq!(answer.body.to_string().contains(SECRET), sees, "{caller:?}");
        }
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
        present(&mut request, &proof, &roost_service::testing::key(ATTIC));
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

#[tokio::test(flavor = "multi_thread")]
async fn even_a_switch_preview_needs_access_to_the_guests_credentials() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let path = format!("/v1/vms/{}?dryRun=true", web.metadata.id);
    let body = json!({"switchBackend":{"to":"vz"}});
    let ask = async |caller| {
        let patch = request("PATCH", &path, &body);
        world.ask(caller, ops::VM_PATCH.spec, patch).await
    };
    assert_refused(&ask(Caller::Keyless).await);
    let answer = ask(Caller::Admin).await;
    assert_eq!(
        code(&answer.body),
        Some(ProblemCode::Conflict),
        "{}",
        answer.body
    );
    assert_eq!(web.spec, world.vm_named("web").await.spec);
}

#[tokio::test(flavor = "multi_thread")]
async fn process_inspection_is_independent_of_read_and_exec() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let ask = async |caller| {
        let path = format!("/v1/vms/{}/processes", web.metadata.id);
        let get = request("GET", &path, &Value::Null);
        world.ask(caller, ops::VM_PROCESSES.spec, get).await
    };
    for caller in [Caller::Viewer, Caller::Keyless] {
        assert_eq!(ask(caller).await.status, StatusCode::FORBIDDEN);
    }
    let role = RoleSpec {
        privileges: [Privilege::VmProcessRead].into(),
        ..RoleSpec::default()
    };
    world.fleet.put("inspect", &PolicySpec::Role(role));
    world.fleet.put(
        "inspect-lab",
        &acl("/projects/lab", user("vera"), "inspect"),
    );
    let allowed = ask(Caller::Viewer).await;
    // No agent runs in this fixture, so only a permitted caller learns of its absence.
    assert_eq!(
        allowed.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        allowed.body
    );
    let exec = world.call(ops::VM_EXEC.spec, &web);
    let answer = world.ask(Caller::Viewer, ops::VM_EXEC.spec, exec).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    world
        .fleet
        .put("inspect", &PolicySpec::Role(RoleSpec::default()));
    assert_eq!(ask(Caller::Viewer).await.status, StatusCode::FORBIDDEN);
}
