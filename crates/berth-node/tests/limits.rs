//! What nobody may go beyond, administrators included.
#![allow(clippy::unwrap_used)]

mod common;

use berth_api::{Problem, ProblemCode, Vm};
use berth_auth::{FleetSettings, PolicySpec, ProjectSpec};
use berth_fleet_core::{Refusal, RefusalClass, ReserveReply};
use berth_service::{NodeConfig, PowerVerb, WriteOptions, testing::TestFleet};
use berth_spec::VmPhase;
use berth_types::{Millis, SettingOrigin, Sha256, VmId};
use serde_json::{Value, json};

use common::{Node, World, id, name};

fn settings(fleet: &TestFleet, settings: Value) {
    let settings: FleetSettings = serde_json::from_value(settings).unwrap();
    fleet.put("fleet", &PolicySpec::Settings(settings));
}

fn in_project(project: &str, spec: &Value) -> Value {
    json!({ "name": "web", "project": project, "spec": spec })
}

/// The paths and the texts of what the limits forbid.
async fn refused(node: &Node, body: &Value) -> Vec<(String, String)> {
    match node.reserve(node.new_id(), body).await.unwrap() {
        ReserveReply::Refuse(Refusal {
            // The next node is asked: it may allow more, or know more.
            class: RefusalClass::Unsupported,
            unsupported,
            ..
        }) => unsupported
            .into_iter()
            .map(|field| (field.path, field.message))
            .collect(),
        reply => panic!("{reply:?}"),
    }
}

impl Node {
    async fn made(&self, body: Value) -> VmId {
        let made = self.begin(self.new_id(), body).await;
        assert_eq!(self.finished(&made.operation).await.error, None);
        id(&made.vm)
    }

    async fn change(&self, vm: VmId, spec: Value) -> Result<Vm, Problem> {
        let options = WriteOptions::default();
        self.patch(vm, spec, options).await.map(|now| now.object)
    }

    async fn copy_to(&self, vm: VmId, project: &str) -> Result<Vm, Problem> {
        let mut clone = self.a_clone("copy");
        clone.project = Some(name(project));
        let permit = self.on_credentials("vm.clone", vm).await;
        self.copy(&permit, vm, clone).await.map(|made| made.vm)
    }
}

fn paths(problem: &Problem) -> Vec<&str> {
    assert_eq!(problem.code, ProblemCode::Unprocessable, "{problem}");
    let fields = problem.fields.iter();
    fields.map(|field| field.path.as_str()).collect()
}

fn over_limit(vm: &Vm) -> Option<&str> {
    let mut conditions = vm.status.conditions.iter();
    let over = conditions.find(|condition| condition.kind == "overLimit")?;
    assert!(!over.ok);
    Some(&over.message)
}

#[tokio::test]
async fn the_strictest_limit_counts_for_root_as_well() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    fleet.put("lab", &PolicySpec::Project(ProjectSpec::default()));
    settings(
        &fleet,
        json!({
            "limits": { "vm": { "vcpus": 4, "memoryMib": 1024, "ttlSeconds": 7200 } },
            "projectLimits": { "lab": { "vm": { "vcpus": 1, "ttlSeconds": 9000 } } },
        }),
    );
    let large = json!({ "cpu": { "vcpus": 3 }, "memory": { "mib": 2048 }, "ttlSeconds": 8000 });
    let too_much = |path: &str, by: &str, allow: &str| {
        let text = format!("the limits {by} allow at most {allow} for one VM");
        (path.to_owned(), text)
    };
    assert_eq!(
        refused(&node, &in_project("lab", &large)).await,
        [
            too_much("cpu.vcpus", "that the fleet has for the project", "1"),
            too_much("memory.mib", "of the fleet", "1024 MiB"),
            too_much("ttlSeconds", "of the fleet", "2h"),
        ]
    );
    let without_end = refused(&node, &in_project("lab", &json!({}))).await;
    assert_eq!(without_end[0].0, "ttlSeconds");
    assert!(
        without_end[0].1.contains("without an end"),
        "{without_end:?}"
    );

    // What nobody asked for is cut, and the VM says so.
    let vm = node
        .made(in_project("lab", &json!({ "ttlSeconds": 600 })))
        .await;
    let vm = node.vm(vm).await;
    assert_eq!(vm.spec.cpu.vcpus, Some(1));
    let origin = &vm.status.origins["cpu.vcpus"];
    assert_eq!(origin.from, SettingOrigin::BuiltIn);
    assert_eq!(origin.cut_by.unwrap().key(), "project");
    assert_eq!(
        vm.status.origins["memory.mib"].cut_by.unwrap().key(),
        "fleet"
    );
    assert_eq!(over_limit(&vm), None);

    // Another project has only the limits of the fleet.
    let body = in_project(
        "default",
        &json!({ "cpu": { "vcpus": 3 }, "ttlSeconds": 600 }),
    );
    node.made(body).await;
}

#[tokio::test]
async fn a_vm_keeps_what_it_had_before_a_limit_came() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let spec = json!({ "cpu": { "vcpus": 3 }, "memory": { "mib": 512 } });
    let vm = node.made(in_project("default", &spec)).await;
    world.clock.pass(Millis(5_000));
    settings(
        &fleet,
        json!({ "limits": { "vm": { "vcpus": 2, "memoryMib": 1024, "ttlSeconds": 60 } } }),
    );

    let now = node.vm(vm).await;
    let message = over_limit(&now).unwrap();
    assert!(
        message.contains("cpu.vcpus") && message.contains("ttlSeconds"),
        "{message}"
    );
    assert!(!message.contains("memory"), "{message}");
    node.power(vm, PowerVerb::Stop).await;
    assert_eq!(
        node.power(vm, PowerVerb::Start).await.status.phase,
        VmPhase::Running
    );

    let more = node.change(vm, json!({ "cpu": { "vcpus": 4 } })).await;
    assert_eq!(paths(&more.unwrap_err()), ["cpu.vcpus"]);
    let more = node.change(vm, json!({ "memory": { "mib": 2048 } })).await;
    assert_eq!(paths(&more.unwrap_err()), ["memory.mib"]);
    // Anything else can change, and so can what is too much, if it becomes less.
    node.change(vm, json!({ "memory": { "mib": 1024 } }))
        .await
        .unwrap();
    let less = node
        .change(vm, json!({ "cpu": { "vcpus": 1 } }))
        .await
        .unwrap();
    let message = over_limit(&less).unwrap();
    assert!(!message.contains("cpu.vcpus"), "{message}");
    let more = node.change(vm, json!({ "cpu": { "vcpus": 3 } })).await;
    assert_eq!(paths(&more.unwrap_err()), ["cpu.vcpus"]);
}

#[tokio::test]
async fn all_disks_of_a_vm_count_together() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    settings(&fleet, json!({ "limits": { "vm": { "diskGib": 6 } } }));
    let digest = world.storage.add_image("debian", 3);
    node.add_volume("photos", 2).await;
    let with = |pins: Value, disks: Value| {
        let mut body = in_project("default", &json!({ "disks": disks }));
        body["pins"] = pins;
        body
    };
    let body = |disks| with(json!({ "debian": digest }), disks);
    let root = json!({ "source": { "image": "debian" } });
    let photos = json!({ "source": { "volume": "photos" } });
    let blank = |size: u64| json!({ "source": "blank", "size": size });

    // Neither the image nor the volume has its size in the spec.
    let two = json!({ "root": root, "photos": photos, "data": blank(2) });
    let over = refused(&node, &body(two)).await;
    assert_eq!(over[0].0, "disks");
    assert!(over[0].1.ends_with("and not 7"), "{over:?}");
    let other = json!({ "root": { "source": { "image": "other" } } });
    let unknown = with(json!({ "other": Sha256::of(b"other") }), other);
    let unknown = refused(&node, &unknown).await;
    assert_eq!(unknown[0].0, "disks.root.size");

    let vm = node
        .made(body(json!({ "root": root, "photos": photos })))
        .await;
    let more = node
        .change(vm, json!({ "disks": { "data": blank(2) } }))
        .await;
    assert_eq!(paths(&more.unwrap_err()), ["disks"]);
    node.change(vm, json!({ "disks": { "data": blank(1) } }))
        .await
        .unwrap();

    settings(&fleet, json!({ "limits": { "vm": { "diskGib": 1 } } }));
    assert!(
        over_limit(&node.vm(vm).await)
            .unwrap()
            .contains("and not 6")
    );
    // As long as it does not get larger, one disk can go and another one come.
    let swap = json!({ "disks": { "photos": null, "more": blank(2) } });
    node.change(vm, swap).await.unwrap();
    let grow = json!({ "disks": { "data": null, "last": blank(2) } });
    let more = node.change(vm, grow).await;
    assert_eq!(paths(&more.unwrap_err()), ["disks"]);
}

/// Whoever owns the machine decides about it, and the fleet can only be stricter.
#[tokio::test]
async fn the_file_of_a_node_is_a_limit_for_the_whole_fleet() {
    let mut world = World::new();
    world.config = NodeConfig::parse("limits.vm = { vcpus = 1, memoryMib = 4096 }").unwrap();
    let (node, fleet) = world.boot_in_fleet().await;
    // The others hear of it, so that they need not ask this node in vain.
    let advert = node.admission.advert().await.unwrap();
    let facts = advert.peek_unverified().unwrap().facts().unwrap();
    assert_eq!(facts.limits, world.config.limits);
    let limits = json!({ "vm": { "vcpus": 4, "memoryMib": 512 } });
    settings(&fleet, json!({ "limits": limits }));
    let large = json!({ "cpu": { "vcpus": 2 }, "memory": { "mib": 1024 } });
    let over = refused(&node, &in_project("default", &large)).await;
    assert_eq!(
        over[0].1,
        "the limits of the node allow at most 1 for one VM"
    );
    assert_eq!(
        over[1].1,
        "the limits of the fleet allow at most 512 MiB for one VM"
    );

    let vm = node.made(in_project("default", &json!({}))).await;
    let vm = node.vm(vm).await;
    assert_eq!(vm.spec.cpu.vcpus, Some(1));
    assert_eq!(vm.status.origins["cpu.vcpus"].cut_by.unwrap().key(), "node");
    let more = node.change(id(&vm), json!({ "cpu": { "vcpus": 2 } })).await;
    assert_eq!(paths(&more.unwrap_err()), ["cpu.vcpus"]);
}

#[tokio::test]
async fn a_node_has_defaults_between_the_project_and_the_fleet() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let stop = |seconds: u32| json!({ "stop": { "gracefulTimeoutSeconds": seconds } });
    settings(&fleet, json!({ "defaults": stop(300) }));
    let of_node = json!({ "defaults": stop(200) });
    fleet.set_settings(serde_json::from_value(of_node).unwrap());
    let of_lab = json!({ "defaults": stop(100) });
    let of_lab: ProjectSpec = serde_json::from_value(of_lab).unwrap();
    fleet.put("lab", &PolicySpec::Project(of_lab));
    for (project, seconds, from) in [
        ("lab", 100, SettingOrigin::Project),
        ("default", 200, SettingOrigin::Node),
    ] {
        let vm = node.made(in_project(project, &json!({}))).await;
        let vm = node.vm(vm).await;
        assert_eq!(vm.spec.stop.graceful_timeout_seconds, Some(seconds));
        assert_eq!(vm.status.origins["stop.gracefulTimeoutSeconds"].from, from);
    }
}

#[tokio::test]
async fn a_copy_has_to_fit_the_limits_of_its_project() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    fleet.put("lab", &PolicySpec::Project(ProjectSpec::default()));
    let spec = json!({
        "cpu": { "vcpus": 2 }, "disks": { "data": { "source": "blank", "size": 3 } },
    });
    let vm = node.made(in_project("default", &spec)).await;
    node.power(vm, PowerVerb::Stop).await;
    let limits = json!({ "vm": { "vcpus": 1, "diskGib": 2 } });
    settings(&fleet, json!({ "projectLimits": { "lab": limits } }));
    let refused = node.copy_to(vm, "lab").await.unwrap_err();
    assert_eq!(paths(&refused), ["cpu.vcpus", "disks"]);

    settings(&fleet, json!({ "limits": { "vm": { "ttlSeconds": 60 } } }));
    let refused = node.copy_to(vm, "default").await.unwrap_err();
    assert_eq!(paths(&refused), ["ttlSeconds"]);
    assert!(refused.detail.contains("the VM that it is made from"));
    settings(&fleet, json!({}));
    node.copy_to(vm, "default").await.unwrap();
}
