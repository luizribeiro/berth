//! How long a VM lives: what a node makes of a VM that a former roost stored, and what it does not
//! do for a VM that is deleted by itself.
#![allow(clippy::unwrap_used)]

mod common;

use roost_api::{PatchVm, ProblemCode, PutVm};
use roost_auth::{Privilege, Target};
use roost_service::{PowerVerb, WriteOptions};
use roost_spec::VmPhase;
use roost_types::{Millis, NodeId, VmId};
use serde_json::json;

use common::{Node, World, id, name};

const HOUR: u64 = 60 * 60;
const DAY: u64 = 24 * HOUR;

fn seconds(seconds: u64) -> Millis {
    Millis(seconds * 1_000)
}

/// What a node wrote down before there was a word for a VM that stays.
async fn as_stored_before(node: &Node, vm: VmId) {
    node.rewrite(vm, |row| {
        let definition = &mut row["definition"];
        let spec = definition["spec"].as_object_mut().unwrap();
        let persistent = spec.remove("persistent").unwrap();
        if let Some(end) = spec.remove("deleteAfterSeconds") {
            spec.insert("ttlSeconds".into(), end);
        }
        let end = if persistent == true { "stop" } else { "delete" };
        spec.insert("onExpire".into(), json!(end));
        let origins = definition["origins"].as_object_mut().unwrap();
        for (now, then) in [
            ("persistent", "onExpire"),
            ("deleteAfterSeconds", "ttlSeconds"),
        ] {
            let origin = origins.remove(now);
            origins.extend(origin.map(|origin| (then.to_owned(), origin)));
        }
    })
    .await;
}

async fn spec_hash(node: &Node, vm: VmId) -> String {
    let records = node.vms.records().await.unwrap();
    let mut records = records
        .iter()
        .map(|record| record.peek_unverified().unwrap());
    let record = records.find(|record| record.vm == vm).unwrap();
    record.spec_hash.to_string()
}

#[tokio::test]
async fn a_vm_from_before_the_timers_lives_as_long_as_it_did() {
    let world = World::new();
    let node = world.boot().await;
    let mut vms = Vec::new();
    for (called, spec, shown) in [
        ("stays", json!({}), json!({ "persistent": true })),
        (
            "stops",
            json!({ "ttlSeconds": 7200 }),
            json!({ "persistent": true, "ttlSeconds": 7200, "onExpire": "stop" }),
        ),
        (
            "hour",
            json!({ "onExpire": "delete" }),
            json!({ "persistent": false, "deleteAfterSeconds": 3600 }),
        ),
        (
            "goes",
            json!({ "onExpire": "delete", "ttlSeconds": 7200 }),
            json!({ "persistent": false, "deleteAfterSeconds": 7200 }),
        ),
    ] {
        let vm = id(&node.create(called, spec).await);
        node.settled(vm, VmPhase::Running).await;
        let new = node.vm(vm).await;
        as_stored_before(&node, vm).await;
        let (before, hash) = (node.vm(vm).await, spec_hash(&node, vm).await);
        // It is shown like a new one.
        assert_eq!(before.spec, new.spec);
        assert_eq!(before.status.origins, new.status.origins);
        assert_eq!(before.status.expires_at, new.status.expires_at);
        let spec = serde_json::to_value(&before.spec).unwrap();
        for word in [
            "persistent",
            "idleTimeoutSeconds",
            "keepStoppedSeconds",
            "deleteAfterSeconds",
            "ttlSeconds",
            "onExpire",
        ] {
            assert_eq!(spec.get(word), shown.get(word), "{word} of {called}");
        }

        let permit = node.on("vm.patch", vm).await;
        let labels = PatchVm {
            switch_backend: None,
            labels: Some(serde_json::from_value(json!({ "is": "old" })).unwrap()),
            spec: None,
        };
        let labels = node.vms.patch(&permit, labels, WriteOptions::default());
        let labelled = labels.await.unwrap();
        assert!(labelled.changed);
        let permit = node.on("vm.put", vm).await;
        let read = PutVm {
            labels: labelled.object.metadata.labels.clone(),
            spec: labelled.object.spec.clone(),
        };
        let read = node.vms.put(&permit, read, WriteOptions::default()).await;
        assert!(!read.unwrap().changed, "{called}");
        let after = node.vm(vm).await;
        assert_eq!(after.spec, before.spec);
        assert_eq!(after.metadata.generation, before.metadata.generation);
        // Other nodes compare it, and a move that is under way depends on it.
        assert_eq!(spec_hash(&node, vm).await, hash);

        let memory = json!({ "memory": { "mib": 512 } });
        let changed = node.patch(vm, memory, WriteOptions::default()).await;
        let changed = changed.unwrap().object;
        let mut expected = before.spec.clone();
        expected.memory.mib = Some(roost_types::MiB(512));
        assert_eq!(changed.spec, expected);
        assert_eq!(changed.status.expires_at, before.status.expires_at);
        assert_ne!(spec_hash(&node, vm).await, hash);
        if called != "stays" {
            // The timer has to work on what was stored then.
            as_stored_before(&node, vm).await;
        }
        vms.push((called, vm));
    }
    let left = async || {
        let all = node.vms.list(&node.admin()).await.unwrap();
        let names = vms
            .iter()
            .filter(|(_, vm)| all.iter().any(|other| id(other) == *vm));
        names.map(|(called, _)| *called).collect::<Vec<_>>()
    };
    world.clock.pass(seconds(HOUR + 1));
    node.eventually("the hour is over", async || {
        (left().await == ["stays", "stops", "goes"]).then_some(())
    })
    .await;
    world.clock.pass(seconds(HOUR));
    node.eventually("the other one is gone", async || {
        (left().await == ["stays", "stops"]).then_some(())
    })
    .await;
    node.settled(vms[1].1, VmPhase::Stopped).await;
    assert_eq!(node.vm(vms[0].1).await.status.phase, VmPhase::Running);
}

#[tokio::test]
async fn only_a_new_vm_is_cut_to_what_is_allowed_now() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node
        .create("web", json!({ "deleteAfterSeconds": 3600 }))
        .await);
    node.settled(vm, VmPhase::Running).await;
    let years = 1_000 * DAY;
    node.rewrite(vm, move |row| {
        row["definition"]["spec"]["deleteAfterSeconds"] = json!(years);
    })
    .await;
    node.power(vm, PowerVerb::Stop).await;
    let memory = json!({ "memory": { "mib": 512 } });
    let changed = node.patch(vm, memory, WriteOptions::default()).await;
    let changed = changed.unwrap().object;
    assert_eq!(changed.spec.delete_after_seconds, Some(years));

    let permit = node.on_with("vm.clone", vm, &[Privilege::VmCredentials]);
    let copy = node.copy(&permit.await, vm, node.a_clone("copy")).await;
    let copy = node.vm(id(&copy.unwrap().vm)).await;
    assert_eq!(copy.spec.persistent, Some(false));
    assert_eq!(copy.spec.delete_after_seconds, Some(90 * DAY));
    let end = copy.metadata.created_at.0 + 90 * DAY * 1_000;
    assert_eq!(copy.status.expires_at.unwrap().0, end);
}

/// It counts from the creation, so the number alone does not say how far away it is.
#[tokio::test]
async fn an_old_vm_can_be_deleted_in_two_hours() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    world.clock.pass(seconds(100 * DAY));
    let end = async |after: u64| {
        let change = json!({ "deleteAfterSeconds": after, "protected": false });
        node.patch(vm, change, WriteOptions::default()).await
    };
    let refused = end(200 * DAY).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Unprocessable);
    assert_eq!(refused.fields[0].path, "deleteAfterSeconds");
    end(100 * DAY + 2 * HOUR).await.unwrap();
    world.host.looked().await;
    assert_eq!(node.vm(vm).await.status.phase, VmPhase::Running);
    world.clock.pass(seconds(2 * HOUR + 1));
    node.eventually("the VM is gone", async || {
        let all = node.vms.list(&node.admin()).await.unwrap();
        all.is_empty().then_some(())
    })
    .await;
}

/// Whoever has one right could do the other thing with it otherwise.
#[tokio::test]
async fn a_change_that_stops_and_deletes_a_vm_sooner_takes_both_rights() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({ "protected": false })).await);
    let sooner = json!({ "persistent": false, "idleTimeoutSeconds": 600 });
    let change = async |rights: &[Privilege]| {
        let patch = PatchVm {
            switch_backend: None,
            labels: None,
            spec: Some(sooner.clone()),
        };
        let permit = node.on_with("vm.patch", vm, rights).await;
        node.vms
            .patch(&permit, patch, WriteOptions::default())
            .await
    };
    for right in [Privilege::VmPower, Privilege::VmDelete] {
        assert!(change(&[right]).await.is_err(), "{right:?}");
        assert_eq!(node.vm(vm).await.spec.persistent, Some(true));
    }
    let changed = change(&[Privilege::VmPower, Privilege::VmDelete]).await;
    assert_eq!(changed.unwrap().object.spec.persistent, Some(false));
}

/// Its data would be gone at its end, with the snapshots or on another node.
#[tokio::test]
async fn an_ephemeral_vm_says_how_it_could_be_moved() {
    let world = World::new();
    let node = world.boot().await;
    let there = NodeId::new([9; 16]);
    let blockers = async |vm: VmId| {
        let target = node.on("vm.move", vm).await.target().clone();
        let roster = node.deps.late.fleet().unwrap().roster();
        let context = roster.auth(node.me(), node.deps.clock.now());
        let uses = [
            (Privilege::VmPower, target.clone()),
            (Privilege::VmCreate, Target::new_vm(name("default"), there)),
        ];
        let permit = node.permit_for(&context, &node.admin(), "vm.move", &target, &uses, None);
        let seen = node.vm(vm).await.metadata.resource_version;
        let source = node.vms.source().unwrap();
        let outgoing = source.inspect(&permit, there, &seen, None).await.unwrap();
        let found = outgoing.blockers.iter();
        let found = found.filter(|reason| reason.contains("cannot move"));
        found.cloned().collect::<Vec<_>>()
    };
    for (called, spec, reason) in [
        ("stays", json!({}), None),
        ("stops", json!({ "ttlSeconds": 7200 }), Some("stop time")),
        (
            "goes",
            json!({ "deleteAfterSeconds": 7200 }),
            Some("--persistent"),
        ),
    ] {
        let vm = id(&node.create(called, spec).await);
        let found = blockers(vm).await;
        assert_eq!(found.len(), usize::from(reason.is_some()), "{found:?}");
        assert!(reason.is_none_or(|reason| found[0].contains(reason)));
    }
}
