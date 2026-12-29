//! Whoever is slow, silent or behind keeps nobody waiting, and nothing of theirs gets lost.

use std::time::Duration;

use http::{Request, StatusCode};
use http_body_util::{BodyExt as _, StreamBody};
use hyper::body::Frame;
use roost_api::{
    AuditRecord, AuthKind, Grant, List, MANAGER_HEADER, OPS, PeerKind, ProblemCode, Verdict, ops,
};
use roost_auth::{
    BuiltinRole, Creator, GrantResolved, PolicyKind, PolicySpec, Principal, Privilege, RoleSpec,
};
use roost_service::{FanoutReply, testing::key};
use roost_types::{NodeId, UnixMillis, VmId};
use serde_json::{Value, json};
use tokio::time::{Instant, timeout};

use crate::world::{ATTIC, Caller, World, acl, code, name, request, root, stranger, user};

/// It would hold one of the few requests that an account may have running.
#[tokio::test]
async fn a_body_that_never_ends_is_given_up() {
    let world = World::new().await;
    // From here on, time passes as soon as everybody waits for it.
    tokio::time::pause();
    let started = Instant::now();
    let first = futures_util::stream::once(async { Ok(Frame::data(bytes::Bytes::from("{"))) });
    let rest = futures_util::stream::pending::<Result<_, std::convert::Infallible>>();
    let body = StreamBody::new(futures_util::StreamExt::chain(first, rest)).boxed_unsync();
    let request = Request::post("/v1/vms").body(body).unwrap();
    let reply = roost_transport::send(world.connect(root()), request).await;
    assert_eq!(reply.unwrap().status(), StatusCode::BAD_REQUEST);
    let took = started.elapsed();
    assert!((29..32).contains(&took.as_secs()), "{took:?}");
}

fn grant(world: &World, bound: VmId, node: NodeId) -> PolicySpec {
    PolicySpec::Grant {
        spec: Box::new(
            serde_json::from_value(json!({ "project": "lab", "bind": [bound] })).unwrap(),
        ),
        resolved: GrantResolved {
            creator: Creator::User(world.fleet.unique(PolicyKind::User, "alice")),
            bound: [(bound, node)].into(),
            images: [].into(),
        },
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grant_names_its_vms_as_far_as_somebody_says_and_the_caller_may_know() {
    let world = World::new().await;
    let porter = RoleSpec {
        privileges: [Privilege::GrantRead].into(),
        ..RoleSpec::default()
    };
    world.fleet.put("porter", &PolicySpec::Role(porter));
    let porter = acl("/projects/lab", user("oscar"), "porter");
    world.fleet.put("porter", &porter);
    let count: usize = 5;
    for n in 0..count {
        let vm = world.vm(&format!("web{n}")).await;
        let id = vm.metadata.id.parse().unwrap();
        let grant = grant(&world, id, world.me());
        world.fleet.put(&format!("g{n}"), &grant);
        let record = world.record(id, vm.metadata.name, &*world.deps.node.signer);
        world.fleet.records.lock().unwrap().push(record);
    }

    let names = async |caller| {
        let op = ops::GRANT_LIST.spec;
        let request = request("GET", "/v1/access/grants", &Value::Null);
        let answer = world.ask(caller, op, request).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        let list: List<Grant> = serde_json::from_value(answer.body).unwrap();
        assert_eq!(list.items.len(), count);
        let bound = list.items.into_iter().flat_map(|grant| grant.status.bound);
        let names = bound.filter_map(|vm| vm.name).map(|name| name.to_string());
        names.collect::<Vec<_>>()
    };
    let all: Vec<_> = (0..count).map(|n| format!("web{n}")).collect();
    assert_eq!(names(Caller::Viewer).await, all);
    assert!(names(Caller::ForeignOperator).await.is_empty());

    // However many VMs nobody finds, the answer comes at one time.
    world.fleet.silent.send_replace(true);
    let started = Instant::now();
    assert!(names(Caller::Viewer).await.is_empty());
    let took = started.elapsed();
    assert!(took < Duration::from_secs(5), "{took:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_that_another_node_has_too_is_no_name() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let elsewhere = VmId::new(UnixMillis(1), [1; 10]);
    let record = world.record(elsewhere, name("web"), &*world.deps.node.signer);
    world.fleet.records.lock().unwrap().push(record);
    let id = &web.metadata.id;
    let delete = |vm: &str| {
        let path = format!("/v1/vms/{vm}?project=lab&force=true");
        request("DELETE", &path, &Value::Null)
    };
    // Whoever looks, logs in to what it has seen, or copies it.
    let about_a_vm = OPS
        .iter()
        .filter(|spec| spec.path_params.contains(&"vm") && spec.auth != AuthKind::Node);
    let mut asked = 0;
    for spec in about_a_vm {
        let mut request = world.call(spec, &web);
        let by_name = request.uri().to_string().replace(id, "web");
        let query = if by_name.contains('?') { "&" } else { "?" };
        *request.uri_mut() = format!("{by_name}{query}project=lab").parse().unwrap();
        let twice = world.send(root(), request).await;
        let code = code(&twice.body);
        assert_eq!(
            code,
            Some(ProblemCode::ClaimedTwice),
            "{}: {}",
            spec.id,
            twice.body
        );
        asked += 1;
    }
    assert!(asked > 10, "{asked}");
    let look = |vm: &str| request("GET", &format!("/v1/vms/{vm}?project=lab"), &Value::Null);
    assert_eq!(
        world.send(root(), look(id)).await.body["metadata"]["id"],
        *id
    );

    // Whoever may do nothing to it hears nothing of the other one.
    let locate = request("GET", "/v1/vms/web/record?project=lab", &Value::Null);
    for (op, asked) in [
        (ops::VM_DELETE.spec, delete("web")),
        (ops::VM_LOCATE.spec, locate),
    ] {
        let denied = world.ask(Caller::ForeignOperator, op, asked).await;
        assert_eq!(denied.status, StatusCode::FORBIDDEN, "{}", denied.body);
    }
    let deleted = world.send(root(), delete(id)).await;
    assert_eq!(deleted.status, StatusCode::ACCEPTED, "{}", deleted.body);
}

/// Its manager may have asked any node of the fleet for it. Another manager may have the same name,
/// like the configuration of every NixOS node, so the spec has to say that it means this VM.
#[tokio::test(flavor = "multi_thread")]
async fn the_node_with_a_vm_decides_about_its_manager() {
    let world = World::new().await;
    let elsewhere = VmId::new(UnixMillis(1), [1; 10]);
    let record = world.record(elsewhere, name("web"), &key(ATTIC));
    world.fleet.records.lock().unwrap().push(record);
    let put = async |spec: Value| {
        world.fleet.forwarded.lock().unwrap().clear();
        let body = json!({ "spec": spec });
        let mut put = request("PUT", "/v1/vms/web?project=lab", &body);
        (put.headers_mut()).insert(MANAGER_HEADER, "tofu".parse().unwrap());
        let answer = world.send(root(), put).await;
        let forwarded = world.fleet.forwarded.lock().unwrap();
        let nodes: Vec<_> = forwarded.iter().map(|request| request.node).collect();
        (nodes, code(&answer.body), answer.body["hint"].to_string())
    };
    let there = json!({ "target": { "node": "attic" } });
    assert_eq!(put(json!({ "placement": there })).await.0, [world.attic]);
    for placement in [
        json!({}),
        json!({ "target": { "node": "home" } }),
        json!({ "require": { "notOn": ["cellar"] } }),
        json!({ "target": { "node": "attic" }, "require": { "arch": "aarch64" } }),
    ] {
        let (nodes, code, hint) = put(json!({ "placement": placement })).await;
        assert!(nodes.is_empty(), "{placement}");
        assert_eq!(code, Some(ProblemCode::ExistsUnmanaged), "{placement}");
        assert!(hint.contains("is attic"), "{hint}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_name_must_be_free_and_takes_the_right_to_create() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let elsewhere = VmId::new(UnixMillis(1), [1; 10]);
    let record = world.record(elsewhere, name("db"), &key(ATTIC));
    world.fleet.records.lock().unwrap().push(record);
    let op = ops::VM_RENAME.spec;
    let path = format!("/v1/vms/{}/rename", web.metadata.id);
    let rename = async |caller, to: &str| {
        let request = request("POST", &path, &json!({ "name": to }));
        world.ask(caller, op, request).await
    };
    let taken = rename(Caller::Root, "db").await;
    assert_eq!(code(&taken.body), Some(ProblemCode::AlreadyExists));

    let mut keeper = RoleSpec {
        privileges: BuiltinRole::Operator.privileges(),
        ..RoleSpec::default()
    };
    keeper.privileges.remove(&Privilege::VmCreate);
    world.fleet.put("keeper", &PolicySpec::Role(keeper));
    let entry = acl("/projects/lab", user("oscar"), "keeper");
    world.fleet.put("oscar-lab", &entry);
    // Whether the name is free is only for whoever may take it.
    for to in ["shop", "db"] {
        let refused = rename(Caller::ForeignOperator, to).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    }

    let entry = acl("/projects/lab", user("oscar"), "operator");
    world.fleet.put("oscar-lab", &entry);
    let renamed = rename(Caller::ForeignOperator, "shop").await;
    assert_eq!(renamed.status, StatusCode::OK, "{}", renamed.body);
    assert_eq!(renamed.body["metadata"]["name"], "shop");
}

/// The nodes of its VMs may take seconds to answer, or never do.
#[tokio::test(flavor = "multi_thread")]
async fn a_grant_that_waits_for_other_nodes_delays_no_revocation() {
    let world = World::new().await;
    world.fleet.silent.send_replace(true);
    let grant = json!({ "spec": { "project": "lab", "bind": ["elsewhere"] } });
    let put = world.send(root(), request("PUT", "/v1/access/grants/g", &grant));
    let revoke = async {
        // By now the grant asks for its VM.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let path = "/v1/access/devices/oscar-laptop";
        let delete = world.send(root(), request("DELETE", path, &Value::Null));
        assert_eq!(delete.await.status, StatusCode::NO_CONTENT);
    };
    let revoke = timeout(Duration::from_secs(3), revoke);
    let (put, revoked) = tokio::join!(put, revoke);
    assert!(revoked.is_ok());
    assert_eq!(
        code(&put.body),
        Some(ProblemCode::Unreachable),
        "{}",
        put.body
    );
}

/// Nor does a project, which is deleted only when every node has answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_project_that_waits_for_other_nodes_delays_no_revocation() {
    let world = World::new().await;
    world.fleet.silent.send_replace(true);
    let path = "/v1/access/projects/yard";
    let delete = world.send(root(), request("DELETE", path, &Value::Null));
    let revoke = async {
        while world.fleet.asked_projects.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let path = "/v1/access/devices/oscar-laptop";
        let revoke = world.send(root(), request("DELETE", path, &Value::Null));
        let revoked = timeout(Duration::from_secs(3), revoke).await;
        world.fleet.silent.send_replace(false);
        revoked
    };
    let (deleted, revoked) = tokio::join!(delete, revoke);
    assert_eq!(revoked.unwrap().status, StatusCode::NO_CONTENT);
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.body);
}

/// Two records with the same time are on the same page, because the next one starts after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_of_the_audit_log_never_ends_between_records_of_one_time() {
    let world = World::new().await;
    let from = |node, at, op: &str| AuditRecord {
        at: UnixMillis(at),
        node,
        principal: None::<Principal>,
        op: op.to_owned(),
        target: String::new(),
        verdict: Verdict::Refused {
            reason: String::new(),
        },
        peer: PeerKind::Unknown,
        request_id: String::new(),
        proof: None,
        count: 1,
    };
    // Something from this node lies between both ends.
    world
        .send(stranger(), request("GET", "/v1/vms", &Value::Null))
        .await;
    const LATE: u64 = 1 << 45;
    let of_attic = [(1, "a"), (2, "b"), (2, "c"), (2, "d"), (3, "e")]
        .into_iter()
        .chain([
            (LATE, "v"),
            (LATE + 1, "w"),
            (LATE + 1, "x"),
            (LATE + 2, "y"),
        ]);
    let records: Vec<_> = of_attic
        .map(|(at, op)| from(world.attic, at, op))
        // A node speaks only for itself.
        .chain([from(world.me(), 2, "forged")])
        .collect();
    let page = async |query: &str| {
        let list = json!({ "items": records, "unreachable": [] });
        world.fleet.replies.lock().unwrap().push(FanoutReply {
            node: world.attic,
            name: name("attic"),
            reply: Ok(list),
        });
        let request = request("GET", &format!("/v1/audit?{query}"), &Value::Null);
        let answer = world.send(root(), request).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        let list: List<AuditRecord> = serde_json::from_value(answer.body).unwrap();
        let ops = list.items.into_iter().map(|record| record.op);
        ops.collect::<Vec<_>>().concat()
    };
    assert_eq!(page("since=0&limit=1").await, "a");
    assert_eq!(page("since=0&limit=2").await, "abcd");
    assert_eq!(page("since=0&limit=4").await, "abcd");
    assert_eq!(page("since=0&limit=5").await, "abcde");
    assert_eq!(page("limit=1").await, "y");
    assert_eq!(page("limit=2").await, "wxy");
    assert_eq!(page("limit=4").await, "vwxy");
}
