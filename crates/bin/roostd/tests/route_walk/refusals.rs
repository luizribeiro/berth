//! What a handler refuses by itself, although the caller has every right that the operation asks for.
//! The audit log has it like any other decision.

use http::StatusCode;
use roost_api::{AuditRecord, MANAGER_HEADER, OpSpec, Verdict, VmCreated, ops};
use roost_auth::{DenyCode, PolicyKind, PolicySpec, Privilege, RoleSpec, Subject};
use roost_fleet_core::InviteKind;
use roost_types::{Labels, VmId};
use serde_json::{Value, json};

use crate::world::{Answer, Caller, World, acl, is_unwritten, name, request, root, user};

async fn is_refused(world: &World, op: &OpSpec, answer: &Answer, code: DenyCode, why: &str) {
    assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
    let detail = answer.body["detail"].as_str().unwrap();
    assert!(detail.contains(why), "{detail}");
    // Equal refusals in quick succession share a record, which has the id of the first request.
    let expected = Verdict::Deny { code };
    let log = world.audit().await;
    let is_there = |record: &AuditRecord| record.op == op.id && record.verdict == expected;
    assert!(log.iter().any(is_there), "{log:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_but_a_guest_passes_a_grant_on() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let delegate = json!({ "delegate": { "privileges": ["vm.create"] } });
    let answer = world.change_as(Caller::Admin, &web, &delegate).await;
    let (op, why) = (ops::VM_PATCH.spec, "only a guest can pass a grant on");
    is_refused(&world, op, &answer, DenyCode::Escalation, why).await;
    assert_eq!(world.idle(&web).await.spec, web.spec);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_person_or_a_token_moves_a_vm() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let nix = Subject::Service {
        name: name("nix"),
        node: name("home"),
    };
    world.fleet.put("nix-admin", &acl("/", nix, "admin"));
    let path = format!("/v1/vms/{}/move", web.metadata.id);
    for cancel in [false, true] {
        let body = json!({ "to": world.attic, "cancel": cancel });
        let (op, ask) = (ops::VM_MOVE.spec, request("POST", &path, &body));
        let answer = world.ask(Caller::Service, op, ask).await;
        let why = "only a person or a token";
        is_refused(&world, op, &answer, DenyCode::NoRole, why).await;
    }
}

/// shows access.effective on any
/// refuses access.effective on any
#[tokio::test(flavor = "multi_thread")]
async fn whoever_cannot_read_the_policy_asks_only_about_themselves() {
    let world = World::new().await;
    let op = ops::ACCESS_EFFECTIVE.spec;
    let ask = |query: &str| {
        let path = format!("/v1/access/effective?path=/projects/lab{query}");
        request("GET", &path, &Value::Null)
    };
    let oscar = Caller::ForeignOperator;
    let own = world.ask(oscar, op, ask("")).await;
    assert_eq!(own.status, StatusCode::OK, "{}", own.body);
    // Whoever names an account asks about the policy, even if the account is his own.
    for named in ["&user=alice", "&user=oscar"] {
        let answer = world.ask(oscar, op, ask(named)).await;
        let why = "only somebody who may read the policy";
        is_refused(&world, op, &answer, DenyCode::NoRole, why).await;
    }
    let answer = world.ask(Caller::Admin, op, ask("&user=oscar")).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
}

/// The guests that have it would lose it, so a right on the project that it goes to is not enough.
#[tokio::test(flavor = "multi_thread")]
async fn a_grant_leaves_a_project_only_with_the_right_there() {
    let world = World::new().await;
    let path = "/v1/access/grants/agents";
    let put = |project: &str| request("PUT", path, &json!({ "spec": { "project": project } }));
    let made = world.send(root(), put("lab")).await;
    assert!(made.status.is_success(), "{}", made.body);
    let oscar = Caller::ForeignOperator;
    let entry = acl("/projects/yard", user("oscar"), "admin");
    world.fleet.put("oscar", &entry);
    let op = ops::GRANT_PUT.spec;
    let refused = world.ask(oscar, op, put("yard")).await;
    is_refused(&world, op, &refused, DenyCode::NoRole, "grant.modify").await;
    let project = async || {
        let grant = world.send(root(), request("GET", path, &Value::Null)).await;
        grant.body["spec"]["project"].clone()
    };
    assert_eq!(project().await, "lab");

    let entry = acl("/projects/lab", user("oscar"), "admin");
    world.fleet.put("oscar-lab", &entry);
    let moved = world.ask(oscar, op, put("yard")).await;
    assert_eq!(moved.status, StatusCode::OK, "{}", moved.body);
    assert_eq!(project().await, "yard");
}

/// Devices only act for their user. A node would run the VMs of everybody.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_only_manages_keys_invites_no_node() {
    let world = World::new().await;
    let keys = RoleSpec {
        privileges: [Privilege::KeyManage].into(),
        ..RoleSpec::default()
    };
    world.fleet.put("keys", &PolicySpec::Role(keys));
    world.fleet.put("oscar", &acl("/", user("oscar"), "keys"));
    let op = ops::INVITE_CREATE.spec;
    let invite = async |kind| {
        let body = json!({ "invite": world.invite(kind) });
        let asked = request("POST", op.path, &body);
        world.ask(Caller::ForeignOperator, op, asked).await
    };
    let node = InviteKind::Node {
        labels: Labels::default(),
        pools: [].into(),
        explicit_only: false,
    };
    let refused = invite(node).await;
    is_refused(&world, op, &refused, DenyCode::NoRole, "fleet.modify").await;
    let device = InviteKind::Device {
        user: world.fleet.unique(PolicyKind::User, "oscar"),
        roles_ceiling: None,
    };
    let invited = invite(device).await;
    assert!(is_unwritten(&invited), "{}", invited.body);
}

/// Whoever creates a VM for a manager gets the one that the manager has by this name.
#[tokio::test(flavor = "multi_thread")]
async fn the_vm_that_a_manager_has_is_shown_only_to_whoever_may_read_it() {
    let world = World::new().await;
    let op = ops::VM_CREATE.spec;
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
    let make = async |caller: Caller| {
        let id = VmId::new(world.deps.clock.now(), rand::random());
        let body = json!({ "id": id, "name": "web", "project": "lab", "spec": {} });
        let mut ask = request("POST", "/v1/vms", &body);
        let headers = ask.headers_mut();
        headers.insert(MANAGER_HEADER, "tofu".parse().unwrap());
        world.ask(caller, op, ask).await
    };
    let first = make(Caller::Admin).await;
    assert_eq!(first.status, StatusCode::ACCEPTED, "{}", first.body);
    let first: VmCreated = serde_json::from_value(first.body).unwrap();
    world.idle(&first.vm).await;
    let answer = make(Caller::ForeignOperator).await;
    let why = "the manager has a VM of this name";
    is_refused(&world, op, &answer, DenyCode::NoRole, why).await;
    maker(&[Privilege::VmRead]);
    let answer = make(Caller::ForeignOperator).await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{}", answer.body);
    let seen: VmCreated = serde_json::from_value(answer.body).unwrap();
    assert_eq!(seen.vm.metadata.id, first.vm.metadata.id);
}
