//! Defaults and limits for more than one VM: who sets them, and for whom they hold.

use berth_api::{MANAGER_HEADER, ProblemCode, ops};
use http::{StatusCode, header::IF_MATCH};
use serde_json::{Value, json};

use crate::world::{Answer, Caller, World, acl, code, request, root, user};

const FLEET: &str = "/v1/fleet/settings";

impl World {
    async fn fleet_settings(&self, by: Caller) -> Answer {
        let request = request("GET", FLEET, &Value::Null);
        self.ask(by, ops::FLEET_SETTINGS_GET.spec, request).await
    }

    async fn set_for_fleet(&self, by: Caller, spec: &Value) -> Answer {
        let request = request("PUT", FLEET, &json!({ "spec": spec }));
        self.ask(by, ops::FLEET_SETTINGS_PUT.spec, request).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_whoever_runs_the_fleet_sets_what_counts_in_it() {
    let world = World::new().await;
    // Before anybody wrote any, there are settings that say nothing.
    let unwritten = world.fleet_settings(Caller::Viewer).await;
    assert_eq!(unwritten.status, StatusCode::OK, "{}", unwritten.body);
    assert_eq!(unwritten.body["spec"]["limits"], Value::Null);
    let metadata = &unwritten.body["metadata"];
    assert_eq!(
        (&metadata["name"], &metadata["generation"]),
        (&json!("fleet"), &json!(0))
    );

    let limits = json!({ "projectLimits": { "yard": { "vm": { "vcpus": 1 } } } });
    // Not even who runs the project that it is about.
    let yard = acl("/projects/yard", user("oscar"), "admin");
    world.fleet.put("oscar-runs-yard", &yard);
    for by in [Caller::Viewer, Caller::Ceiling, Caller::ForeignOperator] {
        let refused = world.set_for_fleet(by, &limits).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{by:?}");
    }
    // Nor does he hear about other projects.
    let hidden = world.fleet_settings(Caller::ForeignOperator).await;
    assert_eq!(hidden.status, StatusCode::FORBIDDEN);

    let nonsense = json!({ "limits": { "vm": { "vcpus": 0 } } });
    let refused = world.set_for_fleet(Caller::Admin, &nonsense).await;
    assert_eq!(code(&refused.body), Some(ProblemCode::Unprocessable));
    let done = world.set_for_fleet(Caller::Admin, &limits).await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    let shown = world.fleet_settings(Caller::Viewer).await;
    assert_eq!(shown.body["spec"]["projectLimits"], limits["projectLimits"]);
    assert_eq!(shown.body["metadata"]["generation"], 1);

    let large = json!({ "name": "large", "project": "yard", "spec": { "cpu": { "vcpus": 2 } } });
    let create = request("POST", "/v1/vms", &large);
    let refused = world.send(root(), create).await;
    assert_eq!(
        code(&refused.body),
        Some(ProblemCode::Unprocessable),
        "{}",
        refused.body
    );
    assert_eq!(refused.body["fields"][0]["code"], "over_limit");
}

/// Two people who look at the same time do not overwrite each other, also the first time.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_overwrites_settings_that_he_has_not_seen() {
    let world = World::new().await;
    let unwritten = world.fleet_settings(Caller::Admin).await;
    let seen = unwritten.body["metadata"]["resourceVersion"]
        .as_str()
        .unwrap();
    let write = async |vcpus: u32| {
        let spec = json!({ "limits": { "vm": { "vcpus": vcpus } } });
        let mut request = request("PUT", FLEET, &json!({ "spec": spec }));
        let headers = request.headers_mut();
        headers.insert(IF_MATCH, format!("\"{seen}\"").parse().unwrap());
        world.send(root(), request).await.status
    };
    assert_eq!(write(4).await, StatusCode::OK);
    assert_eq!(write(8).await, StatusCode::PRECONDITION_FAILED);
}

/// Without them there would be no limits.
#[tokio::test(flavor = "multi_thread")]
async fn the_settings_of_a_fleet_cannot_be_deleted() {
    let world = World::new().await;
    for path in [FLEET, "/v1/access/settings/fleet"] {
        let answer = world
            .send(root(), request("DELETE", path, &Value::Null))
            .await;
        let is_no_route = [StatusCode::NOT_FOUND, StatusCode::METHOD_NOT_ALLOWED];
        assert!(is_no_route.contains(&answer.status), "{}", answer.body);
    }
}

/// Whoever took them over from Nix knows it, and nobody else does it by accident.
#[tokio::test(flavor = "multi_thread")]
async fn settings_from_a_manifest_are_not_changed_by_hand() {
    let world = World::new().await;
    let write = async |manager: Option<&str>, query: &str| {
        let body = json!({ "spec": { "limits": { "vm": { "vcpus": 4 } } } });
        let mut request = request("PUT", &format!("{FLEET}{query}"), &body);
        if let Some(manager) = manager {
            let headers = request.headers_mut();
            headers.insert(MANAGER_HEADER, manager.parse().unwrap());
        }
        world.send(root(), request).await
    };
    // They are always there, so a manager says that it takes them over.
    let refused = write(Some("nix"), "").await;
    assert_eq!(code(&refused.body), Some(ProblemCode::ExistsUnmanaged));
    assert_eq!(
        write(Some("nix"), "?adopt=true").await.status,
        StatusCode::OK
    );
    let refused = write(None, "").await;
    assert_eq!(code(&refused.body), Some(ProblemCode::ManagedByOther));
}
