//! Who may do what with backups, and that a restore gives nobody anything that they did not have.

use berth_api::{Backup, List, OpSpec, ProblemCode, ops};
use berth_types::{BackupId, UnixMillis};
use http::StatusCode;
use serde_json::{Value, json};

use crate::world::{Answer, BACKUP, Caller, World, code, recipient, request};

/// What the service is asked after everything was allowed, which no VM of this world can do.
fn got_through(answer: &Answer) -> bool {
    !matches!(
        answer.status,
        StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND
    )
}

async fn about(world: &World, caller: Caller, op: &'static OpSpec, backup: &str) -> Answer {
    let web = world.vm_named("web").await;
    let call = world.call(op, &web);
    // Not everybody may know what a node is called, and the list has its id.
    let node = format!("/nodes/{}/", world.me());
    let path = call.uri().to_string().replace("/nodes/home/", &node);
    let path = path.replace(BACKUP, backup);
    let body: Value = serde_json::from_slice(call.body()).unwrap_or_default();
    world
        .ask(caller, op, request(op.method.key(), &path, &body))
        .await
}

async fn list(world: &World, caller: Caller, query: &str) -> List<Backup> {
    let list = request("GET", &format!("/v1/backups{query}"), &Value::Null);
    let answer = world.ask(caller, ops::BACKUP_LIST.spec, list).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    serde_json::from_value(answer.body).unwrap()
}

/// Whoever has rights in one project sees and restores its backups, and those of no other one.
#[tokio::test(flavor = "multi_thread")]
async fn a_backup_belongs_to_the_project_of_its_vm() {
    let world = World::new().await;
    world.vm("web").await;
    let (yard, nobodys) = (
        BackupId::new(UnixMillis(7), [7; 10]),
        BackupId::new(UnixMillis(8), [8; 10]),
    );
    world.back_up(yard, Some("yard"));
    // Some node says that it is of a project, and this fleet has no such node.
    world.back_up(nobodys, None);
    let ids = |list: List<Backup>| -> Vec<_> {
        let ids = list.items.iter().map(|backup| backup.id);
        ids.collect()
    };
    let lab: BackupId = BACKUP.parse().unwrap();
    let everything = ids(list(&world, Caller::Admin, "").await);
    assert_eq!(everything, [lab, yard, nobodys]);
    // Operator of `yard`, and nobody elsewhere.
    let oscar = Caller::ForeignOperator;
    assert_eq!(ids(list(&world, oscar, "").await), [yard]);
    assert_eq!(
        ids(list(&world, Caller::Admin, "?project=yard").await),
        [yard]
    );
    for op in [ops::BACKUP_OPEN.spec, ops::BACKUP_DELETE.spec] {
        for other in [lab, nobodys, BackupId::new(UnixMillis(9), [9; 10])] {
            let answer = about(&world, oscar, op, &other.to_string()).await;
            // The same answer whether or not there is such a backup.
            assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
        }
    }
    let answer = about(&world, oscar, ops::BACKUP_OPEN.spec, &yard.to_string()).await;
    assert!(got_through(&answer), "{}", answer.body);
    // An operator makes and restores backups, and only an administrator deletes them.
    let answer = about(&world, oscar, ops::BACKUP_DELETE.spec, &yard.to_string()).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
    let answer = about(
        &world,
        Caller::Admin,
        ops::BACKUP_DELETE.spec,
        &yard.to_string(),
    )
    .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.body);
}

/// A directory that cannot be read may have what somebody misses, so an empty list would lie.
#[tokio::test]
async fn whoever_may_read_the_node_hears_that_backups_are_missing() {
    let world = World::new().await;
    let missing = async |caller| list(&world, caller, "").await.unreachable.len();
    assert_eq!(missing(Caller::Viewer).await, 1);
    assert_eq!(missing(Caller::ForeignOperator).await, 0);
}

#[tokio::test]
async fn a_recovery_key_is_an_object_of_the_fleet() {
    let world = World::new().await;
    let ask = async |caller, op: &'static OpSpec, path: &str, body: Value| {
        let call = request(op.method.key(), &format!("/v1/backup-keys{path}"), &body);
        world.ask(caller, op, call).await
    };
    let put = ops::BACKUP_KEY_PUT.spec;
    let spec = json!({ "spec": { "recipient": recipient(), "project": "lab" } });
    let answer = ask(Caller::Admin, put, "/owner", spec.clone()).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(answer.body["object"]["spec"], spec["spec"]);
    assert_eq!(answer.body["changed"], true);
    let answer = ask(Caller::Admin, put, "/owner", spec.clone()).await;
    assert_eq!(answer.body["changed"], false);

    // A backup for a key of nobody is lost, and so is one for half a key.
    let half = &recipient()[..400];
    for recipient in ["age1pq1", half, "AGE-SECRET-KEY-PQ-1"] {
        let spec = json!({ "spec": { "recipient": recipient } });
        let answer = ask(Caller::Admin, put, "/owner", spec).await;
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let elsewhere = json!({ "spec": { "recipient": recipient(), "project": "none" } });
    let answer = ask(Caller::Admin, put, "/other", elsewhere).await;
    assert_eq!(code(&answer.body), Some(ProblemCode::NotFound));

    // Whoever adds a key reads every backup from then on.
    for caller in [Caller::Keyless, Caller::Viewer, Caller::Service] {
        let answer = ask(caller, put, "/mine", spec.clone()).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{caller:?}");
    }
    let keys = ask(Caller::Viewer, ops::BACKUP_KEY_LIST.spec, "", Value::Null).await;
    assert_eq!(keys.body["items"][0]["metadata"]["name"], "owner");
    let delete = ops::BACKUP_KEY_DELETE.spec;
    let answer = ask(Caller::Admin, delete, "/owner", Value::Null).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.body);
    let answer = ask(Caller::Admin, delete, "/owner", Value::Null).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND, "{}", answer.body);
}
