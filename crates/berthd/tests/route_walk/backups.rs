//! Who may say which keys open backups.

use berth_api::{OpSpec, ProblemCode, ops};
use http::StatusCode;
use serde_json::{Value, json};

use crate::world::{Caller, World, code, recipient, request};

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
