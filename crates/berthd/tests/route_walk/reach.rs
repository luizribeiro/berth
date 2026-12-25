//! A guest that reaches everything that its host does also reaches what the host shows to nobody else,
//! so it takes `network.expose`, whichever way somebody tries it.

use berth_api::{ProblemCode, ops};
use http::StatusCode;
use serde_json::{Value, json};

use crate::world::{Answer, Caller, World, acl, code, request, user};

/// Operates everything, and has no `network.expose`.
const OPERATOR: Caller = Caller::Keyless;

fn reach(reach: impl Into<Value>) -> Value {
    json!({ "nics": { "lan": { "reach": reach.into() } } })
}

fn assert_refused(answer: &Answer) {
    assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
    assert_eq!(code(&answer.body), Some(ProblemCode::Forbidden));
    let detail = answer.body["detail"].as_str().unwrap();
    assert!(detail.contains("network.expose"), "{detail}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_vm_that_reaches_its_host_takes_the_right() {
    let world = World::new().await;
    assert_refused(&world.create_as(OPERATOR, "web", &reach("all")).await);
    for (called, spec) in [
        ("silent", json!({})),
        ("near", reach("lan")),
        ("far", reach("internet")),
    ] {
        let made = world.create_as(OPERATOR, called, &spec).await;
        assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
    }
    let made = world.create_as(Caller::Admin, "db", &reach("all")).await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_change_that_opens_the_host_takes_the_right() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let spec = serde_json::to_value(&web.spec).unwrap();
    assert_eq!(spec["nics"]["lan"]["reach"], "lan");
    let other = json!({ "nics": { "other": { "reach": "all" }, "lan": null } });
    for change in [reach("all"), other] {
        assert_refused(&world.change_as(OPERATOR, &web, &change).await);
    }
    let changed = world.change_as(Caller::Admin, &web, &reach("all")).await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);

    // Whoever may not open it may still change the rest of the same interface, and close it.
    let forward = json!({ "nics": { "lan": { "forwards": { "ssh": { "guestPort": 22 } } } } });
    for change in [forward, reach("all")] {
        let changed = world.change_as(OPERATOR, &web, &change).await;
        assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
        let nics = &changed.body["object"]["spec"]["nics"];
        assert_eq!(nics["lan"]["reach"], "all");
    }

    // A copy is another VM. The operator needs all the rest for it, too.
    let entry = acl("/projects/lab", user("kay"), "operator");
    world.fleet.put("kay-lab", &entry);
    world.idle(&web).await;
    let path = format!("/v1/vms/{}/clone", web.metadata.id);
    let clone = request("POST", &path, &json!({ "name": "copy" }));
    assert_refused(&world.ask(OPERATOR, ops::VM_CLONE.spec, clone).await);

    let changed = world.change_as(OPERATOR, &web, &reach(Value::Null)).await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
    let nics = &changed.body["object"]["spec"]["nics"];
    assert_eq!(nics["lan"]["reach"], "lan");
    assert_refused(&world.change_as(OPERATOR, &web, &reach("all")).await);
}
