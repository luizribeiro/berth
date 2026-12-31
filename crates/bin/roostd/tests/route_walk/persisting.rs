//! A VM that stays until somebody deletes it takes `vm.persist`, whichever way somebody tries it.

use std::sync::atomic::Ordering;

use http::StatusCode;
use roost_api::{ProblemCode, Vm, ops};
use roost_auth::{BuiltinRole, FleetSettings, PolicySpec, Privilege, RoleSpec};
use roost_types::VmId;
use serde_json::{Value, json};

use crate::world::{Answer, Caller, World, acl, code, request, root, user};

/// Operates everything, and has no `vm.persist`.
const TEMPORARY: Caller = Caller::Keyless;

const WORDS: [&str; 4] = ["persistent", "ttlSeconds", "onExpire", "deleteAfterSeconds"];

async fn world() -> World {
    let world = World::new().await;
    let mut privileges = BuiltinRole::Operator.privileges();
    privileges.remove(&Privilege::VmPersist);
    let role = RoleSpec {
        privileges,
        ..RoleSpec::default()
    };
    world.fleet.put("keyless", &PolicySpec::Role(role));
    world
}

/// For all VMs of the fleet.
fn limit(world: &World, vm: &Value) {
    let limits = json!({ "limits": { "vm": vm } });
    let settings: FleetSettings = serde_json::from_value(limits).unwrap();
    world.fleet.put("fleet", &PolicySpec::Settings(settings));
}

fn ends(seconds: u32) -> Value {
    json!({ "deleteAfterSeconds": seconds, "protected": false })
}

/// Every wording that makes a new VM persistent.
fn lasting() -> [Value; 5] {
    [
        json!({}),
        json!({ "persistent": true }),
        json!({ "ttlSeconds": 3600 }),
        json!({ "ttlSeconds": 3600, "onExpire": "stop" }),
        json!({ "persistent": true, "ttlSeconds": 3600 }),
    ]
}

fn assert_refused(answer: &Answer) {
    assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
    assert_eq!(code(&answer.body), Some(ProblemCode::Forbidden));
    let detail = answer.body["detail"].as_str().unwrap();
    assert!(detail.contains("vm.persist"), "{detail}");
    let hint = answer.body["hint"].as_str().unwrap();
    assert!(hint.contains("--delete-after"), "{hint}");
}

fn assert_done(answer: &Answer) {
    assert!(answer.status.is_success(), "{}", answer.body);
}

async fn stop(world: &World, vm: &Vm) {
    world.idle(vm).await;
    let path = format!("/v1/vms/{}/stop?force=true", vm.metadata.id);
    assert_done(
        &world
            .send(root(), request("POST", &path, &Value::Null))
            .await,
    );
    world.idle(vm).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_vm_that_stays_takes_a_right_of_its_own() {
    let world = world().await;
    for (n, spec) in lasting().into_iter().enumerate() {
        assert_refused(&world.create_as(TEMPORARY, &format!("no-{n}"), &spec).await);
        assert_done(&(world.create_as(Caller::Admin, &format!("yes-{n}"), &spec)).await);
        let plan = json!({ "project": "lab", "spec": spec });
        let plan = request("POST", "/v1/placement/plan", &plan);
        assert_refused(&world.ask(TEMPORARY, ops::PLACEMENT_PLAN.spec, plan).await);
    }
    for (called, spec) in [
        ("old", json!({ "ttlSeconds": 3600, "onExpire": "delete" })),
        ("hour", json!({ "onExpire": "delete" })),
        ("job", ends(3600)),
    ] {
        let made = world.create_as(TEMPORARY, called, &spec).await;
        assert_done(&made);
        assert_eq!(made.body["vm"]["spec"]["persistent"], false);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_change_that_keeps_a_vm_takes_the_right() {
    let world = world().await;
    assert_done(&world.create_as(TEMPORARY, "job", &ends(90_000)).await);
    let job = world.vm_named("job").await;
    let path = format!("/v1/vms/{}", job.metadata.id);
    let put = async |caller, end: &Value| {
        let before = world.idle(&job).await;
        let mut spec = serde_json::to_value(&before.spec).unwrap();
        for word in WORDS {
            spec[word] = end[word].clone();
        }
        let put = request("PUT", &path, &json!({ "spec": spec }));
        world.ask(caller, ops::VM_PUT.spec, put).await
    };
    let forever = json!({ "persistent": true, "deleteAfterSeconds": null });
    let stops = json!({ "ttlSeconds": 100_000, "onExpire": "stop" });
    let hidden = json!({ "persistent": true, "cpu": { "vcpus": 3 } });
    for change in [&forever, &stops, &hidden] {
        assert_refused(&world.change_as(TEMPORARY, &job, change).await);
    }
    for end in [&forever, &stops] {
        assert_refused(&put(TEMPORARY, end).await);
    }
    // Which says nothing about the lifetime.
    let silent = put(TEMPORARY, &json!({})).await;
    assert_done(&silent);
    assert_eq!(silent.body["changed"], false);
    assert_eq!(world.idle(&job).await.spec, job.spec);
    // The rest of an ephemeral VM is theirs to change, and so is a later end.
    for change in [json!({ "cpu": { "vcpus": 3 } }), ends(100_000)] {
        assert_done(&world.change_as(TEMPORARY, &job, &change).await);
    }

    assert_done(&world.change_as(Caller::Admin, &job, &forever).await);
    // It is persistent already, and stays so with a stop time.
    let rest = json!({ "cpu": { "vcpus": 2 } });
    for change in [&forever, &rest, &stops] {
        let changed = world.change_as(TEMPORARY, &job, change).await;
        assert_done(&changed);
        assert_eq!(changed.body["object"]["spec"]["persistent"], true);
    }
    assert_done(&put(TEMPORARY, &json!({ "ttlSeconds": 200_000 })).await);
    // Whoever may not keep a VM may still give one up, and then not take that back.
    assert_done(&world.change_as(TEMPORARY, &job, &ends(3600)).await);
    assert_refused(&world.change_as(TEMPORARY, &job, &forever).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_right_on_one_vm_keeps_that_vm_and_makes_no_other() {
    let world = world().await;
    for called in ["job", "other"] {
        assert_done(&world.create_as(TEMPORARY, called, &ends(3600)).await);
    }
    let (job, other) = (world.vm_named("job").await, world.vm_named("other").await);
    let role = RoleSpec {
        privileges: [Privilege::VmPersist].into(),
        ..RoleSpec::default()
    };
    world.fleet.put("keeper", &PolicySpec::Role(role));
    let path = format!("/vms/{}", job.metadata.id);
    world
        .fleet
        .put("kay-job", &acl(&path, user("kay"), "keeper"));
    let stays = json!({ "persistent": true });
    assert_done(&world.change_as(TEMPORARY, &job, &stays).await);
    assert_refused(&world.change_as(TEMPORARY, &other, &stays).await);
    assert_refused(&world.create_as(TEMPORARY, "new", &json!({})).await);
}

/// Whoever got no answer sends the same request again, and by then plain VMs can stay.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_create_finds_its_vm_without_the_right() {
    let world = world().await;
    // The node signs for whoever has an account on its host.
    let local = Caller::LocalViewer;
    (world.fleet).put("vera", &acl("/", user("vera"), "keyless"));
    let body = |called: &str| {
        let id = VmId::new(world.deps.clock.now(), rand::random());
        json!({ "id": id, "name": called, "project": "lab", "spec": {
            "cpu": { "vcpus": 3 }, "memory": { "mib": 128 },
        } })
    };
    let create = async |by: Caller, body: &Value| {
        let request = request("POST", "/v1/vms", body);
        world.ask(by, ops::VM_CREATE.spec, request).await
    };
    let hour = json!({ "persistent": false, "deleteAfterSeconds": 3600 });
    limit(&world, &hour);
    let made = [(TEMPORARY, body("signed")), (local, body("unsigned"))];
    for (by, body) in &made {
        assert_done(&create(*by, body).await);
    }
    let mut fewer = hour;
    fewer["vcpus"] = json!(2);
    for limits in [fewer, json!({})] {
        limit(&world, &limits);
        for (by, body) in &made {
            let again = create(*by, body).await;
            assert_done(&again);
            let vm = &again.body["vm"];
            assert_eq!(vm["metadata"]["id"], body["id"]);
            assert_eq!(vm["spec"]["persistent"], false);
            let plan = json!({ "id": body["id"], "project": "lab", "spec": body["spec"] });
            let plan = request("POST", "/v1/placement/plan", &plan);
            assert_done(&world.ask(*by, ops::PLACEMENT_PLAN.spec, plan).await);
        }
    }
    for (by, made) in &made {
        assert_refused(&create(*by, &body("new")).await);
        // Whoever says that the VM stays did not make this one.
        let mut stays = made.clone();
        stays["spec"]["persistent"] = json!(true);
        assert_refused(&create(*by, &stays).await);
    }
}

/// Then the node that would make it has the last word.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_only_may_have_made_a_vm_makes_none_without_the_right() {
    let world = world().await;
    let every = Privilege::ALL.iter().copied();
    let most = every.filter(|one| one.fits_a_role() && *one != Privilege::VmPersist);
    let role = RoleSpec {
        privileges: most.collect(),
        ..RoleSpec::default()
    };
    world.fleet.put("keyless", &PolicySpec::Role(role));
    (world.fleet).put("vera", &acl("/", user("vera"), "keyless"));
    world.is_unsure.store(true, Ordering::Relaxed);
    for (by, own) in [(TEMPORARY, "signed"), (Caller::LocalViewer, "unsigned")] {
        let refused = world.create_as(by, "web", &json!({})).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
        let detail = refused.body["detail"].as_str().unwrap();
        assert!(detail.contains("vm.persist"), "{detail}");
        for words in &lasting()[1..] {
            assert_refused(&world.create_as(by, "web", words).await);
        }
        assert_done(&world.create_as(by, own, &ends(60)).await);
    }
    // The name is still free, and whoever has the right hears nothing of all that.
    assert_done(&world.create_as(Caller::Admin, "web", &json!({})).await);

    let web = world.vm_named("web").await;
    stop(&world, &web).await;
    let path = format!("/v1/vms/{}/clone", web.metadata.id);
    let id = VmId::new(world.deps.clock.now(), rand::random());
    let copy = request("POST", &path, &json!({ "id": id, "name": "copy" }));
    assert_refused(&world.ask(TEMPORARY, ops::VM_CLONE.spec, copy).await);
    let restore = world.call(ops::BACKUP_RESTORE.spec, &web);
    let node = format!("/nodes/{}/", world.me());
    let path = restore.uri().to_string().replace("/nodes/home/", &node);
    let mut body: Value = serde_json::from_slice(restore.body()).unwrap();
    (body["id"], body["spec"]["persistent"]) = (json!(id), json!(true));
    let restore = request("POST", &path, &body);
    assert_refused(&(world.ask(TEMPORARY, ops::BACKUP_RESTORE.spec, restore)).await);
}

/// A limit holds for everybody, also for root, and whoever has no right to keep a VM needs none under
/// it.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_keeps_a_new_vm_beyond_a_limit() {
    let world = world().await;
    let old = world.vm("old").await;
    stop(&world, &old).await;
    let spec = serde_json::to_value(&world.idle(&old).await.spec).unwrap();
    let hour = json!({ "persistent": false, "deleteAfterSeconds": 3600 });
    limit(&world, &hour);
    let assert_over = |answer: &Answer, path: &str| {
        let refused = StatusCode::UNPROCESSABLE_ENTITY;
        assert_eq!(answer.status, refused, "{path}: {}", answer.body);
        let field = &answer.body["fields"][0];
        assert_eq!(field["path"], path, "{}", answer.body);
        assert_eq!(field["code"], "over_limit", "{}", answer.body);
    };

    for (n, words) in [json!({}), json!({ "persistent": false }), ends(60)]
        .into_iter()
        .enumerate()
    {
        let made = world
            .create_as(TEMPORARY, &format!("job-{n}"), &words)
            .await;
        assert_done(&made);
        let vm = &made.body["vm"];
        assert_eq!(vm["spec"]["persistent"], false);
        let end = words.get("deleteAfterSeconds");
        let of_limit = json!({ "from": "limit", "cutBy": "fleet" });
        assert_eq!(
            vm["spec"]["deleteAfterSeconds"],
            *end.unwrap_or(&json!(3600))
        );
        // Nobody said of this VM that it has a short life.
        let reach = if end.is_some() { "internet" } else { "lan" };
        assert_eq!(vm["spec"]["nics"]["lan"]["reach"], reach);
        assert_eq!(
            vm["status"]["origins"].get("deleteAfterSeconds"),
            end.is_none().then_some(&of_limit)
        );
    }
    let job = world.vm_named("job-0").await;
    let job_path = format!("/v1/vms/{}", job.metadata.id);
    let before = serde_json::to_value(&world.idle(&job).await.spec).unwrap();
    for (who, by) in [("root", Caller::Root), ("admin", Caller::Admin)] {
        for words in &lasting()[1..] {
            assert_over(&world.create_as(by, who, words).await, "persistent");
            assert_over(&world.change_as(by, &job, words).await, "persistent");
            let mut spec = before.clone();
            for word in WORDS {
                spec[word] = words[word].clone();
            }
            // These go with the lifetime that the VM has.
            (spec["protected"], spec["nics"]) = (Value::Null, Value::Null);
            let put = request("PUT", &job_path, &json!({ "spec": spec }));
            assert_over(&world.ask(by, ops::VM_PUT.spec, put).await, "persistent");
        }
        assert_over(
            &world.create_as(by, who, &ends(3601)).await,
            "deleteAfterSeconds",
        );
        assert_over(
            &world.change_as(by, &job, &ends(3601)).await,
            "deleteAfterSeconds",
        );

        let path = format!("/v1/vms/{}/clone", old.metadata.id);
        let copy = request("POST", &path, &json!({ "name": who }));
        assert_over(&world.ask(by, ops::VM_CLONE.spec, copy).await, "persistent");
        let restore = world.call(ops::BACKUP_RESTORE.spec, &old);
        let node = format!("/nodes/{}/", world.me());
        let path = restore.uri().to_string().replace("/nodes/home/", &node);
        let mut body: Value = serde_json::from_slice(restore.body()).unwrap();
        body["name"] = json!(who);
        for word in WORDS {
            body["spec"][word] = spec[word].clone();
        }
        let restore = request("POST", &path, &body);
        assert_over(
            &world.ask(by, ops::BACKUP_RESTORE.spec, restore).await,
            "persistent",
        );
    }

    // It takes nothing from a VM that was there, and gives up only what its owner does.
    let cpus = json!({ "cpu": { "vcpus": 1 } });
    let kept = world.change_as(TEMPORARY, &old, &cpus).await;
    assert_done(&kept);
    assert_eq!(kept.body["object"]["spec"]["persistent"], true);
    assert_done(&world.change_as(Caller::Admin, &old, &ends(3600)).await);
    let stays = json!({ "persistent": true });
    assert_over(
        &world.change_as(Caller::Admin, &old, &stays).await,
        "persistent",
    );
}

/// Without a hard end in the limits, the VM lives for as long as somebody uses it.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_vm_that_may_not_stay_waits_for_somebody_who_uses_it() {
    let world = world().await;
    let web = world.vm("web").await;
    stop(&world, &web).await;
    limit(&world, &json!({ "persistent": false }));
    let plain = world.create_as(TEMPORARY, "job", &json!({})).await;
    let path = format!("/v1/vms/{}/clone", web.metadata.id);
    let clone = request(
        "POST",
        &path,
        &json!({ "name": "copy", "persistent": false }),
    );
    let copy = world.ask(TEMPORARY, ops::VM_CLONE.spec, clone).await;
    for made in [plain, copy] {
        assert_done(&made);
        let spec = &made.body["vm"]["spec"];
        assert_eq!(spec["persistent"], false);
        assert_eq!(spec["protected"], false);
        assert_eq!(spec["idleTimeoutSeconds"], 3_600);
        assert_eq!(spec["keepStoppedSeconds"], 604_800);
        assert_eq!(spec["deleteAfterSeconds"], Value::Null);
    }
}

/// They hold for everybody, are filled in for a new VM, and keep one that exists from getting more.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_makes_a_vm_wait_longer_than_a_limit_says() {
    let world = world().await;
    limit(
        &world,
        &json!({ "idleTimeoutSeconds": 1800, "keepStoppedSeconds": 3600 }),
    );
    let goes = json!({ "persistent": false });
    let made = world.create_as(TEMPORARY, "job", &goes).await;
    assert_done(&made);
    let (spec, origins) = (
        &made.body["vm"]["spec"],
        &made.body["vm"]["status"]["origins"],
    );
    let job = world.vm_named("job").await;
    let path = format!("/v1/vms/{}", job.metadata.id);
    let put = async |field: &str, value: Value| {
        let mut spec = serde_json::to_value(&world.idle(&job).await.spec).unwrap();
        spec[field] = value;
        let put = request("PUT", &path, &json!({ "spec": spec }));
        world.ask(Caller::Root, ops::VM_PUT.spec, put).await
    };
    for (field, most) in [("idleTimeoutSeconds", 1800), ("keepStoppedSeconds", 3600)] {
        assert_eq!(spec[field], most);
        assert_eq!(
            origins[field],
            json!({ "from": "builtIn", "cutBy": "fleet" })
        );
        let more = json!({ field: most + 1 });
        for over in [
            world.create_as(Caller::Root, "more", &more).await,
            world.change_as(Caller::Root, &job, &more).await,
            put(field, json!(most + 1)).await,
        ] {
            let status = StatusCode::UNPROCESSABLE_ENTITY;
            assert_eq!(over.status, status, "{}", over.body);
            assert_eq!(over.body["fields"][0]["path"], field, "{}", over.body);
            assert_eq!(over.body["fields"][0]["code"], "over_limit");
        }
        let same = put(field, json!(most)).await;
        assert_done(&same);
        assert_eq!(same.body["changed"], false);
        assert_done(&put(field, json!(most - 1)).await);
    }
    // A hard end does not stand in for a timer that the limits want.
    let end = json!({ "persistent": false, "deleteAfterSeconds": 60 });
    let made = world.create_as(TEMPORARY, "end", &end).await;
    assert_done(&made);
    let spec = &made.body["vm"]["spec"];
    assert_eq!(
        (&spec["idleTimeoutSeconds"], &spec["keepStoppedSeconds"]),
        (&json!(1800), &json!(3600))
    );
}

/// Only whoever says that a VM has a short life gets one that reaches the internet by itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_vm_that_goes_when_it_stops_reaches_the_internet() {
    let world = world().await;
    for (called, words, reach) in [
        ("plain", json!({ "persistent": false }), "lan"),
        ("idle", json!({ "idleTimeoutSeconds": 300 }), "lan"),
        ("kept", json!({ "keepStoppedSeconds": 60 }), "lan"),
        ("gone", json!({ "keepStoppedSeconds": 0 }), "internet"),
    ] {
        let made = world.create_as(TEMPORARY, called, &words).await;
        assert_done(&made);
        let spec = &made.body["vm"]["spec"];
        assert_eq!(spec["nics"]["lan"]["reach"], reach, "{words}");
    }
}

/// The copy has the lifetime of its original unless the request says otherwise.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_of_a_vm_that_stays_takes_the_right() {
    let world = world().await;
    // He may do everything with the original but keep its copy.
    let every = Privilege::ALL.iter().copied();
    let most = every.filter(|one| one.fits_a_role() && *one != Privilege::VmPersist);
    let role = RoleSpec {
        privileges: most.collect(),
        ..RoleSpec::default()
    };
    world.fleet.put("keyless", &PolicySpec::Role(role));
    let copy = async |of: &Vm, caller: Caller, called: &str, persistent: Option<bool>| {
        world.idle(of).await;
        let path = format!("/v1/vms/{}/clone", of.metadata.id);
        let clone = json!({ "name": called, "persistent": persistent });
        let clone = request("POST", &path, &clone);
        world.ask(caller, ops::VM_CLONE.spec, clone).await
    };
    for (called, end) in [("web", json!({})), ("clock", json!({ "ttlSeconds": 3600 }))] {
        assert_done(&world.create_as(Caller::Admin, called, &end).await);
        let vm = world.vm_named(called).await;
        stop(&world, &vm).await;
        assert_refused(&copy(&vm, TEMPORARY, "no", None).await);
        assert_done(&copy(&vm, Caller::Admin, &format!("{called}-2"), None).await);
    }
    let end = json!({ "deleteAfterSeconds": 3600 });
    assert_done(&world.create_as(TEMPORARY, "job", &end).await);
    let job = world.vm_named("job").await;
    stop(&world, &job).await;
    let copied = copy(&job, TEMPORARY, "job-2", None).await;
    assert_done(&copied);
    assert_eq!(copied.body["vm"]["spec"]["persistent"], false);

    // The copy can have a lifetime of its own.
    let stays = Some(true);
    assert_refused(&copy(&job, TEMPORARY, "no", stays).await);
    let kept = copy(&job, Caller::Admin, "job-3", stays).await;
    assert_done(&kept);
    let spec = &kept.body["vm"]["spec"];
    assert_eq!(
        (&spec["persistent"], &spec["protected"]),
        (&json!(true), &json!(true))
    );
    let web = world.vm_named("web").await;
    assert_eq!(web.spec.protected, Some(true));
    let limits = json!({ "limits": { "vm": { "deleteAfterSeconds": 3600 } } });
    let settings: FleetSettings = serde_json::from_value(limits).unwrap();
    world.fleet.put("fleet", &PolicySpec::Settings(settings));
    assert_refused(&copy(&web, TEMPORARY, "no", None).await);
    let copied = copy(&web, TEMPORARY, "web-3", Some(false)).await;
    assert_done(&copied);
    let spec = &copied.body["vm"]["spec"];
    assert_eq!(
        (&spec["persistent"], &spec["protected"]),
        (&json!(false), &json!(false))
    );
    assert_eq!(spec["deleteAfterSeconds"], 3600);
}

/// Whoever restores a backup sends the spec, so what the backup says decides nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_vm_from_a_backup_takes_the_right_if_it_stays() {
    let world = world().await;
    let every = Privilege::ALL.iter().copied();
    let most = every.filter(|one| one.fits_a_role() && *one != Privilege::VmPersist);
    let role = RoleSpec {
        privileges: most.collect(),
        ..RoleSpec::default()
    };
    world.fleet.put("keyless", &PolicySpec::Role(role));
    let web = world.vm("web").await;
    let op = ops::BACKUP_RESTORE.spec;
    let call = world.call(op, &web);
    let node = format!("/nodes/{}/", world.me());
    let path = call.uri().to_string().replace("/nodes/home/", &node);
    let body: Value = serde_json::from_slice(call.body()).unwrap();
    let restore = async |end: &Value| {
        let mut body = body.clone();
        for word in WORDS {
            body["spec"][word] = end[word].clone();
        }
        world
            .ask(TEMPORARY, op, request("POST", &path, &body))
            .await
    };
    for mut end in lasting() {
        // A restore has to say so.
        end["persistent"] = json!(true);
        assert_refused(&restore(&end).await);
    }
    let made = restore(&ends(3600)).await;
    assert_ne!(made.status, StatusCode::FORBIDDEN, "{}", made.body);
}
