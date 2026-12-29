//! Defaults and limits for more than one VM: who sets them, and for whom they hold.

use http::{StatusCode, header::IF_MATCH};
use roost_api::{MANAGER_HEADER, NodeSettings, ProblemCode, ops};
use roost_auth::{PolicySpec, ProjectSpec};
use roost_service::NodeConfig;
use serde_json::{Value, json};

use crate::world::{Answer, Caller, World, acl, code, request, root, user};

const FLEET: &str = "/v1/fleet/settings";

/// By its path.
fn setting<'a>(answer: &'a Answer, path: &str) -> &'a Value {
    let settings = answer.body["settings"].as_array().unwrap();
    let found = settings.iter().find(|setting| setting["path"] == path);
    found.unwrap_or_else(|| panic!("no {path} in {}", answer.body))
}

impl World {
    /// What counts in a project, and with `?node=` on a node.
    async fn in_force(&self, by: Caller, project_and_query: (&str, &str)) -> Answer {
        let (project, query) = project_and_query;
        let path = format!("/v1/access/projects/{project}/settings{query}");
        let request = request("GET", &path, &Value::Null);
        self.ask(by, ops::SETTINGS_SHOW.spec, request).await
    }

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

/// Without a grant nobody has ceilings, so these are the only limits for people. Copies and backups
/// can come from before a limit.
#[tokio::test(flavor = "multi_thread")]
async fn a_limit_holds_for_every_way_to_make_a_vm() {
    let world = World::new().await;
    let cpus = |count: u32| json!({ "cpu": { "vcpus": count } });
    let sizes = [("small", 1), ("large", 2)];
    for (called, count) in sizes {
        let vm = world.vm(called).await;
        let changed = world.change_as(Caller::Root, &vm, &cpus(count)).await;
        assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
        let stop = format!("/v1/vms/{}/stop?force=true", vm.metadata.id);
        let stopped = world.send(root(), request("POST", &stop, &Value::Null));
        assert_eq!(stopped.await.status, StatusCode::ACCEPTED);
        world.idle(&vm).await;
    }
    world.fleet.put(
        "fleet",
        &settings(json!({ "limits": { "vm": { "vcpus": 1 } } })),
    );
    // The node signs for root, and administrators sign for themselves.
    for (by, who) in [(Caller::Root, "root"), (Caller::Admin, "admin")] {
        for (called, count) in sizes {
            let source = world.vm_named(called).await;
            let copy = json!({ "name": format!("{called}-copy-{who}") });
            let path = format!("/v1/vms/{}/clone", source.metadata.id);
            let copy = request("POST", &path, &copy);

            let restore = world.call(ops::BACKUP_RESTORE.spec, &source);
            let path = restore.uri().to_string();
            // A proof names the node by its id.
            let path = path.replace("/nodes/home/", &format!("/nodes/{}/", world.me()));
            let mut backup: Value = serde_json::from_slice(restore.body()).unwrap();
            backup["name"] = json!(format!("{called}-restored-{who}"));
            backup["spec"]["cpu"] = cpus(count)["cpu"].clone();
            let restore = request("POST", &path, &backup);

            let new = format!("{called}-new-{who}");
            for (way, answer) in [
                ("create", world.create_as(by, &new, &cpus(count)).await),
                ("clone", world.ask(by, ops::VM_CLONE.spec, copy).await),
                (
                    "restore",
                    world.ask(by, ops::BACKUP_RESTORE.spec, restore).await,
                ),
            ] {
                let Answer { status, body, .. } = answer;
                if count == 1 {
                    assert_eq!(status, StatusCode::ACCEPTED, "{who} {way}: {body}");
                } else {
                    let refused = StatusCode::UNPROCESSABLE_ENTITY;
                    assert_eq!(status, refused, "{who} {way}: {body}");
                    let field = &body["fields"][0];
                    assert_eq!(field["code"], "over_limit", "{who} {way}: {body}");
                }
            }
        }
    }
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

fn settings(settings: Value) -> PolicySpec {
    PolicySpec::Settings(serde_json::from_value(settings).unwrap())
}

/// He may not look at the settings of the fleet, and has to know what a VM of his will be.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_sees_a_project_sees_what_counts_there_and_why() {
    let config = NodeConfig {
        limits: serde_json::from_value(json!({ "vm": { "vcpus": 1 } })).unwrap(),
        ..NodeConfig::default()
    };
    let world = World::with(config).await;
    let stop = |seconds: u32| json!({ "stop": { "gracefulTimeoutSeconds": seconds } });
    let of_fleet = settings(json!({
        "defaults": stop(600),
        "limits": { "vm": { "memoryMib": 1024, "ttlSeconds": 7200 } },
        "projectLimits": {
            "yard": { "vm": { "ttlSeconds": 3600 } },
            "secret": { "vm": { "diskGib": 7 } },
        },
    }));
    world.fleet.put_managed("fleet", Some("nix"), &of_fleet);

    let shown = world.in_force(Caller::ForeignOperator, ("yard", "")).await;
    assert_eq!(shown.status, StatusCode::OK, "{}", shown.body);
    assert_eq!(shown.body["project"], "yard");
    for (path, expected) in [
        (
            "stop.gracefulTimeoutSeconds",
            json!({ "value": 600, "from": "fleet", "managedBy": "nix" }),
        ),
        (
            "memory.mib",
            json!({
                "value": 1024, "from": "builtIn", "cutBy": "fleet", "limit": 1024,
                "limitFrom": "fleet",
            }),
        ),
        (
            "ttlSeconds",
            json!({ "limit": 3600, "limitFrom": "project" }),
        ),
        // Nobody asked about a node.
        ("cpu.vcpus", json!({ "value": 2, "from": "builtIn" })),
    ] {
        let mut expected = expected;
        expected["path"] = path.into();
        assert_eq!(*setting(&shown, path), expected);
    }
    // Of another project he hears nothing, not even that it has a limit.
    let text = shown.body.to_string();
    assert!(
        !text.contains("secret") && !text.contains("disks"),
        "{text}"
    );
    for project in ["lab", "nowhere"] {
        let hidden = world.in_force(Caller::ForeignOperator, (project, "")).await;
        assert_eq!(hidden.status, StatusCode::FORBIDDEN, "{project}");
    }
    let missing = world.in_force(Caller::Viewer, ("nowhere", "")).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);

    // What a node says is for those who may look at the node.
    let mut answers = Vec::new();
    for query in ["?node=home", "?node=nowhere", "?node=attic"] {
        let hidden = world
            .in_force(Caller::ForeignOperator, ("yard", query))
            .await;
        assert_eq!(hidden.status, StatusCode::FORBIDDEN, "{query}");
        answers.push(hidden.body["detail"].clone());
    }
    answers.dedup();
    assert_eq!(answers.len(), 1, "{answers:?}");
    let missing = world
        .in_force(Caller::Viewer, ("yard", "?node=nowhere"))
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    let on_node = world.in_force(Caller::Viewer, ("yard", "?node=home")).await;
    assert_eq!(on_node.status, StatusCode::OK, "{}", on_node.body);
    assert_eq!(on_node.body["node"]["name"], "home");
    let cut = json!({
        "path": "cpu.vcpus", "value": 1, "from": "builtIn", "cutBy": "node", "limit": 1,
        "limitFrom": "node",
    });
    assert_eq!(*setting(&on_node, "cpu.vcpus"), cut);
    // Only the node itself knows its file.
    let elsewhere = world
        .in_force(Caller::Viewer, ("yard", "?node=attic"))
        .await;
    assert_eq!(elsewhere.status, StatusCode::MISDIRECTED_REQUEST);
    assert_eq!(elsewhere.body["hint"], world.attic.to_string());
}

/// Whom to ask about a value.
#[tokio::test(flavor = "multi_thread")]
async fn a_setting_says_who_looks_after_it() {
    let world = World::new().await;
    let stop = |seconds: u32| json!({ "stop": { "gracefulTimeoutSeconds": seconds } });
    let of_fleet = settings(json!({ "defaults": stop(600) }));
    world.fleet.put_managed("fleet", Some("tofu"), &of_fleet);
    let who = async || {
        let shown = world.in_force(Caller::Viewer, ("yard", "?node=home")).await;
        let stop = setting(&shown, "stop.gracefulTimeoutSeconds").clone();
        (stop["from"].clone(), stop["managedBy"].clone())
    };
    assert_eq!(who().await, (json!("fleet"), json!("tofu")));
    world.fleet.set_settings(NodeSettings {
        defaults: serde_json::from_value(stop(300)).unwrap(),
        ..NodeSettings::default()
    });
    assert_eq!(who().await, (json!("node"), json!("nix")));
    let yard = ProjectSpec {
        defaults: serde_json::from_value(stop(60)).unwrap(),
        ..ProjectSpec::default()
    };
    let yard = PolicySpec::Project(yard);
    world.fleet.put("yard", &yard);
    assert_eq!(who().await, (json!("project"), Value::Null));
}
