//! A project is there for as long as anything is in it, and nothing comes into one that is not there.

use berth_api::{
    AskProject, AuditRecord, ProblemCode, ProjectContents, ProjectStep, Verdict, Vm, ops,
};
use berth_auth::{PolicyKind, PolicySpec, Privilege, ProjectSpec, RoleSpec};
use berth_fleet_core::RosterOp;
use berth_service::{
    FleetService as _,
    projects::{CLOSED_FOR, close_project},
};
use berth_store::Tx;
use berth_types::UnixMillis;
use http::StatusCode;
use serde_json::{Value, json};

use crate::world::{ATTIC, Answer, Caller, World, acl, code, name, request, root, user};

const NOTHING: ProjectContents = ProjectContents { vms: 0, volumes: 0 };

impl World {
    async fn as_root(&self, method: &str, path: &str, body: &Value) -> Answer {
        self.send(root(), request(method, path, body)).await
    }

    async fn delete_lab(&self, query: &str) -> Answer {
        let path = format!("/v1/access/projects/lab{query}");
        self.as_root("DELETE", &path, &Value::Null).await
    }

    /// Fails for a dry run as well, and changes nothing.
    async fn assert_lab_stays(&self, status: StatusCode, says: &str) {
        for query in ["?dryRun=true", ""] {
            let answer = self.delete_lab(query).await;
            assert_eq!(answer.status, status, "{}", answer.body);
            let detail = answer.body["detail"].as_str().unwrap();
            assert!(detail.contains(says), "{detail}");
        }
        assert!(
            self.fleet
                .roster()
                .policy()
                .projects
                .contains_key(&name("lab"))
        );
    }

    async fn new_vm(&self, called: &str) -> Answer {
        let body = json!({ "name": called, "project": "lab", "spec": { "protected": false } });
        self.as_root("POST", "/v1/vms", &body).await
    }

    async fn new_volume(&self, called: &str) -> Answer {
        let path = format!("/v1/volumes/{called}?project=lab");
        let body = json!({ "spec": { "size": 1 } });
        self.as_root("PUT", &path, &body).await
    }

    async fn delete_vm(&self, vm: &Vm) {
        let path = format!("/v1/vms/{}", vm.metadata.id);
        let gone = self.as_root("DELETE", &path, &Value::Null).await;
        assert_eq!(gone.status, StatusCode::ACCEPTED, "{}", gone.body);
        for _ in 0..1000 {
            let answer = self.as_root("GET", &path, &Value::Null).await;
            if answer.status == StatusCode::NOT_FOUND {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the VM is still there");
    }

    /// What the other node hears when it asks about `lab`.
    async fn asked_by_attic(&self, step: &str) -> Answer {
        let roster = self.fleet.roster();
        let project = &roster.policy().projects[&name("lab")];
        let body = json!({
            "project": "lab", "createdAt": project.created_at,
            "askedAt": self.deps.clock.now(), "step": step,
        });
        let ask = request("POST", "/v1/node/project", &body);
        self.ask(Caller::Node, ops::NODERPC_PROJECT.spec, ask).await
    }
}

fn refused(answer: &Answer) -> Option<ProblemCode> {
    assert!(answer.status.is_client_error(), "{}", answer.body);
    code(&answer.body)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_with_something_in_it_is_not_deleted() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let volume = world.new_volume("data").await;
    assert!(volume.status.is_success(), "{}", volume.body);
    let both = "1 VM and 1 volume on home";
    world.assert_lab_stays(StatusCode::CONFLICT, both).await;
    world.delete_vm(&web).await;
    world
        .assert_lab_stays(StatusCode::CONFLICT, "has 1 volume")
        .await;
    let path = "/v1/volumes/data?project=lab";
    let gone = world.as_root("DELETE", path, &Value::Null).await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT, "{}", gone.body);

    let on_attic = |contents| {
        let mut all = world.fleet.contents.lock().unwrap();
        all.insert(world.attic, contents);
    };
    on_attic(Some(ProjectContents { vms: 2, volumes: 0 }));
    world
        .assert_lab_stays(StatusCode::CONFLICT, "2 VMs on attic")
        .await;
    on_attic(None);
    let silent = StatusCode::SERVICE_UNAVAILABLE;
    world.assert_lab_stays(silent, "attic").await;
    // None of this left the project closed.
    let web = world.vm("web").await;
    world.delete_vm(&web).await;

    on_attic(Some(NOTHING));
    let dry = world.delete_lab("?dryRun=true").await;
    assert_eq!(dry.status, StatusCode::NO_CONTENT, "{}", dry.body);
    assert_eq!(world.new_volume("data").await.status, StatusCode::OK);
    world.as_root("DELETE", path, &Value::Null).await;
    let gone = world.delete_lab("").await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT, "{}", gone.body);

    let unknown = Some(ProblemCode::NotFound);
    assert_eq!(refused(&world.new_vm("late").await), unknown);
    assert_eq!(refused(&world.new_volume("late").await), unknown);
    let project = PolicySpec::Project(ProjectSpec::default());
    world.fleet.put("lab", &project);
    world.vm("web").await;
}

/// The node behind has the project in its roster for as long as it did not hear of the deletion.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_answered_takes_nothing_new() {
    let world = World::new().await;
    // Another node could close every project otherwise.
    let stranger = world.asked_by_attic("close").await;
    assert_eq!(stranger.status, StatusCode::FORBIDDEN, "{}", stranger.body);
    let log = world.audit().await;
    let refused_there = |record: &AuditRecord| {
        record.op == "noderpc.project" && matches!(record.verdict, Verdict::Refused { .. })
    };
    assert!(log.iter().any(refused_there), "{log:?}");
    let web = world.vm("web").await;

    world.fleet.move_home(world.attic);
    let has_a_vm = json!({ "vms": 1, "volumes": 0 });
    assert_eq!(world.asked_by_attic("close").await.body, has_a_vm);
    let volume = world.new_volume("data").await;
    assert!(volume.status.is_success(), "{}", volume.body);
    let path = "/v1/volumes/data?project=lab";
    world.as_root("DELETE", path, &Value::Null).await;
    world.delete_vm(&web).await;

    let empty = json!({ "vms": 0, "volumes": 0 });
    assert_eq!(world.asked_by_attic("look").await.body, empty);
    let web = world.vm("web").await;
    world.delete_vm(&web).await;
    assert_eq!(world.asked_by_attic("close").await.body, empty);
    let closed = Some(ProblemCode::Conflict);
    assert_eq!(refused(&world.new_vm("late").await), closed);
    assert_eq!(refused(&world.new_volume("late").await), closed);
    assert_eq!(world.asked_by_attic("open").await.body, empty);
    world.vm("web").await;
}

/// The deletion may have come through while a node was cut off, however long that was.
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_project_opens_only_after_the_home_node_was_heard() {
    let world = World::new().await;
    world.fleet.move_home(world.attic);
    let closed_long_ago = async || {
        let roster = world.fleet.roster();
        let long_ago = UnixMillis(world.deps.clock.now().0 - CLOSED_FOR.0);
        let ask = AskProject {
            project: name("lab"),
            created_at: roster.policy().projects[&name("lab")].created_at,
            asked_at: long_ago,
            step: ProjectStep::Close,
        };
        let close = move |tx: &mut Tx<'_>| close_project(tx, &ask, long_ago);
        world.deps.store.write(close).await.unwrap();
    };
    let brings = |news| *world.fleet.news.lock().unwrap() = news;
    closed_long_ago().await;
    brings(None);
    for _ in 0..2 {
        let waits = world.new_volume("data").await;
        assert_eq!(code(&waits.body), Some(ProblemCode::Unavailable));
    }
    // The deletion came to nothing.
    brings(Some(Vec::new()));
    assert_eq!(world.new_volume("data").await.status, StatusCode::OK);
    brings(None);
    assert_eq!(world.new_volume("more").await.status, StatusCode::OK);

    closed_long_ago().await;
    brings(Some(vec![RosterOp::DeletePolicy {
        kind: PolicyKind::Project,
        name: name("lab"),
    }]));
    let unknown = Some(ProblemCode::NotFound);
    assert_eq!(refused(&world.new_volume("late").await), unknown);
    let project = PolicySpec::Project(ProjectSpec::default());
    world.fleet.put("lab", &project);
    assert_eq!(world.new_volume("late").await.status, StatusCode::OK);
}

/// Rights that wait for a project would give away whatever the next one of that name has.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_gets_rights_in_a_project_that_is_gone() {
    let world = World::new().await;
    let entry = json!({ "spec": {
        "path": "/projects/lab", "subject": { "user": "oscar" }, "role": "operator",
    } });
    let put = async || {
        let put = world.as_root("PUT", "/v1/access/acl/late", &entry).await;
        (put.status, put.body)
    };
    let (status, body) = put().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let gone = world.delete_lab("").await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT, "{}", gone.body);
    let (status, body) = put().await;
    assert!(status.is_client_error(), "{body}");
    let detail = body["detail"].as_str().unwrap();
    assert!(
        detail.contains("project") && detail.contains("lab"),
        "{detail}"
    );

    let new = json!({ "spec": {} });
    let new = world.as_root("PUT", "/v1/access/projects/lab", &new).await;
    assert_eq!(new.status, StatusCode::OK, "{}", new.body);
    let web = world.vm("web").await;
    let get = request("GET", &format!("/v1/vms/{}", web.metadata.id), &Value::Null);
    let oscar = Caller::ForeignOperator;
    let get = world.ask(oscar, ops::VM_GET.spec, get).await;
    assert_eq!(get.status, StatusCode::FORBIDDEN, "{}", get.body);
}

/// A node has its id before it joins, and keeps it if it is removed.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_gets_rights_on_a_node_that_is_not_there() {
    let world = World::new().await;
    let clerk = RoleSpec {
        privileges: [Privilege::AccessModify].into(),
        ..RoleSpec::default()
    };
    world.fleet.put("clerk", &PolicySpec::Role(clerk));
    let clerk = acl("/access", user("oscar"), "clerk");
    world.fleet.put("oscar-access", &clerk);
    let on_attic = format!("/nodes/{}", world.attic);
    world
        .fleet
        .put("by-id", &acl(&on_attic, user("vera"), "admin"));
    let put = async |caller, path: &str| {
        let entry = json!({ "spec": {
            "path": path, "subject": { "user": "oscar" }, "role": "admin",
        } });
        let request = request("PUT", "/v1/access/acl/late", &entry);
        let put = world.ask(caller, ops::ACL_PUT.spec, request).await;
        (put.status, put.body["detail"].to_string())
    };
    let clerk = Caller::ForeignOperator;
    // He hears the same whether or not there is such a thing.
    let there = put(clerk, "/nodes/attic").await;
    assert_eq!(there.0, StatusCode::FORBIDDEN);
    for path in [
        &on_attic,
        "/nodes/cellar",
        "/projects/lab",
        "/projects/none",
    ] {
        assert_eq!(put(clerk, path).await, there, "{path}");
    }

    world
        .fleet
        .apply(RosterOp::RemoveNode { node: world.attic });
    assert_eq!(put(clerk, &on_attic).await, there);
    let (status, detail) = put(Caller::Root, &on_attic).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{detail}");
    assert!(detail.contains("no node"), "{detail}");
    let back = world.fleet.add_node("attic", ATTIC);
    assert_eq!(back, world.attic);
    let roster = world.fleet.roster();
    assert!(!roster.policy().acl.contains_key(&name("by-id")));
}
