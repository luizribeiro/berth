//! Who may do what with backups, and that a restore gives nobody anything that they did not have.

use http::StatusCode;
use roost_api::{Backup, List, OpSpec, ProblemCode, ops};
use roost_auth::{AclSpec, PolicySpec, Privilege, RoleSpec};
use roost_types::{BackupId, UnixMillis};
use serde_json::{Value, json};

use crate::world::{Answer, BACKUP, Caller, World, acl, code, recipient, request, user};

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

/// Every right that somebody lacks who makes a VM from scratch is missing for a restore as well.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_takes_every_right_that_the_new_vm_takes() {
    let world = World::new().await;
    world.vm("web").await;
    let oscar = Caller::ForeignOperator;
    let needed = [
        Privilege::BackupRestore,
        Privilege::VmConfigure,
        Privilege::VmCredentials,
        Privilege::VmCreate,
        Privilege::VmPersist,
        Privilege::StorageUse,
        Privilege::NetworkUse,
    ];
    let as_oscar = async |privileges: &[Privilege]| {
        let role = RoleSpec {
            privileges: privileges.iter().copied().collect(),
            ..RoleSpec::default()
        };
        world.fleet.put("restorer", &PolicySpec::Role(role));
        about(&world, oscar, ops::BACKUP_RESTORE.spec, BACKUP).await
    };
    let everywhere = acl("/", user("oscar"), "restorer");
    world
        .fleet
        .put("restorer", &PolicySpec::Role(RoleSpec::default()));
    world.fleet.put("oscar-restores", &everywhere);
    let answer = as_oscar(&needed).await;
    assert!(got_through(&answer), "{}", answer.body);
    for missing in needed {
        let others: Vec<_> = needed.into_iter().filter(|one| *one != missing).collect();
        let answer = as_oscar(&others).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{missing}");
    }
    // In the project of the backup alone they do not let him make a VM in another one.
    let PolicySpec::Acl(everywhere) = everywhere else {
        panic!("an entry of an ACL");
    };
    world.fleet.put(
        "oscar-restores",
        &PolicySpec::Acl(AclSpec {
            path: "/projects/lab".parse().unwrap(),
            ..everywhere
        }),
    );
    let answer = as_oscar(&needed).await;
    // Networks and storage are rights on the node.
    assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
}

/// Over a VM, the rights on the backup do not make up for those on the VM, or the other way round.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_restores_over_a_vm_has_rights_on_both() {
    let world = World::new().await;
    world.vm("web").await;
    let foreign = BackupId::new(UnixMillis(7), [7; 10]);
    world.back_up(foreign, Some("yard"));
    let in_lab = acl("/projects/lab", user("kay"), "operator");
    world.fleet.put("kay", &in_lab);
    let restore = async |backup: BackupId| {
        let web = world.vm_named("web").await;
        let path = format!("/v1/vms/{}/restore", web.metadata.id);
        let body = json!({ "backup": backup, "access": { "door": "age1pq1", "key": "" } });
        let op = ops::VM_RESTORE.spec;
        world
            .ask(Caller::Keyless, op, request("POST", &path, &body))
            .await
    };
    let answer = restore(BACKUP.parse().unwrap()).await;
    assert!(got_through(&answer), "{}", answer.body);
    let answer = restore(foreign).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
}

#[tokio::test]
async fn a_restore_rejects_a_request_to_reuse_the_guest_identity() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let op = ops::BACKUP_RESTORE.spec;
    let call = world.call(op, &web);
    let mut body: Value = serde_json::from_slice(call.body()).unwrap();
    for value in [true, false] {
        body["sameIdentity"] = json!(value);
        let restore = request("POST", call.uri().path(), &body);
        let answer = world.ask(Caller::Admin, op, restore).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", answer.body);
        assert_eq!(code(&answer.body), Some(ProblemCode::Invalid));
        assert!(
            answer.body.to_string().contains("sameIdentity"),
            "{}",
            answer.body
        );
    }
}

/// What the client sends is not what the VM may have because it once had it.
#[tokio::test]
async fn a_restore_gives_a_vm_no_more_than_a_new_one_may_have() {
    let world = World::new().await;
    let restore = async |spec: Value| {
        let web = world.vm_named("web").await;
        let call = world.call(ops::BACKUP_RESTORE.spec, &web);
        let mut body: Value = serde_json::from_slice(call.body()).unwrap();
        for (field, value) in spec.as_object().unwrap() {
            body["spec"][field] = value.clone();
        }
        let call = request("POST", call.uri().path(), &body);
        world
            .ask(Caller::Admin, ops::BACKUP_RESTORE.spec, call)
            .await
    };
    world.vm("web").await;
    for (refused, path) in [
        (
            json!({ "delegate": { "privileges": ["vm.create"] } }),
            "spec.delegate",
        ),
        (
            json!({ "placement": { "target": { "node": "attic" } } }),
            "spec.placement.target",
        ),
        (
            json!({ "disks": { "root": { "source": { "volume": "other" } } } }),
            "spec.disks.root",
        ),
        // An older client does not know that this can be a question.
        (json!({ "persistent": null }), "spec.persistent"),
    ] {
        let answer = restore(refused).await;
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
        assert!(answer.body.to_string().contains(path), "{}", answer.body);
    }

    let day = 24 * 60 * 60;
    let end = json!({ "persistent": false, "deleteAfterSeconds": 1_000 * day });
    let answer = restore(end).await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{}", answer.body);
    let spec = &answer.body["vm"]["spec"];
    assert_eq!(spec["persistent"], false);
    assert_eq!(spec["deleteAfterSeconds"], 90 * day);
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
