use std::time::{Duration, Instant};

use futures_util::future::join_all;
use http::{Response, StatusCode, header::IF_MATCH};
use http_body_util::{BodyExt, Full};
use roost_api::{
    AuthKind, List, MANAGER_HEADER, Method, OPS, OpSpec, ProblemCode, Verdict, Vm, ops,
};
use roost_auth::{DenyCode, PolicySpec, Privilege, RoleSpec, Use};
use roost_fleet_core::Admitted;
use roost_privd_proto::{CoreRequest, HostRefusal, HostRequest, RefusalKind};
use roost_service::WriteOptions;
use roost_store::{Expect, Record};
use roost_transport::{PeerIdentity, send};
use roost_types::{Manager, UnixMillis, VmId, VmRef};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::{
    permits::permit_also,
    world::{Answer, Caller, World, acl, code, is_unwritten, name, present, request, root, user},
};

#[tokio::test]
async fn broken_requests_are_refused_with_a_problem() {
    let world = World::new().await;
    world.vm("web").await;
    let long = json!({ "name": "x".repeat(2 << 20) });
    for (request, expected) in [
        (
            request("POST", "/v1/vms", &json!({ "name": "web" })),
            StatusCode::BAD_REQUEST,
        ),
        (
            request(
                "POST",
                "/v1/vms",
                &json!({ "name": "a", "spec": {}, "x": 1 }),
            ),
            StatusCode::BAD_REQUEST,
        ),
        (
            request("GET", "/v1/vms?colour=red", &Value::Null),
            StatusCode::BAD_REQUEST,
        ),
        (
            request("GET", "/v1/vms/not%20a%20name", &Value::Null),
            StatusCode::BAD_REQUEST,
        ),
        (
            request("GET", "/v1/vms", &json!({})),
            StatusCode::BAD_REQUEST,
        ),
        (
            request("POST", "/v1/vms", &long),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (
            request("PUT", "/v1/vms", &Value::Null),
            StatusCode::METHOD_NOT_ALLOWED,
        ),
        (
            request("GET", "/v2/vms", &Value::Null),
            StatusCode::NOT_FOUND,
        ),
        (
            request("GET", "/v1/vms/web/console?project=lab", &Value::Null),
            StatusCode::BAD_REQUEST,
        ),
        (
            request(
                "GET",
                "/v1/vms/web/exec?project=lab&request=%7B%22argv%22%3A%5B%5D%7D",
                &Value::Null,
            ),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let what = format!("{} {}", request.method(), request.uri());
        let what = &what[..what.len().min(80)];
        let answer = world.send(root(), request).await;
        assert_eq!(answer.status, expected, "{what}: {}", answer.body);
        assert!(code(&answer.body).is_some(), "{what}");
        let kind = answer.headers["content-type"].to_str().unwrap();
        assert_eq!(kind, "application/problem+json", "{what}");
        assert!(!answer.body["requestId"].as_str().unwrap().is_empty());
    }
}

#[tokio::test]
async fn the_document_describes_the_operations() {
    let world = World::new().await;
    let request = request("GET", "/v1/openapi.json", &Value::Null);
    let answer = world.send(root(), request).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body, *roost_api::openapi());
}

/// Between two writers, the second one notices that it looked at something old.
#[tokio::test]
async fn a_change_can_ask_for_the_version_that_was_read() {
    let world = World::new().await;
    let path = "/v1/access/projects/shop";
    let put = |text: &str, version: Option<&str>, query: &str| {
        let body = json!({ "spec": { "description": text } });
        let mut request = request("PUT", &format!("{path}{query}"), &body);
        if let Some(version) = version {
            let headers = request.headers_mut();
            headers.insert("if-match", version.parse().unwrap());
        }
        world.send(root(), request)
    };
    let created = put("one", None, "").await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.body);
    let first = created.headers["etag"].to_str().unwrap().to_owned();
    let read = world.send(root(), request("GET", path, &Value::Null)).await;
    assert_eq!(read.headers["etag"], first);

    let dry = put("two", Some(&first), "?dryRun=true").await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.body);
    assert_eq!(dry.body["changed"], true);
    assert_eq!(dry.body["object"]["spec"]["description"], "two");
    let read = world.send(root(), request("GET", path, &Value::Null)).await;
    assert_eq!(read.body["spec"]["description"], "one");

    assert_eq!(put("two", Some(&first), "").await.status, StatusCode::OK);
    let late = put("three", Some(&first), "").await;
    assert_eq!(late.status, StatusCode::PRECONDITION_FAILED);
    let bare = put("three", Some("1"), "").await;
    assert_eq!(bare.status, StatusCode::BAD_REQUEST);
}

/// What a change needs depends on what it changes, so it is stored only over the version that was
/// looked at, even if the caller names the next one.
#[tokio::test]
async fn a_change_is_allowed_for_the_version_that_it_changes() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let path = format!("/v1/vms/{}", web.metadata.id);
    let relabeled = |label: &str| json!({ "labels": { "is": label } });
    let version = |vm: &Value| -> u64 {
        let version = vm["metadata"]["resourceVersion"].as_str().unwrap();
        version.parse().unwrap()
    };
    let mut last = Vec::new();
    for label in ["one", "two"] {
        let patch = request("PATCH", &path, &relabeled(label));
        let answer = world.send(root(), patch).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        last.push(version(&answer.body["object"]));
    }
    let next = 2 * last[1] - last[0];
    let rival = serde_json::from_value(relabeled("theirs")).unwrap();
    *world.rival.lock().unwrap() = Some(rival);
    let mut patch = request(
        "PATCH",
        &path,
        &json!({ "spec": { "cpu": { "vcpus": 3 } } }),
    );
    let expects = format!("\"{next}\"").parse().unwrap();
    patch.headers_mut().insert("if-match", expects);
    let answer = world.send(root(), patch).await;
    let refused = StatusCode::PRECONDITION_FAILED;
    assert_eq!(answer.status, refused, "{}", answer.body);

    // Whoever names no version gets a second look.
    let rival = serde_json::from_value(relabeled("theirs")).unwrap();
    *world.rival.lock().unwrap() = Some(rival);
    let patch = request(
        "PATCH",
        &path,
        &json!({ "spec": { "cpu": { "vcpus": 3 } } }),
    );
    let answer = world.send(root(), patch).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let after = answer.body["object"].clone();
    assert_eq!(after["metadata"]["labels"]["is"], "theirs");
    assert_eq!(after["spec"]["cpu"]["vcpus"], 3);
}

/// Repeating what is there already takes no right on the network, unless somebody takes it away
/// between the decision and the change.
#[tokio::test(flavor = "multi_thread")]
async fn a_right_is_not_saved_by_a_race() {
    let world = World::new().await;
    let role = RoleSpec {
        privileges: [Privilege::VmRead, Privilege::VmConfigure].into(),
        ..RoleSpec::default()
    };
    world.fleet.put("tuner", &PolicySpec::Role(role));
    let entry = acl("/projects/lab", user("oscar"), "tuner");
    world.fleet.put("oscar-lab", &entry);
    let web = world.vm("web").await;
    let path = format!("/v1/vms/{}", web.metadata.id);
    let as_root = async |method, path: &str, body: &Value| {
        let answer = world.send(root(), request(method, path, body)).await;
        assert!(answer.status.is_success(), "{}", answer.body);
        world.idle(&web).await
    };
    as_root("POST", &format!("{path}/stop?force=true"), &Value::Null).await;
    as_root("PATCH", &path, &json!({ "spec": { "nics": {} } })).await;
    let nic = json!({ "spec": { "nics": { "lan": {} } } });
    let ask = async || {
        let patch = request("PATCH", &path, &nic);
        world
            .ask(Caller::ForeignOperator, ops::VM_PATCH.spec, patch)
            .await
    };
    assert_eq!(ask().await.status, StatusCode::FORBIDDEN);
    as_root("PATCH", &path, &nic).await;
    let same = ask().await;
    assert_eq!(same.status, StatusCode::OK, "{}", same.body);

    let taken = json!({ "spec": { "nics": { "lan": null } } });
    *world.rival.lock().unwrap() = Some(serde_json::from_value(taken).unwrap());
    let raced = ask().await;
    assert_eq!(raced.status, StatusCode::FORBIDDEN, "{}", raced.body);
    let nics = world.idle(&web).await.spec.nics;
    assert!(nics.unwrap_or_default().is_empty());
}

/// Nobody has decided about what the VM became after the API read it.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_is_of_the_vm_that_was_decided_about() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let entry = acl("/projects/lab", user("kay"), "operator");
    world.fleet.put("kay-lab", &entry);
    let path = format!("/v1/vms/{}", web.metadata.id);
    let stop = request("POST", &format!("{path}/stop?force=true"), &Value::Null);
    assert!(world.send(root(), stop).await.status.is_success());
    world.idle(&web).await;

    let vms = world.deps.late.vms().unwrap();
    let copy = async |called: &str, theirs: Value| {
        let target = vms.target(&VmRef::Name(name("web")), &name("lab")).await;
        let target = target.unwrap();
        let nest = Use {
            privilege: Privilege::VmNest,
            target: &target,
        };
        let change = permit_also(&world, ops::VM_PATCH.spec, &target, &[nest]);
        let (vms, theirs) = (vms.clone(), serde_json::from_value(theirs).unwrap());
        *world.meanwhile.lock().unwrap() = Some(Box::pin(async move {
            let changed = vms.patch(&change, theirs, WriteOptions::default()).await;
            changed.unwrap();
        }));
        let copy = request("POST", &format!("{path}/clone"), &json!({ "name": called }));
        world.ask(Caller::Keyless, ops::VM_CLONE.spec, copy).await
    };
    let copied = copy("harmless", json!({ "labels": { "is": "theirs" } })).await;
    assert_eq!(copied.status, StatusCode::ACCEPTED, "{}", copied.body);
    world.idle(&web).await;
    // An operator may not have a VM that runs others.
    let nested = json!({ "spec": { "cpu": { "nested": true } } });
    let refused = copy("nested", nested).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    assert!(refused.body.to_string().contains("vm.nest"));
}

/// roost itself would stop or delete the VM at the end that somebody gives it.
#[tokio::test(flavor = "multi_thread")]
async fn an_end_needs_the_right_to_end_the_vm_now() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let path = format!("/v1/vms/{}", web.metadata.id);
    let may_also = |privilege: Option<Privilege>| {
        let own = [Privilege::VmRead, Privilege::VmConfigure];
        let role = RoleSpec {
            privileges: own.into_iter().chain(privilege).collect(),
            ..RoleSpec::default()
        };
        world.fleet.put("tuner", &PolicySpec::Role(role));
    };
    may_also(None);
    let entry = acl("/projects/lab", user("oscar"), "tuner");
    world.fleet.put("oscar-lab", &entry);
    let stop = json!({ "ttlSeconds": 90_000 });
    let delete = json!({ "deleteAfterSeconds": 90_000 });
    for (spec, needed, other) in [
        (stop, Privilege::VmPower, Privilege::VmDelete),
        (delete, Privilege::VmDelete, Privilege::VmPower),
    ] {
        let ask = async || {
            let patch = request("PATCH", &path, &json!({ "spec": spec }));
            let answer = world.ask(Caller::ForeignOperator, ops::VM_PATCH.spec, patch);
            let answer = answer.await;
            println!("{}", answer.body);
            answer.status
        };
        for not_enough in [None, Some(other)] {
            may_also(not_enough);
            assert_eq!(ask().await, StatusCode::FORBIDDEN, "{spec}");
        }
        may_also(Some(needed));
        assert_eq!(ask().await, StatusCode::OK, "{spec}");
    }
}

/// The record of a VM as its node stores it.
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct RawVm(Value);

impl Record for RawVm {
    const KIND: &'static str = "vm";
    const SCHEMA: u16 = 10;

    fn key(&self) -> String {
        self.0["id"].as_str().unwrap().to_owned()
    }
}

/// A hard end is a time after the creation of the VM. How far away it is depends on the age of the VM,
/// also for the decision whether somebody may ask for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_vm_of_100_days_can_be_deleted_in_two_hours() {
    const DAY: u64 = 24 * 60 * 60;
    let world = World::new().await;
    let web = world.vm("web").await;
    world.idle(&web).await;
    let key = web.metadata.id.clone();
    let write = world.deps.store.write(move |tx| {
        let mut row = tx.get::<RawVm>(&key)?.unwrap().record;
        let made = row.0["createdAt"].as_u64().unwrap();
        row.0["createdAt"] = json!(made - 100 * DAY * 1_000);
        tx.put(&row, Expect::Any)
    });
    write.await.unwrap();
    let end = async |after: u64| {
        let change = json!({ "deleteAfterSeconds": after });
        world.change_as(Caller::Admin, &web, &change).await
    };
    let far = end(191 * DAY).await;
    assert_eq!(far.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", far.body);
    assert_eq!(far.body["fields"][0]["path"], "deleteAfterSeconds");
    let soon = end(100 * DAY + 2 * 60 * 60).await;
    assert_eq!(soon.status, StatusCode::OK, "{}", soon.body);
}

/// Whoever may only configure a VM moves its end away and never closer, in a whole spec as in a part.
#[tokio::test(flavor = "multi_thread")]
async fn only_an_end_that_comes_sooner_needs_the_right_to_end_the_vm() {
    let world = World::new().await;
    let role = RoleSpec {
        privileges: [
            Privilege::VmRead,
            Privilege::VmConfigure,
            Privilege::VmPersist,
        ]
        .into(),
        ..RoleSpec::default()
    };
    world.fleet.put("tuner", &PolicySpec::Role(role));
    let entry = acl("/projects/lab", user("oscar"), "tuner");
    world.fleet.put("oscar-lab", &entry);
    // As the API shows it, with nothing left of the other end.
    let end = |seconds: u32, how: &str| {
        let (stop, delete) = match how {
            "stop" => (Some(seconds), None),
            _ => (None, Some(seconds)),
        };
        json!({
            "persistent": stop.is_some(), "ttlSeconds": stop, "onExpire": null,
            "deleteAfterSeconds": delete, "protected": false,
        })
    };
    for (op, called) in [(ops::VM_PUT.spec, "put"), (ops::VM_PATCH.spec, "patch")] {
        for (how, other, needed) in [
            ("stop", "delete", "vm.power"),
            ("delete", "stop", "vm.delete"),
        ] {
            let called = format!("{called}-{how}");
            let created = json!({ "nics": {}, "persistent": true, "protected": false });
            let created = world.create_as(Caller::Root, &called, &created).await;
            assert_eq!(created.status, StatusCode::ACCEPTED, "{}", created.body);
            let vm = world.vm_named(&called).await;
            let change = async |caller, part: Value| {
                let before = world.idle(&vm).await;
                let mut spec = json!({});
                if op.id == "vm.put" {
                    spec = serde_json::to_value(&before.spec).unwrap();
                }
                for (field, value) in part.as_object().unwrap() {
                    spec[field] = value.clone();
                }
                let path = format!("/v1/vms/{}", vm.metadata.id);
                let change = request(op.method.key(), &path, &json!({ "spec": spec }));
                let answer = world.ask(caller, op, change).await;
                (answer, before.spec)
            };
            let refused = async |part: Value, needed: &str| {
                let (answer, before) = change(Caller::ForeignOperator, part.clone()).await;
                let what = format!("{} {part}: {}", op.id, answer.body);
                assert_eq!(answer.status, StatusCode::FORBIDDEN, "{what}");
                let detail = format!("{needed} on /vms/{} is not allowed", vm.metadata.id);
                assert_eq!(answer.body["detail"], detail, "{what}");
                assert_eq!(world.idle(&vm).await.spec, before, "{what}");
            };
            let allowed = async |caller, part: Value, changed: bool| {
                let (answer, _) = change(caller, part.clone()).await;
                let what = format!("{} {part}: {}", op.id, answer.body);
                assert_eq!(answer.status, StatusCode::OK, "{what}");
                assert_eq!(answer.body["changed"], changed, "{what}");
            };
            let oscar = Caller::ForeignOperator;

            refused(end(90_000, how), needed).await;
            allowed(Caller::Root, end(90_000, how), true).await;
            refused(end(89_999, how), needed).await;
            allowed(oscar, end(90_000, how), false).await;
            let mut with_more = end(90_000, how);
            with_more["cpu"] = json!({ "vcpus": 3 });
            allowed(oscar, with_more, true).await;
            allowed(oscar, end(90_001, how), true).await;
            // What was later is what counts from now on.
            refused(end(90_000, how), needed).await;

            // A VM that would be deleted anyway loses nothing when it only stops then.
            if how == "delete" {
                refused(end(90_000, other), "vm.power").await;
                allowed(oscar, end(90_001, other), true).await;
            } else {
                refused(end(90_002, other), "vm.delete").await;
            }
            let none = json!({
                "persistent": true, "ttlSeconds": null, "onExpire": null, "deleteAfterSeconds": null,
            });
            allowed(oscar, none, true).await;
        }
    }
}

/// Either right alone would let somebody do what the other one is for.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_that_stops_and_deletes_a_vm_sooner_needs_both_rights() {
    let world = World::new().await;
    let created = json!({ "persistent": true, "protected": false });
    let created = world.create_as(Caller::Root, "job", &created).await;
    assert_eq!(created.status, StatusCode::ACCEPTED, "{}", created.body);
    let vm = world.vm_named("job").await;
    let entry = acl("/projects/lab", user("oscar"), "tuner");
    let sooner = json!({ "persistent": false, "idleTimeoutSeconds": 600 });
    let (stop, delete) = (Privilege::VmPower, Privilege::VmDelete);
    for (rights, lacks) in [
        (vec![stop], Some("vm.delete")),
        (vec![delete], Some("vm.power")),
        (vec![stop, delete], None),
    ] {
        let privileges = [Privilege::VmRead, Privilege::VmConfigure].into_iter();
        let role = RoleSpec {
            privileges: privileges.chain(rights).collect(),
            ..RoleSpec::default()
        };
        world.fleet.put("tuner", &PolicySpec::Role(role));
        world.fleet.put("oscar-lab", &entry);
        let answer = (world.change_as(Caller::ForeignOperator, &vm, &sooner)).await;
        let Some(lacks) = lacks else {
            assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
            continue;
        };
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
        let detail = format!("{lacks} on /vms/{} is not allowed", vm.metadata.id);
        assert_eq!(answer.body["detail"], detail);
        assert_eq!(world.idle(&vm).await.spec, vm.spec);
    }
}

/// Whoever is not a guest has no grant that a VM could get from them, whatever their rights.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_guest_passes_a_grant_on() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let spec = json!({ "nics": {}, "delegate": { "privileges": ["vm.create"] } });
    let refused = |what: &str, answer: &Answer| {
        assert_eq!(
            answer.status,
            StatusCode::FORBIDDEN,
            "{what}: {}",
            answer.body
        );
        let detail = "only a guest can pass a grant on; bind a grant to the VM instead";
        assert_eq!(answer.body["detail"], detail, "{what}");
    };
    // The plan for a VM comes first for root, who signs nothing.
    for (caller, decided) in [
        (Caller::Root, "placement.plan"),
        (Caller::Admin, "vm.create"),
    ] {
        let create = world.create_as(caller, "new", &spec).await;
        refused("create", &create);
        let log = world.audit().await.into_iter();
        let of_this = log.filter(|record| create.body["requestId"] == record.request_id);
        let decisions: Vec<_> = of_this.map(|record| (record.op, record.verdict)).collect();
        let code = DenyCode::Escalation;
        assert_eq!(decisions, [(decided.to_owned(), Verdict::Deny { code })]);
        let plan = json!({ "project": "lab", "spec": spec });
        let plan = request("POST", "/v1/placement/plan", &plan);
        refused(
            "plan",
            &world.ask(caller, ops::PLACEMENT_PLAN.spec, plan).await,
        );
        refused("patch", &world.change_as(caller, &web, &spec).await);
        let path = format!("/v1/vms/{}", web.metadata.id);
        let put = request("PUT", &path, &json!({ "spec": spec }));
        refused("put", &world.ask(caller, ops::VM_PUT.spec, put).await);
    }
    assert_eq!(world.idle(&web).await.spec, web.spec);
}

/// A clock that is ahead makes proofs that are newer than the next start of this node.
#[tokio::test]
async fn a_proof_is_used_once_even_across_a_restart() {
    let world = World::new().await;
    let spec = ops::PROJECT_PUT.spec;
    let path = "/v1/access/projects/shop";
    for ahead in [0, 20_000] {
        let mut request = request("PUT", path, &json!({ "spec": {} }));
        let mut proof = world.proof(Caller::Admin.signer().unwrap(), spec, &request);
        proof.iat = UnixMillis(proof.iat.0 + ahead);
        proof.exp = UnixMillis(proof.exp.0 + ahead);
        present(&mut request, &proof, &Caller::Admin.key().unwrap());
        let peer = world.peer(Caller::Admin);
        let first = world.send(peer, request.clone()).await;
        assert_eq!(first.status, StatusCode::OK, "{}", first.body);
        world.restart().await;
        let again = world.send(peer, request).await;
        assert_eq!(again.status, StatusCode::UNAUTHORIZED, "{ahead}");
        assert_eq!(code(&again.body), Some(ProblemCode::ProofStale), "{ahead}");
    }
}

/// The proofs of a device whose clock is ahead are written down.
#[tokio::test]
async fn a_vm_can_be_stopped_from_another_device_on_a_full_disk() {
    let world = World::new().await;
    let web = world.vm("web").await;
    world.deps.store.fill_disk().await.unwrap();
    for (spec, expected) in [(ops::VM_GET.spec, false), (ops::VM_STOP.spec, true)] {
        let mut request = world.call(spec, &web);
        let mut proof = world.proof(Caller::Admin.signer().unwrap(), spec, &request);
        proof.iat = UnixMillis(proof.iat.0 + 20_000);
        proof.exp = UnixMillis(proof.exp.0 + 20_000);
        present(&mut request, &proof, &Caller::Admin.key().unwrap());
        let answer = world.send(world.peer(Caller::Admin), request).await;
        assert_eq!(answer.status.is_success(), expected, "{}", answer.body);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_that_asks_too_much_waits_and_nobody_else_does() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let guest = world.guest_is(&web).await;
    let whoami = || request("GET", "/v1/whoami", &Value::Null);
    let mut slowed = 0;
    for _ in 0..200 {
        let answer = world.send(guest, whoami()).await;
        if answer.status == StatusCode::TOO_MANY_REQUESTS {
            slowed += 1;
            assert_eq!(code(&answer.body), Some(ProblemCode::RateLimited));
            assert!(answer.headers.contains_key("retry-after"));
        } else {
            assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        }
    }
    assert!(slowed > 50, "{slowed}");
    for caller in [Caller::Root, Caller::Viewer, Caller::LocalViewer] {
        let answer = world.ask(caller, ops::WHOAMI_GET.spec, whoami()).await;
        assert_eq!(answer.status, StatusCode::OK, "{caller:?}");
    }
    // The log has one record as soon as the first is refused, and one that counts the others.
    let refused = world.audit().await.into_iter();
    let refused: Vec<_> = refused
        .filter(|record| matches!(&record.verdict, Verdict::Refused { .. }))
        .collect();
    assert!(refused.len() <= 2, "{refused:?}");
    let counted: u32 = refused.iter().map(|record| record.count).sum();
    assert_eq!(counted, slowed);
}

/// Somebody without a key is not worth much work either.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_fails_to_sign_is_slowed_down() {
    let world = World::new().await;
    let peer = world.peer(Caller::Admin);
    let mut statuses = Vec::new();
    for _ in 0..200 {
        let answer = world.send(peer, request("GET", "/v1/vms", &Value::Null));
        statuses.push(answer.await.status);
    }
    assert!(statuses.contains(&StatusCode::TOO_MANY_REQUESTS));
    let records = world.audit().await;
    assert!(records.len() < 10, "{}", records.len());
}

/// Whoever holds an invite can ask some of these, and on a node of the system every account can.
#[tokio::test(flavor = "multi_thread")]
async fn what_nobody_signs_is_not_free() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let is_signed = |spec: &OpSpec| {
        matches!(
            spec.auth,
            AuthKind::LocalAdmin | AuthKind::Node | AuthKind::Principal
        )
    };
    let unsigned = OPS.iter().filter(|spec| !is_signed(spec));
    for (n, spec) in (0..).zip(unsigned) {
        let peer = PeerIdentity::Endpoint {
            key: [n; 32],
            admitted: Admitted::Node(world.attic),
        };
        // Together, because the budget grows while this waits for the answers.
        let answers = join_all((0..200).map(|_| {
            let request = world.call(spec, &web).map(Full::new);
            send(world.connect(peer), request)
        }));
        let is_slowed = |answer: Result<Response<_>, _>| {
            answer.is_ok_and(|answer| answer.status() == StatusCode::TOO_MANY_REQUESTS)
        };
        let slowed = answers.await.into_iter().any(is_slowed);
        assert!(slowed, "{} costs nothing", spec.id);
    }
}

async fn read(world: &World, path: &str) -> Value {
    let answer = world.send(root(), request("GET", path, &Value::Null)).await;
    assert_eq!(answer.status, StatusCode::OK);
    answer.body
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caller_who_hangs_up_leaves_no_vm_locked() {
    let world = World::new().await;
    for attempt in 0..60 {
        let body = json!({ "name": format!("vm{attempt}"), "spec": { "memory": { "mib": 128 }, "nics": {} } });
        let create = world.send(root(), request("POST", "/v1/vms", &body));
        let patience = Duration::from_micros(attempt * 100);
        let _ = timeout(patience, create).await;
    }
    // They take as long as they take, but one that nobody drives any more gets nowhere.
    let began = Instant::now();
    let mut seen = (Value::Null, began);
    loop {
        let operations = read(&world, "/v1/operations").await;
        let vms: List<Vm> = serde_json::from_value(read(&world, "/v1/vms").await).unwrap();
        let busy = vms.items.iter().filter(|vm| vm.status.lock.is_some());
        let busy = busy.count();
        if busy == 0 {
            return;
        }
        if operations != seen.0 {
            seen = (operations, Instant::now());
        }
        let stuck = seen.1.elapsed() > Duration::from_secs(20)
            || began.elapsed() > Duration::from_secs(300);
        assert!(!stuck, "{busy} VMs are still locked");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The host does one thing after the other, so every question waits for what all others ask.
#[tokio::test(flavor = "multi_thread")]
async fn a_list_asks_the_host_about_all_vms_at_once() {
    const VMS: usize = 12;
    let world = World::new().await;
    for n in 0..VMS {
        world.vm(&format!("vm{n}")).await;
    }
    let before = world.host.requests().len();
    let list: List<Vm> = serde_json::from_value(read(&world, "/v1/vms").await).unwrap();
    let asked = world.host.requests().len() - before;
    assert_eq!(list.items.len(), VMS);
    // The node looks at its VMs by itself, too.
    assert!(asked < VMS, "{asked}");
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_follows_events_does_not_ask_the_host_about_each() {
    const VMS: usize = 12;
    let world = World::new().await;
    for n in 0..VMS {
        world.vm(&format!("vm{n}")).await;
    }
    let before = world.host.requests().len();
    let watch = request("GET", "/v1/events?since=0", &Value::Null).map(Full::new);
    let reply = send(world.connect(root()), watch).await.unwrap();
    let mut body = reply.into_body();
    let mut text = Vec::new();
    let done = async {
        while text.windows(9).filter(|part| part == b"succeeded").count() < VMS {
            let frame = body.frame().await.unwrap().unwrap();
            text.extend_from_slice(&frame.into_data().unwrap());
        }
    };
    timeout(Duration::from_secs(30), done).await.unwrap();
    let asked = world.host.requests().len() - before;
    // The node looks at its VMs by itself, too.
    assert!(asked < VMS, "{asked}");
}

#[tokio::test(flavor = "multi_thread")]
async fn events_can_be_followed_while_the_host_does_not_answer() {
    let world = World::new().await;
    world.vm("web").await;
    let is_look =
        |request: &HostRequest| matches!(request, HostRequest::Core(CoreRequest::UnitStates));
    // Also for the looks of the node itself.
    for _ in 0..50 {
        let restarts = HostRefusal::new(RefusalKind::Io, "it restarts");
        world.host.refuse_next(is_look, restarts);
    }
    let watch = request("GET", "/v1/events?since=0", &Value::Null).map(Full::new);
    let reply = send(world.connect(root()), watch).await.unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    let frame = timeout(Duration::from_secs(10), reply.into_body().frame()).await;
    let line = frame.unwrap().unwrap().unwrap().into_data().unwrap();
    let event: Value = serde_json::from_slice(&line).unwrap();
    assert_eq!(event["name"], "web");
}

/// roostd waits for the answers that it has begun before it ends.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_who_follows_events_keeps_roostd_from_ending() {
    let world = World::new().await;
    let watch = request("GET", "/v1/events", &Value::Null).map(Full::new);
    let reply = send(world.connect(root()), watch).await.unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    world.deps.late.leave();
    let rest = timeout(Duration::from_secs(4), reply.into_body().collect()).await;
    assert_eq!(rest.unwrap().unwrap().to_bytes(), "");
}

/// A client that asks for a version and gets a change anyway would overwrite what it never saw.
#[tokio::test(flavor = "multi_thread")]
async fn a_version_is_compared_or_refused() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let changes = OPS.iter().filter(|spec| {
        spec.method != Method::Get
            && matches!(
                spec.auth,
                AuthKind::LocalAdmin | AuthKind::Node | AuthKind::Principal
            )
    });
    for spec in changes {
        let caller = if spec.auth == AuthKind::Node {
            Caller::Node
        } else {
            Caller::Root
        };
        let mut request = world.call(spec, &web);
        let stale = "\"7-7\"".parse().unwrap();
        request.headers_mut().insert(IF_MATCH, stale);
        let answer = world.ask(caller, spec, request).await;
        let expected = match answer.status {
            // What only a guest has.
            StatusCode::FORBIDDEN => true,
            // Nobody can change what does not exist.
            StatusCode::NOT_FOUND | StatusCode::PRECONDITION_FAILED => spec.takes_version(),
            StatusCode::BAD_REQUEST => {
                answer
                    .body
                    .to_string()
                    .contains("cannot depend on a version")
                    && !spec.takes_version()
            }
            // A Mac without a working image helper refuses intake before checking the version.
            #[cfg(target_os = "macos")]
            StatusCode::SERVICE_UNAVAILABLE => {
                [ops::IMAGE_PUT.spec.id, ops::IMAGE_IMPORT.spec.id].contains(&spec.id)
                    && code(&answer.body) == Some(ProblemCode::Unavailable)
                    && answer.body["detail"] == "image isolation is unavailable on this node"
            }
            _ => is_unwritten(&answer),
        };
        assert!(expected, "{}: {} {}", spec.id, answer.status, answer.body);
    }
    let after = world.idle(&web).await;
    assert_eq!(after.metadata.generation, web.metadata.generation);
}

#[tokio::test]
async fn whoever_takes_settings_from_their_manager_may_override() {
    let world = World::new().await;
    *world.fleet.settings_manager.lock().unwrap() = Some("tofu".parse().unwrap());
    let role = RoleSpec {
        privileges: [Privilege::NodeRead, Privilege::NodeModify].into(),
        ..RoleSpec::default()
    };
    world.fleet.put("tuner", &PolicySpec::Role(role));
    world
        .fleet
        .put("oscar-tunes", &acl("/", user("oscar"), "tuner"));
    let ask = async |caller, manager: Option<&str>, query: &str| {
        let path = format!("/v1/nodes/{}/settings{query}", world.me());
        let mut request = request("PUT", &path, &json!({ "spec": {} }));
        if let Some(manager) = manager {
            (request.headers_mut()).insert(MANAGER_HEADER, manager.parse().unwrap());
        }
        let answer = world
            .ask(caller, ops::NODE_SETTINGS_PUT.spec, request)
            .await;
        code(&answer.body)
    };
    let written = Some(ProblemCode::NotImplemented);
    let of_another = Some(ProblemCode::ManagedByOther);
    let tuner = Caller::ForeignOperator;
    for (caller, manager, query, expected) in [
        (tuner, Some("tofu"), "", written),
        (tuner, None, "", of_another),
        (tuner, None, "?force=true", of_another),
        (tuner, Some("hand"), "?force=true", of_another),
        (Caller::Admin, None, "", of_another),
        (Caller::Admin, None, "?force=true", written),
    ] {
        let answer = ask(caller, manager, query).await;
        assert_eq!(answer, expected, "{caller:?} {manager:?} {query}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_managed_vm_is_changed_in_the_name_of_its_manager() {
    let world = World::new().await;
    // An admin could override the manager.
    let entry = acl("/projects/lab", user("oscar"), "operator");
    world.fleet.put("oscar-lab", &entry);
    let of = |manager: Option<&str>, method: &str, path: &str, body: &Value| {
        let mut request = request(method, path, body);
        if let Some(manager) = manager {
            let headers = request.headers_mut();
            headers.insert(MANAGER_HEADER, manager.parse().unwrap());
        }
        request
    };
    let id = VmId::new(world.deps.clock.now(), rand::random());
    let create = json!({ "id": id, "name": "web", "project": "lab", "spec": {
        "nics": {}, "protected": false,
    } });
    let made = of(Some("tofu"), "POST", "/v1/vms", &create);
    let made = world.send(root(), made).await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
    let web = world.vm_named("web").await;
    let path = format!("/v1/vms/{id}");
    for (op, path, body) in [
        (
            ops::VM_PATCH.spec,
            path.clone(),
            json!({ "labels": { "is": "new" } }),
        ),
        (ops::VM_PUT.spec, path.clone(), json!({ "spec": web.spec })),
        (
            ops::VM_RENAME.spec,
            format!("{path}/rename"),
            json!({ "name": "db" }),
        ),
        (
            ops::VM_DELETE.spec,
            format!("{path}?force=true"),
            Value::Null,
        ),
    ] {
        for manager in [None, Some("hand"), Some("tofu")] {
            world.idle(&web).await;
            let change = of(manager, op.method.key(), &path, &body);
            let answer = world.ask(Caller::ForeignOperator, op, change).await;
            let (status, body) = (answer.status, answer.body);
            let refused = match manager {
                // The service refuses this one, after the caller was allowed to ask.
                Some("tofu") if op.id == "vm.rename" => Some("tofu manages this VM"),
                Some("tofu") => None,
                _ => Some("another manager looks after this object"),
            };
            let Some(refused) = refused else {
                assert!(status.is_success(), "{}: {status} {body}", op.id);
                continue;
            };
            assert_eq!(code(&body), Some(ProblemCode::ManagedByOther), "{body}");
            let detail = body["detail"].as_str().unwrap();
            assert!(
                detail.starts_with(refused),
                "{} {manager:?}: {detail}",
                op.id
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_service_makes_a_vm_in_its_own_name() {
    let world = World::new().await;
    let role = RoleSpec {
        privileges: [Privilege::VmCreate, Privilege::VmPersist].into(),
        ..RoleSpec::default()
    };
    world.fleet.put("maker", &PolicySpec::Role(role));
    let entry = acl("/projects/lab", user("oscar"), "maker");
    world.fleet.put("oscar-lab", &entry);
    let service = Manager::on(name("nix"), world.me()).to_string();
    for (manager, expected) in [
        ("tofu", StatusCode::ACCEPTED),
        (&service, StatusCode::FORBIDDEN),
    ] {
        let id = VmId::new(world.deps.clock.now(), rand::random());
        let create = json!({
            "id": id, "name": "web", "project": "lab", "spec": { "nics": {} },
        });
        let mut create = request("POST", "/v1/vms", &create);
        let headers = create.headers_mut();
        headers.insert(MANAGER_HEADER, manager.parse().unwrap());
        let oscar = Caller::ForeignOperator;
        let answer = world.ask(oscar, ops::VM_CREATE.spec, create).await;
        assert_eq!(answer.status, expected, "{manager}: {}", answer.body);
    }
}
