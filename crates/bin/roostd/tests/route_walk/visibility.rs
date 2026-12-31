//! What somebody hears about things that are none of their business.

use std::collections::BTreeSet;

use http::StatusCode;
use roost_api::{
    COLLECTIONS, List, Method, OPS, OpScope, OpSpec, Operation, Verdict, Vm, VmCreated, ops,
};
use roost_auth::{DenyCode, PolicyKind, PolicySpec, Principal, Privilege, RoleSpec};
use roost_fleet_core::RosterOp;
use roost_service::{FleetService as _, testing::key};
use roost_types::{BackupId, UnixMillis, VmId};
use serde_json::{Value, json};

use crate::{
    asks_who, is_list,
    world::{
        ATTIC, BACKUP, Caller, SECRET, World, acl, apart_from_idle, is_unwritten, name, request,
        root, user,
    },
};

/// The answer without what every answer has of its own.
fn text(mut body: Value) -> String {
    body.as_object_mut().unwrap().remove("requestId");
    body.to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_foreign_object_looks_like_none() {
    let world = World::new().await;
    let web = world.vm("web").await;
    world.fleet.put(
        "secret",
        &PolicySpec::Grant {
            spec: Box::new(serde_json::from_value(json!({ "project": "lab" })).unwrap()),
            resolved: roost_auth::GrantResolved {
                creator: roost_auth::Creator::User(world.fleet.unique(PolicyKind::User, "alice")),
                bound: [].into(),
                images: [].into(),
            },
        },
    );
    let id = &web.metadata.id;
    let guess = "01900000-0000-7000-8000-00000000abcd";
    let mut pairs = Vec::new();
    for spec in roost_api::OPS.iter() {
        let about_a_vm = spec.path_params.contains(&"vm") && spec.scope != OpScope::Local;
        if about_a_vm || spec.id == "vm.locate" {
            let of = |vm: &str| {
                let request = world.call(spec, &web);
                let path = request.uri().to_string().replace(id.as_str(), vm);
                let (mut parts, body) = request.into_parts();
                parts.uri = path.parse().unwrap();
                http::Request::from_parts(parts, body)
            };
            pairs.push((
                *spec,
                of(id),
                of(guess),
                vec![(id.clone(), guess.to_owned())],
            ));
            // By name in a project that the caller may not see into.
            let path = |vm: &str| {
                let path = world.call(spec, &web).uri().to_string();
                let more = if path.contains('?') { '&' } else { '?' };
                format!("{}{more}project=lab", path.replace(id.as_str(), vm))
            };
            let of = |vm: &str| {
                let (mut parts, body) = world.call(spec, &web).into_parts();
                parts.uri = path(vm).parse().unwrap();
                http::Request::from_parts(parts, body)
            };
            pairs.push((
                *spec,
                of("web"),
                of("other"),
                vec![("web".into(), "other".into())],
            ));
        }
    }
    for op in [ops::GRANT_GET.spec, ops::GRANT_DELETE.spec] {
        let of = |grant| {
            request(
                op.method.key(),
                &format!("/v1/access/grants/{grant}"),
                &Value::Null,
            )
        };
        pairs.push((
            op,
            of("secret"),
            of("absent"),
            vec![("secret".into(), "absent".into())],
        ));
    }
    for (spec, exists, absent, names) in pairs {
        for caller in [Caller::ForeignOperator, Caller::Node] {
            let there = world.ask(caller, spec, exists.clone()).await;
            let not = world.ask(caller, spec, absent.clone()).await;
            assert_eq!(
                there.status,
                StatusCode::FORBIDDEN,
                "{} {}",
                spec.id,
                there.body
            );
            assert_eq!(
                not.status,
                StatusCode::FORBIDDEN,
                "{} {}",
                spec.id,
                not.body
            );
            let mut there = text(there.body);
            for (from, to) in &names {
                there = there.replace(from, to);
            }
            assert_eq!(there, text(not.body), "{caller:?} {}", spec.id);
        }
        // Whoever may look is told.
        let not = world.ask(Caller::Admin, spec, absent).await;
        assert_eq!(
            not.status,
            StatusCode::NOT_FOUND,
            "{} {}",
            spec.id,
            not.body
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_forgets_the_project_hears_which_one_counted() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let hint = async |path: &str| {
        let get = request("GET", path, &Value::Null);
        let answer = world.ask(Caller::ForeignOperator, ops::VM_GET.spec, get);
        let answer = answer.await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
        answer.body["hint"].as_str().map(str::to_owned)
    };
    for vm in ["web", "none"] {
        let said = hint(&format!("/v1/vms/{vm}")).await.unwrap();
        assert!(said.contains("in the project default"), "{said}");
        assert_eq!(hint(&format!("/v1/vms/{vm}?project=lab")).await, None);
    }
    let by_id = format!("/v1/vms/{}", web.metadata.id);
    assert_eq!(hint(&by_id).await, None);
}

/// Its VMs still run, and its administrator still looks after them.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_was_removed_tells_how_its_operations_end() {
    let world = World::new().await;
    let web = world.vm("web").await;
    world.fleet.move_home(world.attic);
    let node = world.me();
    world.fleet.apply(RosterOp::RemoveNode { node });
    let path = format!("/v1/vms/{}", web.metadata.id);
    let stop = request("POST", &format!("{path}/stop?force=true"), &Value::Null);
    let stop = world.send(root(), stop).await;
    assert_eq!(stop.status, StatusCode::ACCEPTED, "{}", stop.body);
    let id = stop.body["id"].as_str().unwrap();
    let path = format!("/v1/operations/{id}?node={node}");
    let asked = world.send(root(), request("GET", &path, &Value::Null));
    let asked = asked.await;
    assert_eq!(asked.status, StatusCode::OK, "{}", asked.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_list_has_only_what_the_caller_may_read() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let vms = async |caller| {
        let request = request("GET", "/v1/vms", &Value::Null);
        let answer = world.ask(caller, ops::VM_LIST.spec, request).await;
        assert_eq!(answer.status, StatusCode::OK, "{caller:?} {}", answer.body);
        serde_json::from_value::<List<Vm>>(answer.body)
            .unwrap()
            .items
    };
    let operations = async |caller| {
        let request = request("GET", "/v1/operations", &Value::Null);
        let answer = world.ask(caller, ops::OPERATION_LIST.spec, request).await;
        serde_json::from_value::<List<Operation>>(answer.body)
            .unwrap()
            .items
    };
    for (caller, sees) in [
        (Caller::Root, true),
        (Caller::Admin, true),
        (Caller::Viewer, true),
        (Caller::Ceiling, true),
        (Caller::ForeignOperator, false),
        (Caller::Service, true),
        (Caller::Node, false),
    ] {
        assert_eq!(vms(caller).await.len(), usize::from(sees), "{caller:?}");
        assert_eq!(operations(caller).await.is_empty(), !sees, "{caller:?}");
    }
    // User data is only for those who may log in.
    let path = format!("/v1/vms/{}", web.metadata.id);
    for (caller, sees) in [
        (Caller::Admin, true),
        (Caller::Keyless, false),
        (Caller::Viewer, false),
        (Caller::Ceiling, false),
        (Caller::LocalViewer, false),
    ] {
        let get = request("GET", &path, &Value::Null);
        let answer = world.ask(caller, ops::VM_GET.spec, get).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        assert_eq!(answer.body.to_string().contains(SECRET), sees, "{caller:?}");
        let listed = serde_json::to_string(&vms(caller).await).unwrap();
        assert_eq!(listed.contains(SECRET), sees, "{caller:?}");
    }
    // Another project than the one that is asked for.
    let request = request("GET", "/v1/vms?project=yard", &Value::Null);
    let answer = world.send(root(), request).await;
    assert_eq!(answer.body["items"], json!([]));
}

/// Everybody gets an answer from a list, so only what is in it can say too much.
#[tokio::test(flavor = "multi_thread")]
#[cfg(target_os = "linux")]
async fn a_list_shows_whoever_has_no_role_only_their_own_keys() {
    let world = World::new().await;
    let web = world.vm("web").await;
    world.fill_lists();
    for found in COLLECTIONS.iter() {
        world.send(root(), world.call(found.put, &web)).await;
    }
    world.fleet.apply(RosterOp::DeletePolicy {
        kind: PolicyKind::Acl,
        name: name("oscar"),
    });
    // They have no items, and tests of their own.
    let others = [ops::EVENT_WATCH.spec.id, ops::TELEMETRY_LIST.spec.id];
    for op in (OPS.iter()).filter(|op| is_list(op) && !others.contains(&op.id)) {
        let names = async |caller| {
            let answer = world.ask(caller, op, world.call(op, &web)).await;
            assert_eq!(answer.status, StatusCode::OK, "{op:?}: {}", answer.body);
            let items = answer.body["items"].as_array().unwrap().iter();
            let names = items.map(|item| item["metadata"]["name"].clone());
            names.collect::<Vec<_>>()
        };
        let all = names(Caller::Admin).await;
        assert!(!all.is_empty(), "`fill_lists` has nothing for {op:?}");
        let own: &[&str] = match op.id {
            "device.list" => &["oscar-laptop"],
            _ => &[],
        };
        assert_eq!(names(Caller::ForeignOperator).await, own, "{op:?}");
    }
}

/// An operation and a backup say on which node they are, but not what it is called. Another node is
/// asked only for whoever may ask this one.
#[tokio::test(flavor = "multi_thread")]
async fn a_name_of_a_node_is_like_no_name_for_whoever_may_not_read_nodes() {
    let world = World::new().await;
    let shop = world.vm_in("yard", "shop").await;
    let backup = BackupId::new(UnixMillis(7), [7; 10]);
    world.back_up(backup, Some("yard"));
    let list = request("GET", "/v1/operations?project=yard", &Value::Null);
    let operations = world.send(root(), list).await.body;
    let operation = operations["items"][0]["id"].as_str().unwrap();
    (world.fleet).put("oscar", &acl("/projects/yard", user("oscar"), "admin"));
    let names_one = |op: &OpSpec| op.path_params.contains(&"node") || op.id == "operation.get";
    for op in (OPS.iter()).filter(|op| asks_who(op) && names_one(op)) {
        let ask = async |caller, node: &str| {
            let call = world.call(op, &shop);
            let path = if op.id == "operation.get" {
                format!("/v1/operations/{operation}?node={node}")
            } else {
                let path = call.uri().to_string();
                let path = path.replace("/nodes/home", &format!("/nodes/{node}"));
                path.replace(BACKUP, &backup.to_string())
            };
            let body: Value = serde_json::from_slice(call.body()).unwrap_or_default();
            let asked = request(op.method.key(), &path, &body);
            world.ask(caller, op, asked).await
        };
        let oscar = Caller::ForeignOperator;
        let not = ask(oscar, "nowhere").await;
        assert_eq!(not.status, StatusCode::FORBIDDEN, "{op:?}: {}", not.body);
        let not = text(not.body);
        for node in ["home", "attic"] {
            let there = ask(oscar, node).await;
            assert_eq!(text(there.body), not, "{op:?} {node}");
        }
        // Whoever may read nodes is told.
        let not = ask(Caller::Admin, "nowhere").await;
        assert_eq!(not.status, StatusCode::NOT_FOUND, "{op:?}: {}", not.body);
    }
}

/// The node that has it would be asked in the name of whoever may not know that there is such a VM.
#[tokio::test(flavor = "multi_thread")]
async fn a_vm_of_another_node_looks_like_none() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let there = VmId::new(UnixMillis(1), [1; 10]);
    let record = world.record(there, name("db"), &key(ATTIC));
    world.fleet.records.lock().unwrap().push(record);
    let guess = VmId::new(UnixMillis(1), [2; 10]);
    for op in (OPS.iter()).filter(|op| asks_who(op) && op.path_params.contains(&"vm")) {
        let ask = async |caller, vm: VmId| {
            let (mut parts, body) = world.call(op, &web).into_parts();
            let path = parts.uri.to_string();
            let path = path.replace(&web.metadata.id, &vm.to_string());
            parts.uri = path.parse().unwrap();
            let asked = http::Request::from_parts(parts, body);
            world.ask(caller, op, asked).await
        };
        let refused = async |vm: VmId| {
            let answer = ask(Caller::ForeignOperator, vm).await;
            let (status, body) = (answer.status, answer.body);
            assert_eq!(status, StatusCode::FORBIDDEN, "{op:?}: {body}");
            text(body).replace(&vm.to_string(), "it")
        };
        assert_eq!(refused(there).await, refused(guess).await, "{op:?}");
        let forwarded = || std::mem::take(&mut *world.fleet.forwarded.lock().unwrap());
        assert!(forwarded().is_empty(), "{op:?}");
        // Whoever may know of it gets to its node, or hears which one it is if a signature is for this one.
        let admin = ask(Caller::Admin, there).await;
        let root = ask(Caller::Root, there).await;
        let nodes: Vec<_> = forwarded().iter().map(|request| request.node).collect();
        if op.id == ops::VM_LOCATE.spec.id {
            // Any node knows this.
            assert_eq!([admin.status, root.status], [StatusCode::OK; 2]);
            continue;
        }
        assert_eq!(admin.body["hint"], world.attic.to_string(), "{op:?}");
        assert_eq!(nodes, [world.attic], "{op:?}: {}", root.body);
    }
}

/// A role can cover one VM, and then nothing else of its project.
#[tokio::test(flavor = "multi_thread")]
async fn rights_on_one_vm_are_about_that_vm() {
    let world = World::new().await;
    let (web, db) = (world.vm("web").await, world.vm("db").await);
    let path = format!("/vms/{}", web.metadata.id);
    world
        .fleet
        .put("oscar-web", &acl(&path, user("oscar"), "viewer"));
    let get = async |vm: &Vm| {
        let call = world.call(ops::VM_GET.spec, vm);
        world
            .ask(Caller::ForeignOperator, ops::VM_GET.spec, call)
            .await
            .status
    };
    assert_eq!(get(&web).await, StatusCode::OK);
    assert_eq!(get(&db).await, StatusCode::FORBIDDEN);
    let start = world.call(ops::VM_START.spec, &web);
    let start = world
        .ask(Caller::ForeignOperator, ops::VM_START.spec, start)
        .await;
    assert_eq!(start.status, StatusCode::FORBIDDEN);
}

/// What a spec names has to be allowed as well.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_vm_needs_rights_on_all_that_it_uses() {
    let world = World::new().await;
    let create = async |spec: Value| {
        let id = roost_types::VmId::new(world.deps.clock.now(), rand::random());
        let body = json!({
            "id": id, "name": format!("vm-{}", rand::random::<u16>()), "project": "yard",
            "spec": spec,
        });
        let op = ops::VM_CREATE.spec;
        let answer = world.ask(
            Caller::ForeignOperator,
            op,
            request("POST", "/v1/vms", &body),
        );
        answer.await
    };
    let open = json!({ "nics": { "web": { "forwards": {
        "http": { "guestPort": 80, "hostAddress": "0.0.0.0" },
    } } } });
    let refused = create(open.clone()).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    // Rights in a project say nothing about the nodes and what they have.
    let here = json!({ "memory": { "mib": 128 }, "placement": { "target": { "node": "home" } } });
    let disk = json!({ "disks": { "root": { "source": "blank", "size": 1 } } });
    for needs_more in [here.clone(), disk] {
        let refused = create(needs_more).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    }
    world.fleet.put(
        "oscar-nodes",
        &acl("/nodes/home", user("oscar"), "operator"),
    );
    let made = create(here).await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
    let refused = create(open).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
}

/// The README tells people to give both roles to somebody who gets a project.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_uses_images_and_storage_and_changes_none() {
    let world = World::new().await;
    let entry = acl("/projects/lab", user("oscar"), "operator");
    world.fleet.put("oscar-lab", &entry);
    let oscar = Caller::ForeignOperator;
    let disk = json!({ "disks": { "root": { "source": "blank", "size": 1 } } });
    let refused = world.create_as(oscar, "one", &disk).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);

    (world.fleet).put("oscar-tenant", &acl("/", user("oscar"), "tenant"));
    let made = world.create_as(oscar, "one", &disk).await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
    let nothing = &Value::Null;
    let pool = json!({ "spec": { "path": "/srv/roost" } });
    let image = json!({ "spec": {
        "url": "https://example.net/x.img", "sha256": "0".repeat(64), "format": "raw",
    } });
    for (op, method, path, body, allowed) in [
        (ops::IMAGE_LIST.spec, "GET", "/v1/images", nothing, true),
        (
            ops::STORAGE_LIST.spec,
            "GET",
            "/v1/storage-pools",
            nothing,
            true,
        ),
        (
            ops::STORAGE_GET.spec,
            "GET",
            "/v1/storage-pools/default",
            nothing,
            true,
        ),
        (
            ops::STORAGE_PUT.spec,
            "PUT",
            "/v1/storage-pools/default",
            &pool,
            false,
        ),
        (
            ops::STORAGE_DELETE.spec,
            "DELETE",
            "/v1/storage-pools/default",
            nothing,
            false,
        ),
        (ops::IMAGE_PUT.spec, "PUT", "/v1/images/some", &image, false),
        (
            ops::IMAGE_DELETE.spec,
            "DELETE",
            "/v1/images/some",
            nothing,
            false,
        ),
        (ops::NODE_GET.spec, "GET", "/v1/nodes/home", nothing, false),
    ] {
        let answer = world.ask(oscar, op, request(method, path, body)).await;
        let is_refused = answer.status == StatusCode::FORBIDDEN;
        assert_eq!(!is_refused, allowed, "{path}: {}", answer.body);
    }
    // The role is for what is in no project, and says nothing about the projects of others.
    let web = world.vm_in("default", "web").await;
    let look = request("GET", &format!("/v1/vms/{}", web.metadata.id), nothing);
    let hidden = world.ask(oscar, ops::VM_GET.spec, look).await;
    assert_eq!(hidden.status, StatusCode::FORBIDDEN, "{}", hidden.body);
}

/// A limit is told to whoever could make a VM there, and to nobody else.
#[tokio::test(flavor = "multi_thread")]
async fn a_limit_of_a_project_is_no_news_for_others() {
    let world = World::new().await;
    let few = json!({ "vm": { "vcpus": 1 } });
    let settings = json!({ "projectLimits": { "lab": few, "yard": few } });
    let settings = PolicySpec::Settings(serde_json::from_value(settings).unwrap());
    world.fleet.put("fleet", &settings);
    for op in [ops::VM_CREATE.spec, ops::PLACEMENT_PLAN.spec] {
        for (project, status) in [
            ("lab", StatusCode::FORBIDDEN),
            ("yard", StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            let mut body = json!({ "project": project, "spec": { "cpu": { "vcpus": 2 } } });
            if op.id == "vm.create" {
                let id = roost_types::VmId::new(world.deps.clock.now(), rand::random());
                body["id"] = json!(id);
                body["name"] = json!("large");
            }
            let request = request("POST", op.path, &body);
            let answer = world.ask(Caller::ForeignOperator, op, request).await;
            assert_eq!(answer.status, status, "{} {}", op.id, answer.body);
            let is_told = answer
                .body
                .to_string()
                .contains("limits that the fleet has for the project");
            assert_eq!(is_told, project == "yard", "{}", answer.body);
        }
    }
}

/// Whoever got no answer sends the same request again, and by then there can be a limit.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_request_finds_its_vm_beyond_a_limit_that_came_since() {
    let world = World::new().await;
    let body = |name: &str| {
        let id = VmId::new(world.deps.clock.now(), rand::random());
        json!({ "id": id, "name": name, "spec": { "cpu": { "vcpus": 2 } } })
    };
    let ask = async |by: Caller, body: &Value| {
        let request = request("POST", "/v1/vms", body);
        world.ask(by, ops::VM_CREATE.spec, request).await
    };
    // One of them signs, and the node signs for the other.
    let made = [
        (Caller::Admin, body("signed")),
        (Caller::Root, body("unsigned")),
    ];
    for (by, body) in &made {
        let answer = ask(*by, body).await;
        assert_eq!(answer.status, StatusCode::ACCEPTED, "{}", answer.body);
    }
    let few = json!({ "limits": { "vm": { "vcpus": 1 } } });
    let few = PolicySpec::Settings(serde_json::from_value(few).unwrap());
    world.fleet.put("fleet", &few);
    for (by, made) in &made {
        let again = ask(*by, made).await;
        assert_eq!(again.status, StatusCode::ACCEPTED, "{}", again.body);
        assert_eq!(again.body["vm"]["metadata"]["id"], made["id"]);
        let new = ask(*by, &body("new")).await;
        assert_eq!(new.body["fields"][0]["code"], "over_limit", "{}", new.body);
    }
}

/// The policy that decides is the one of this moment.
#[tokio::test(flavor = "multi_thread")]
async fn a_right_ends_with_the_change_that_takes_it() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let get = async |caller| {
        let call = world.call(ops::VM_GET.spec, &web);
        world.ask(caller, ops::VM_GET.spec, call).await.status
    };
    assert_eq!(get(Caller::Viewer).await, StatusCode::OK);
    let delete = request("DELETE", "/v1/access/acl/vera", &Value::Null);
    let deleted = world.send(root(), delete).await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.body);
    assert_eq!(get(Caller::Viewer).await, StatusCode::FORBIDDEN);

    // A token does no more than its owner, and nothing once that one is disabled.
    assert_eq!(get(Caller::Token).await, StatusCode::OK);
    let disabled = json!({ "spec": { "disabled": true } });
    world.fleet.put(
        "alices-yard",
        &acl("/projects/yard", user("alice"), "viewer"),
    );
    world.fleet.apply(roost_fleet_core::RosterOp::DeletePolicy {
        kind: roost_auth::PolicyKind::Acl,
        name: name("alice"),
    });
    assert_eq!(get(Caller::Token).await, StatusCode::FORBIDDEN);
    world.fleet.put("alice", &acl("/", user("alice"), "admin"));
    assert_eq!(get(Caller::Token).await, StatusCode::OK);
    world.fleet.put("oscar", &acl("/", user("oscar"), "admin"));
    let put = request("PUT", "/v1/access/users/alice", &disabled);
    let put = world.send(root(), put).await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.body);
    for caller in [Caller::Token, Caller::Admin, Caller::Ceiling] {
        assert_eq!(get(caller).await, StatusCode::FORBIDDEN, "{caller:?}");
    }
}

/// The log says who did what, also when a service finds the reason to refuse.
#[tokio::test(flavor = "multi_thread")]
async fn every_decision_is_in_the_log() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let guest = world.guest_is(&web).await;
    let stop = world.call(ops::VM_STOP.spec, &web);
    let refused = world.ask(Caller::Viewer, ops::VM_STOP.spec, stop).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let start = world.call(ops::VM_START.spec, &web);
    let refused = world.send(guest, start).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    // The last administrator, whom only the service knows to be the last one.
    let last = request("DELETE", "/v1/access/acl/alice", &Value::Null);
    let refused = world.send(root(), last).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);

    let log = world.audit().await;
    let of = |op: &str| {
        let records = log.iter().filter(|record| record.op == op);
        records.collect::<Vec<_>>()
    };
    let create = of("vm.create");
    assert!(matches!(create[0].verdict, Verdict::Allow { .. }));
    assert_eq!(create[0].target, "/projects/lab");
    assert!(matches!(
        create[0].principal,
        Some(Principal::LocalAdmin { uid: 0, .. })
    ));
    let stop = of("vm.stop");
    let [stop] = stop[..] else {
        panic!("{stop:?}");
    };
    assert_eq!(
        stop.verdict,
        Verdict::Deny {
            code: DenyCode::NoRole
        }
    );
    assert!(stop.target.contains(&web.metadata.id));
    assert!(stop.proof.is_some());
    let Some(Principal::User { user, .. }) = &stop.principal else {
        panic!("{stop:?}");
    };
    assert_eq!(user.as_str(), "vera");
    let start = of("vm.start");
    let Some(Principal::Workload(who)) = &start[0].principal else {
        panic!("{start:?}");
    };
    // The chain says who made the guest.
    assert_eq!(who.vm.to_string(), web.metadata.id);
    let last = of("acl.delete");
    let [allowed, refused] = last[..] else {
        panic!("{last:?}");
    };
    assert!(matches!(allowed.verdict, Verdict::Allow { .. }));
    let Verdict::Refused { reason } = &refused.verdict else {
        panic!("{refused:?}");
    };
    assert!(reason.contains("administer"), "{reason}");
    assert!(
        world
            .fleet
            .roster()
            .policy()
            .acl
            .contains_key(&name("alice"))
    );
}

/// Whoever may do everything except look at an object may not change it either: the answer has the
/// object.
#[tokio::test(flavor = "multi_thread")]
async fn no_object_is_shown_to_whoever_changes_it() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let oscar = Caller::ForeignOperator;
    let may_all_but = |missing: Option<Privilege>| {
        let all = Privilege::ALL.iter().copied();
        let fits = |privilege: &Privilege| privilege.fits_a_role() && Some(*privilege) != missing;
        let role = RoleSpec {
            privileges: all.filter(fits).collect(),
            ..RoleSpec::default()
        };
        world.fleet.put("most", &PolicySpec::Role(role));
    };
    may_all_but(None);
    world.fleet.put("most", &acl("/", user("oscar"), "most"));
    let changes = OPS.iter().filter_map(|op| Some((*op, op.reads()?)));
    let mut kinds = BTreeSet::new();
    for (op, read) in changes {
        kinds.insert(op.target.to_string());
        may_all_but(Some(read));
        for dry_run in [false, true] {
            let mut change = world.call(op, &web);
            if dry_run && op.method == Method::Put {
                let uri = change.uri().to_string();
                let and = if uri.contains('?') { '&' } else { '?' };
                *change.uri_mut() = format!("{uri}{and}dryRun=true").parse().unwrap();
            }
            let refused = world.ask(oscar, op, change).await;
            assert_eq!(refused.status, StatusCode::FORBIDDEN, "{op:?}");
            let detail = refused.body["detail"].as_str().unwrap();
            assert!(detail.starts_with(read.key()), "{op:?}: {detail}");
        }
        may_all_but(None);
        let done = world.ask(oscar, op, world.call(op, &web)).await;
        assert!(
            done.status != StatusCode::FORBIDDEN || is_unwritten(&done),
            "{op:?}: {}",
            done.body
        );
    }
    assert_eq!(kinds.len(), 11, "{kinds:?}");
}

/// The answer to a change has the whole VM, and so has what is wrong with a changed spec.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_shows_no_more_than_a_look() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let may = |more: &[Privilege]| {
        let privileges = [Privilege::VmConfigure, Privilege::VmUnlock];
        let role = RoleSpec {
            privileges: privileges.iter().chain(more).copied().collect(),
            ..RoleSpec::default()
        };
        world.fleet.put("changer", &PolicySpec::Role(role));
    };
    may(&[]);
    let entry = acl("/projects/lab", user("oscar"), "changer");
    world.fleet.put("oscar-lab", &entry);
    let of_vm = format!("/v1/vms/{}", web.metadata.id);
    let changes = async || {
        let spec = json!({ "spec": { "memory": { "mib": 128 } } });
        // Together with the user data that is there, this is no spec.
        let clash = json!({ "spec": { "cloudInit": { "user": "oscar" } } });
        let mut answers = Vec::new();
        for (op, path, body) in [
            (ops::VM_PATCH.spec, of_vm.clone(), json!({})),
            (ops::VM_PATCH.spec, format!("{of_vm}?dryRun=true"), clash),
            (
                ops::VM_PATCH.spec,
                "/v1/vms/web?project=lab&dryRun=true".to_owned(),
                json!({}),
            ),
            (
                ops::VM_PATCH.spec,
                format!("{of_vm}?release=true"),
                json!({}),
            ),
            (ops::VM_PUT.spec, format!("{of_vm}?release=true"), spec),
            (ops::VM_UNLOCK.spec, format!("{of_vm}/unlock"), Value::Null),
        ] {
            let change = request(op.method.key(), &path, &body);
            answers.push(world.ask(Caller::ForeignOperator, op, change).await);
        }
        answers
    };
    for answer in changes().await {
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
        let detail = answer.body["detail"].as_str().unwrap();
        assert!(detail.contains("vm.read"), "{detail}");
    }
    let after = world.idle(&web).await;
    assert_eq!(apart_from_idle(after), apart_from_idle(web));
    may(&[Privilege::VmRead]);
    let answers = changes().await.into_iter();
    let allowed: Vec<_> = answers.map(|answer| answer.status.as_u16()).collect();
    assert_eq!(allowed, [200, 422, 200, 200, 200, 200]);
}

/// Whoever may make VMs, but not read them, could otherwise repeat an old request to see what others
/// have made of his VM since.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_request_shows_no_more_than_a_look() {
    let world = World::new().await;
    // He is an operator in `yard`.
    let oscar = Caller::ForeignOperator;
    let maker = |more: &[Privilege]| {
        let privileges = [
            Privilege::VmCreate,
            Privilege::VmPersist,
            Privilege::NetworkUse,
        ];
        let role = RoleSpec {
            privileges: privileges.iter().chain(more).copied().collect(),
            ..RoleSpec::default()
        };
        world.fleet.put("maker", &PolicySpec::Role(role));
    };
    maker(&[]);
    let entry = acl("/projects/lab", user("oscar"), "maker");
    world.fleet.put("oscar-lab", &entry);
    let source = world.vm_in("yard", "source").await;
    let path = format!("/v1/vms/{}", source.metadata.id);
    let stop = request("POST", &format!("{path}/stop?force=true"), &Value::Null);
    let stop = world.send(root(), stop).await;
    assert_eq!(stop.status, StatusCode::ACCEPTED, "{}", stop.body);
    world.idle(&source).await;

    let labels = json!({ "made": "by-oscar" });
    let id = || VmId::new(world.deps.clock.now(), rand::random());
    let new = json!({
        "id": id(), "name": "new", "project": "lab", "labels": labels,
        "spec": { "cloudInit": { "userData": "password: of-oscar" } },
    });
    let copy = json!({ "id": id(), "name": "copy", "project": "lab", "labels": labels });
    let clone = format!("{path}/clone");
    for (op, path, body) in [
        (ops::VM_CREATE.spec, "/v1/vms", new),
        (ops::VM_CLONE.spec, clone.as_str(), copy),
    ] {
        let ask = async || {
            let answer = world.ask(oscar, op, request("POST", path, &body)).await;
            assert_eq!(answer.status, StatusCode::ACCEPTED, "{}", answer.body);
            serde_json::from_value::<VmCreated>(answer.body).unwrap()
        };
        let made = ask().await;
        assert_eq!(made.vm.metadata.id, body["id"]);
        assert_eq!(json!(made.vm.metadata.labels), labels);
        // From this, `roost` knows that the node leaves something out.
        assert_eq!(made.vm.metadata.resource_version, "");
        world.idle(&made.vm).await;
        let theirs = json!({ "labels": { "is": "theirs" }, "spec": { "cloudInit": {
            "hostname": "theirs", "userData": "password: only-for-lab",
        } } });
        let of_vm = format!("/v1/vms/{}", made.vm.metadata.id);
        let patch = request("PATCH", &of_vm, &theirs);
        let patched = world.send(root(), patch).await;
        assert_eq!(patched.status, StatusCode::OK, "{}", patched.body);
        let get = request("GET", &of_vm, &Value::Null);
        let get = world.ask(oscar, ops::VM_GET.spec, get).await;
        assert_eq!(get.status, StatusCode::FORBIDDEN, "{}", get.body);
        assert_eq!(ask().await.vm, made.vm);

        // With each right he sees what a look at the VM would show.
        maker(&[Privilege::VmRead]);
        let seen = ask().await.vm;
        assert_ne!(seen.metadata.resource_version, "");
        let cloud_init = seen.spec.cloud_init.unwrap();
        assert_eq!(
            (cloud_init.hostname, cloud_init.user_data),
            (Some("theirs".into()), None)
        );
        maker(&[Privilege::VmRead, Privilege::VmCredentials]);
        let seen = ask().await.vm.spec.cloud_init.unwrap();
        assert_eq!(seen.user_data.unwrap(), "password: only-for-lab");
        maker(&[]);
    }
}

#[tokio::test]
async fn shared_host_samples_are_filtered_for_every_caller_and_project() {
    let world = World::new().await;
    let vm = world.vm("probe").await;
    let spec = roost_api::ops::TELEMETRY_LIST.spec;
    for (caller, project, host, visible) in [
        (Caller::Root, "lab", true, true),
        (Caller::ForeignOperator, "lab", false, false),
        (Caller::Viewer, "yard", true, false),
        (Caller::Viewer, "lab", true, true),
    ] {
        let path = format!("/v1/telemetry?project={project}");
        let answer = world
            .ask(
                caller,
                spec,
                request("GET", &path, &serde_json::Value::Null),
            )
            .await;
        assert_eq!(answer.status, http::StatusCode::OK);
        assert_eq!(answer.body["host"].is_object(), host);
        assert_eq!(answer.body["vms"][&vm.metadata.id].is_object(), visible);
    }
}
