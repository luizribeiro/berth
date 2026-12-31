//! What nobody may go beyond, administrators included.
#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use roost_api::{PatchVm, Problem, ProblemCode, Vm};
use roost_auth::{FleetSettings, PolicySpec, ProjectSpec};
use roost_fleet_core::{Refusal, RefusalClass, ReserveReply};
use roost_privd_proto::{CoreRequest, HostRefusal, HostRequest, RefusalKind};
use roost_service::{
    DeleteOptions, Growth, NodeConfig, PowerOptions, PowerVerb, WriteOptions, testing::TestFleet,
};
use roost_spec::{CompleteSpec, Lifetime, VmPhase};
use roost_types::{GiB, Millis, SettingOrigin, Sha256, VmId};
use serde_json::{Value, json};

use common::{Cut, Gate, Node, World, create, id, name, roostd};

fn settings(fleet: &TestFleet, settings: Value) {
    let settings: FleetSettings = serde_json::from_value(settings).unwrap();
    fleet.put("fleet", &PolicySpec::Settings(settings));
}

fn in_project(project: &str, spec: &Value) -> Value {
    json!({ "name": "web", "project": project, "spec": spec })
}

fn is_apply(request: &HostRequest) -> bool {
    matches!(request, HostRequest::Core(CoreRequest::Apply { .. }))
}

fn full_disk() -> HostRefusal {
    HostRefusal::new(RefusalKind::NoSpace, "the disk is full")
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
    for (lifetime, path) in [
        (json!({ "persistent": true }), "ttlSeconds"),
        (json!({}), "deleteAfterSeconds"),
    ] {
        let without_end = refused(&node, &in_project("lab", &lifetime)).await;
        assert_eq!(without_end[0].0, path);
        assert!(
            without_end[0].1.contains("without an end"),
            "{without_end:?}"
        );
    }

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
    let spec = json!({ "persistent": true, "cpu": { "vcpus": 3 }, "memory": { "mib": 512 } });
    let vm = node.made(in_project("default", &spec)).await;
    world.clock.pass(Millis(5_000));
    settings(
        &fleet,
        json!({ "limits": { "vm": {
            "vcpus": 2, "memoryMib": 1024, "ttlSeconds": 60, "persistent": false,
        } } }),
    );

    let now = node.vm(vm).await;
    let message = over_limit(&now).unwrap();
    for path in ["cpu.vcpus", "ttlSeconds", "persistent"] {
        assert!(message.contains(path), "{message}");
    }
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
///
/// shows node.limits on any
/// refuses node.limits on any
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

/// Nobody else knows of this limit when they decide who may make the VM.
///
/// refuses node.limits on any
#[tokio::test]
async fn the_file_of_a_node_can_say_that_no_vm_stays() {
    let mut world = World::new();
    let limits = "limits.vm = { persistent = false, deleteAfterSeconds = 3600 }";
    world.config = NodeConfig::parse(limits).unwrap();
    let (node, _fleet) = world.boot_in_fleet().await;
    for stays in [json!({ "persistent": true }), json!({ "ttlSeconds": 60 })] {
        let over = refused(&node, &in_project("default", &stays)).await;
        assert_eq!(over.len(), 1, "{over:?}");
        assert_eq!(over[0].0, "persistent");
        assert!(over[0].1.contains("limits of the node"), "{over:?}");
    }
    let vm = node.made(in_project("default", &json!({}))).await;
    let vm = node.vm(vm).await;
    let end = vm.metadata.created_at.after(Millis(3_600_000));
    assert_eq!(vm.status.expires_at, Some(end));
    assert_eq!(vm.spec.protected, Some(false));
    let stays = node.change(id(&vm), json!({ "persistent": true })).await;
    assert_eq!(paths(&stays.unwrap_err()), ["persistent"]);
    let later = node.change(id(&vm), json!({ "deleteAfterSeconds": 3601 }));
    assert_eq!(paths(&later.await.unwrap_err()), ["deleteAfterSeconds"]);
}

/// refuses node.limits on any
#[tokio::test]
async fn the_file_of_a_node_can_limit_how_long_a_vm_waits_for_somebody() {
    let mut world = World::new();
    let limits = "limits.vm = { idleTimeoutSeconds = 1800, keepStoppedSeconds = 3600 }";
    world.config = NodeConfig::parse(limits).unwrap();
    let (node, _fleet) = world.boot_in_fleet().await;
    // They concern no VM that stays.
    let stays = node.made(in_project("default", &json!({ "persistent": true })));
    let stays = node.vm(stays.await).await.spec;
    assert_eq!(stays.idle_timeout_seconds, None);
    let timers = json!({ "idleTimeoutSeconds": 1801, "keepStoppedSeconds": 3601 });
    let over = refused(&node, &in_project("default", &timers)).await;
    let over: Vec<_> = over.iter().map(|(path, _)| &**path).collect();
    assert_eq!(over, ["idleTimeoutSeconds", "keepStoppedSeconds"]);
    let goes = json!({ "name": "goes", "spec": { "persistent": false } });
    let vm = node.vm(node.made(goes).await).await;
    assert_eq!(vm.spec.idle_timeout_seconds, Some(1800));
    assert_eq!(vm.spec.keep_stopped_seconds, Some(3600));
    for path in ["idleTimeoutSeconds", "keepStoppedSeconds"] {
        assert_eq!(vm.status.origins[path].cut_by.unwrap().key(), "node");
        let more = json!({ path: 3601 });
        let more = node.change(id(&vm), more).await;
        assert_eq!(paths(&more.unwrap_err()), [path]);
    }
}

/// Otherwise it would depend on the placement how long a VM runs that nobody uses.
///
/// shows node.limits on any
#[tokio::test]
async fn an_end_that_one_node_wants_changes_no_other_timer() {
    for (limits, end) in [
        ("", None),
        (
            "limits.vm = { deleteAfterSeconds = 2592000 }",
            Some(2_592_000),
        ),
    ] {
        let mut world = World::new();
        world.config = NodeConfig::parse(limits).unwrap();
        let (node, fleet) = world.boot_in_fleet().await;
        for (called, idle, keep_stopped) in [
            ("plain", None, None),
            ("idle", Some(7200), None),
            ("both", Some(7200), Some(86400)),
        ] {
            let defaults = json!({
                "persistent": false, "idleTimeoutSeconds": idle,
                "keepStoppedSeconds": keep_stopped,
            });
            settings(&fleet, json!({ "defaults": defaults }));
            let vm = node.made(json!({ "name": called, "spec": {} })).await;
            let made = CompleteSpec::try_from(node.vm(vm).await.spec).unwrap();
            let expected = Lifetime::Ephemeral {
                // What is built in.
                idle: idle.or(Some(3600)),
                keep_stopped: keep_stopped.or(Some(604_800)),
                delete_after: end,
            };
            assert_eq!(made.lifetime(), expected, "{defaults} under {limits:?}");
        }
    }
}

/// One project cannot fill a node, however small each of its VMs is.
#[tokio::test]
async fn all_vms_of_a_project_count_together() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    fleet.put("lab", &PolicySpec::Project(ProjectSpec::default()));
    settings(
        &fleet,
        json!({
            "limits": { "perNode": { "vcpus": 6, "diskGib": 5 } },
            "projectLimits": { "lab": { "perNode": { "vms": 2, "vcpus": 4 } } },
        }),
    );
    let digest = world.storage.add_image("debian", 3);
    let body = |project: &str, called: &str, vcpus: u16, disk: Value| {
        json!({
            "name": called, "project": project,
            "spec": {
                "cpu": { "vcpus": vcpus }, "disks": { "root": disk }, "protected": false,
            },
        })
    };
    let blank = |size: u64| json!({ "source": "blank", "size": size });
    let full = async |body: Value| match node.reserve(node.new_id(), &body).await.unwrap() {
        ReserveReply::Refuse(Refusal {
            // Another node may have room for the project.
            class: RefusalClass::Capacity,
            reason,
            ..
        }) => reason,
        reply => panic!("{reply:?}"),
    };
    // Nobody has the size of the image in the spec.
    let mut first = body("lab", "one", 2, json!({ "source": { "image": "debian" } }));
    first["pins"] = json!({ "debian": digest });
    let first = node.made(first).await;
    assert_eq!(
        full(body("lab", "two", 3, blank(1))).await,
        "cpu.vcpus: the limits that the fleet has for the project allow at most 4 vCPUs for all VMs \
         of the project lab on one node, and here it would have 5"
    );
    let reason = full(body("lab", "two", 2, blank(3))).await;
    assert!(
        reason.starts_with("disks: the limits of the fleet"),
        "{reason}"
    );
    let second = node.made(body("lab", "two", 1, blank(1))).await;

    // One that is off still counts, and so does a copy.
    node.power(second, PowerVerb::Stop).await;
    let reason = full(body("lab", "three", 1, blank(1))).await;
    assert!(reason.starts_with("project: "), "{reason}");
    let refused = node.copy_to(second, "lab").await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::NoCapacity);
    assert_eq!(refused.fields[0].path, "project");

    let more = node.change(second, json!({ "cpu": { "vcpus": 3 } })).await;
    let more = more.unwrap_err();
    assert_eq!((more.code, more.fields.len()), (ProblemCode::NoCapacity, 1));
    node.change(second, json!({ "cpu": { "vcpus": 2 } }))
        .await
        .unwrap();
    let copy = node.copy_to(second, "default").await.unwrap();
    node.eventually("the copy is made", async || {
        let status = node.vm(second).await.status;
        status.lock.is_none().then_some(())
    })
    .await;
    assert_eq!(copy.metadata.project, Some(name("default")));

    // Whoever has more than a later limit keeps it, and can start and change it.
    settings(
        &fleet,
        json!({ "limits": { "perNode": { "vms": 1, "vcpus": 1 } } }),
    );
    node.power(second, PowerVerb::Start).await;
    node.change(first, json!({ "cpu": { "weight": 50 } }))
        .await
        .unwrap();
    let refused = full(body("lab", "three", 1, blank(1))).await;
    assert!(refused.contains("at most 1 VMs"), "{refused}");
    for vm in [first, second] {
        let permit = node.on("vm.delete", vm).await;
        let deleted = node.vms.delete(&permit, DeleteOptions::default()).await;
        assert_eq!(node.finished(&deleted.unwrap()).await.error, None);
    }
    node.made(body("lab", "three", 1, blank(1))).await;
}

/// Whoever makes a volume larger says nothing about the VM that has it.
#[tokio::test]
async fn a_volume_that_grows_counts_for_the_project() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    settings(&fleet, json!({ "limits": { "perNode": { "diskGib": 5 } } }));
    let volume = node.add_volume("data", 2).await;
    let root = |size: u64| json!({ "root": { "source": "blank", "size": size } });
    let mut disks = root(1);
    disks["data"] = json!({ "source": { "volume": "data" } });
    let vm = node.made(create("one", json!({ "disks": disks }))).await;
    let is_full = |refused: Problem| {
        assert_eq!(refused.code, ProblemCode::NoCapacity, "{refused:?}");
        assert!(refused.detail.contains("at most 5 GiB"), "{refused:?}");
    };
    for dry_run in [true, false] {
        let grow = async |size| {
            let growth = Growth {
                volume,
                size: GiB(size),
                is_on_image: false,
            };
            node.vms.grow_volume(growth, dry_run).await
        };
        is_full(grow(5).await.unwrap_err());
        grow(4).await.unwrap();
    }
    is_full(
        node.change(vm, json!({ "disks": root(2) }))
            .await
            .unwrap_err(),
    );
}

fn vcpus(vcpus: u16) -> Value {
    json!({ "cpu": { "vcpus": vcpus } })
}

/// Another VM of the project, which has a limit of four vCPUs on this node.
async fn has_room(node: &Node, vcpus: u16) -> bool {
    let body = create("another", self::vcpus(vcpus));
    match node.reserve(node.new_id(), &body).await.unwrap() {
        ReserveReply::Reserved(_) => true,
        ReserveReply::Refuse(refusal) => {
            assert!(refusal.reason.contains("at most 4 vCPUs"), "{refusal:?}");
            false
        }
        reply => panic!("{reply:?}"),
    }
}

/// The VM gets back what it had.
#[tokio::test]
async fn nobody_gets_the_room_of_a_change_that_can_still_fail() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let four = json!({ "limits": { "perNode": { "vcpus": 4 } } });
    settings(&fleet, four);
    let vm = node.made(create("one", vcpus(4))).await;
    node.power(vm, PowerVerb::Stop).await;

    let gate = world.host.hold_next(is_apply);
    world.host.fake.refuse_next(is_apply, full_disk());
    let meanwhile = async {
        gate.reached.notified().await;
        assert!(!has_room(&node, 3).await);
        // That it is refused changes nothing either.
        let (permit, options) = (node.on("vm.start", vm).await, PowerOptions::default());
        let start = node.vms.power(&permit, PowerVerb::Start, options).await;
        assert_eq!(start.unwrap_err().code, ProblemCode::Locked);
        assert!(!has_room(&node, 3).await);
        gate.open.notify_one();
    };
    let (changed, ()) = tokio::join!(node.change(vm, vcpus(1)), meanwhile);
    assert_eq!(changed.unwrap_err().code, ProblemCode::NoCapacity);
    assert!(!has_room(&node, 1).await);

    node.change(vm, vcpus(1)).await.unwrap();
    assert!(!has_room(&node, 4).await);
    assert!(has_room(&node, 3).await);
}

/// Whoever looks at the record of a VM that is being made has to see how large its image is.
#[tokio::test]
async fn a_disk_counts_before_the_host_has_made_it() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    let digest = world.storage.add_image("debian", 3);
    let root = json!({ "source": { "image": "debian" } });
    let mut body = create("one", json!({ "disks": { "root": root } }));
    body["pins"] = json!({ "debian": digest });
    let gate = Arc::new(Gate::default());
    *world.storage.slow.lock().unwrap() = Some(gate.clone());
    let made = node.begin(node.new_id(), body).await;
    gate.reached.notified().await;
    settings(&fleet, json!({ "limits": { "perNode": { "diskGib": 5 } } }));
    let options = WriteOptions::default();
    let label = PatchVm {
        switch_backend: None,
        labels: Some(serde_json::from_value(json!({ "tier": "front" })).unwrap()),
        spec: None,
    };
    let permit = node.on("vm.patch", id(&made.vm)).await;
    node.vms.patch(&permit, label, options).await.unwrap();
    let blank = json!({ "disks": { "root": { "source": "blank", "size": 3 } } });
    let reply = node.reserve(node.new_id(), &create("two", blank)).await;
    let Ok(ReserveReply::Refuse(refusal)) = reply else {
        panic!("{reply:?}");
    };
    assert!(refusal.reason.contains("at most 5 GiB"), "{refusal:?}");
    gate.open.notify_one();
    assert_eq!(node.finished(&made.operation).await.error, None);
}

#[test]
fn nor_does_anybody_get_it_after_a_crash() {
    let world = World::new();
    let four = json!({ "limits": { "perNode": { "vcpus": 4 } } });
    let vm = roostd(async {
        let (node, fleet) = world.boot_in_fleet().await;
        settings(&fleet, four.clone());
        let vm = node.made(create("one", vcpus(4))).await;
        node.power(vm, PowerVerb::Stop).await;
        world.host.cut(Some(Cut {
            calls_before: 0,
            works: false,
        }));
        let change = node.change(vm, vcpus(1));
        tokio::select! {
            changed = change => panic!("{changed:?}"),
            () = world.host.hangs.notified() => {}
        }
        vm
    });
    world.host.cut(None);
    let gate = world.host.hold_next(is_apply);
    world.host.fake.refuse_next(is_apply, full_disk());
    roostd(async {
        let (node, fleet) = world.boot_in_fleet().await;
        settings(&fleet, four);
        gate.reached.notified().await;
        assert!(!has_room(&node, 3).await);
        gate.open.notify_one();
        let vm = node.settled(vm, VmPhase::Stopped).await;
        assert_eq!(vm.spec.cpu.vcpus, Some(4));
        assert!(!has_room(&node, 1).await);
    });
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

/// Whoever sets one thinks of new VMs, and somebody would lose an old one.
#[test]
fn no_default_reaches_a_vm_that_is_there() {
    let world = World::new();
    let lifetime = |vm: &Vm| {
        let origins = vm.status.origins.iter();
        let origins = origins.filter(|(path, _)| Lifetime::has(path));
        let origins: Vec<_> = origins
            .map(|(path, origin)| (path.clone(), *origin))
            .collect();
        let spec = CompleteSpec::try_from(vm.spec.clone()).unwrap();
        (spec.lifetime(), spec.protected(), spec.reach(), origins)
    };
    let short = json!({ "persistent": false, "idleTimeoutSeconds": 300, "keepStoppedSeconds": 0 });
    let vms = roostd(async {
        let (node, fleet) = world.boot_in_fleet().await;
        let mut vms = Vec::new();
        for (called, spec, defaults) in [
            ("plain", json!({}), json!({ "keepStoppedSeconds": 86400 })),
            ("new", json!({}), json!({})),
            ("kept", json!({}), json!({ "persistent": true })),
            ("chosen", json!({ "persistent": true }), short.clone()),
            (
                "job",
                json!({}),
                json!({ "persistent": false, "keepStoppedSeconds": 86400 }),
            ),
            ("own", json!({ "idleTimeoutSeconds": 900 }), json!({})),
            (
                "ends",
                json!({ "deleteAfterSeconds": 86400 }),
                short.clone(),
            ),
        ] {
            settings(&fleet, json!({ "defaults": defaults }));
            let vm = node.made(json!({ "name": called, "spec": spec })).await;
            vms.push((vm, lifetime(&node.vm(vm).await)));
        }
        // As a version of roost stored it in which every VM stayed by default.
        let old = json!({ "name": "old", "spec": { "persistent": true } });
        let old = node.made(old).await;
        node.rewrite(old, |row| {
            row["definition"]["origins"]["persistent"] = json!({ "from": "builtIn" });
        })
        .await;
        vms.push((old, lifetime(&node.vm(old).await)));
        vms
    });
    let is_ephemeral: Vec<_> = (vms.iter())
        .map(|(_, (lifetime, ..))| lifetime.is_ephemeral())
        .collect();
    let goes = [true, true, false, false, true, true, true, false];
    assert_eq!(is_ephemeral, goes);
    for (n, defaults) in [short, json!({ "persistent": true }), json!({})]
        .into_iter()
        .enumerate()
    {
        roostd(async {
            let (node, fleet) = world.boot_in_fleet().await;
            settings(&fleet, json!({ "defaults": defaults }));
            for (vm, before) in &vms {
                assert_eq!(
                    lifetime(&node.vm(*vm).await),
                    *before,
                    "a restart, {defaults}"
                );
                for verb in [PowerVerb::Stop, PowerVerb::Start] {
                    node.power(*vm, verb).await;
                }
                node.label(*vm, &format!("round-{n}")).await.unwrap();
                node.change(*vm, json!({ "memory": { "mib": 512 + n } }))
                    .await
                    .unwrap();
                assert_eq!(lifetime(&node.vm(*vm).await), *before, "{defaults}");
            }
        });
    }
}

#[tokio::test]
async fn a_copy_has_to_fit_the_limits_of_its_project() {
    let world = World::new();
    let (node, fleet) = world.boot_in_fleet().await;
    fleet.put("lab", &PolicySpec::Project(ProjectSpec::default()));
    let spec = json!({
        "persistent": true,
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
