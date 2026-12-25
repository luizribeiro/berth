//! A project is there for as long as anything is in it, and nothing comes into one that is not there.

use berth_api::{AuditRecord, ProblemCode, ProjectContents, Verdict, Vm, ops};
use berth_auth::{PolicySpec, ProjectSpec};
use berth_service::FleetService as _;
use http::StatusCode;
use serde_json::{Value, json};

use crate::world::{Answer, Caller, World, code, name, request, root};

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
        let body = json!({ "name": called, "project": "lab", "spec": {} });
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
