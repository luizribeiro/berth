//! A client must be able to read what a server of the next release answers.

use proptest::prelude::*;
use roost_api::{
    AgentState, Applied, AuditRecord, EffectiveAccess, GuestKeys, Image, ImageState, Kind, List,
    Manifest, OpKind, Operation, OwnerInfo, PeerKind, PlanReply, Quota, StopReason, Verdict, Vm,
    VmCreated,
};
use roost_auth::{Creator, OwnerChain, OwnerLink, Privilege, PrivilegeSet};
use roost_spec::{Lifetime, VmPhase};
use roost_types::{Labels, NodeId, ObjectId, Sha256, UniqueName, UnixMillis, VmId};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

const VM: &str = "01a2a5a0-7c3c-7160-a2fd-63b0e8c2264b";

fn vm() -> Value {
    json!({
        "kind": "vm",
        "metadata": {
            "id": VM, "name": "web", "project": "default", "labels": {}, "generation": 1,
            "resourceVersion": "7", "managedBy": "nix", "createdAt": 0, "owner": null,
        },
        "spec": { "cpu": { "vcpus": 4 }, "cloudInit": { "userData": "#cloud-config\n" } },
        "status": {
            "phase": "running", "desiredPower": "running",
            "node": { "id": NodeId::new([1; 16]), "name": "attic" },
            "observedGeneration": 1, "incarnation": null,
            "lastStop": { "reason": "guest", "detail": "", "incarnation": VM, "at": 0 },
            "agent": { "state": "ready", "version": "1", "addresses": [] },
            "forwards": [], "pendingRestart": [], "expiresAt": null, "lock": null,
            "conditions": [], "missing": [], "userDataDigest": null, "abi": null,
        },
    })
}

fn operation() -> Value {
    json!({
        "id": VM, "node": NodeId::new([1; 16]), "vm": VM, "kind": "create", "state": "running",
        "error": null, "steps": [], "createdAt": 0, "finishedAt": null,
    })
}

fn read<T: DeserializeOwned>(json: &Value) -> T {
    serde_json::from_value(json.clone()).expect("readable")
}

#[test]
fn a_pool_may_offer_more_or_less_than_this_client_knows() {
    use roost_api::StoragePoolStatus;
    use roost_types::StorageCapability;

    let mut reply = json!({
        "node": NodeId::new([1; 16]), "total": 30, "used": 20, "free": 10,
    });
    let old: StoragePoolStatus = read(&reply);
    assert!(old.capabilities.is_empty());
    assert_eq!(serde_json::to_value(old).unwrap(), reply);
    reply["capabilities"] = json!(["storage.raw", "storage.future"]);
    let new: StoragePoolStatus = read(&reply);
    assert_eq!(new.capabilities, [StorageCapability::Raw].into());
}

/// Adds a field that this release does not know to every object, except where the keys are names
/// that somebody chose.
fn from_the_future(value: &mut Value) {
    const MAPS: &[&str] = &["labels", "disks", "nics", "forwards"];
    match value {
        Value::Object(fields) => {
            for (name, field) in fields.iter_mut() {
                if !MAPS.contains(&name.as_str()) {
                    from_the_future(field);
                }
            }
            fields.insert("addedLater".into(), json!({ "deep": [1] }));
        }
        Value::Array(items) => items.iter_mut().for_each(from_the_future),
        _ => {}
    }
}

fn survives<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(reply: &Value) {
    let today: T = read(reply);
    assert_eq!(
        read::<T>(&serde_json::to_value(&today).expect("JSON")),
        today
    );
    let mut tomorrow = reply.clone();
    from_the_future(&mut tomorrow);
    let mut read = serde_json::to_value(read::<T>(&tomorrow)).expect("JSON");
    forget_that_it_is_partial(&mut read);
    assert_eq!(read, serde_json::to_value(&today).expect("JSON"));
}

fn forget_that_it_is_partial(json: &mut Value) {
    match json {
        Value::Object(fields) => {
            fields.remove("partial");
            fields.values_mut().for_each(forget_that_it_is_partial);
        }
        Value::Array(items) => items.iter_mut().for_each(forget_that_it_is_partial),
        _ => {}
    }
}

#[test]
fn unknown_fields_in_replies_are_ignored() {
    survives::<Vm>(&vm());
    survives::<List<Vm>>(&json!({ "items": [vm()], "unreachable": [] }));
    survives::<Applied<Vm>>(&json!({ "changed": true, "object": vm() }));
    survives::<VmCreated>(&json!({ "vm": vm(), "operation": operation() }));
    survives::<Operation>(&operation());
}

#[test]
fn an_object_of_which_something_was_left_out_says_so() {
    assert!(!read::<Vm>(&vm()).metadata.partial);
    let mut newer = vm();
    newer["status"]["mood"] = "calm".into();
    assert!(!read::<Vm>(&newer).metadata.partial, "nobody writes that");
    newer["spec"]["cpu"]["sockets"] = 2.into();
    let vm: Vm = read(&newer);
    assert!(vm.metadata.partial);
    let shown = serde_json::to_value(vm).expect("JSON");
    assert!(read::<Vm>(&shown).metadata.partial);
}

#[test]
fn unknown_values_in_replies_read_as_unknown() {
    let mut json = vm();
    json["status"]["phase"] = "migrating".into();
    json["status"]["agent"]["state"] = "napping".into();
    json["status"]["agent"]["sshKeys"] = "mislaid".into();
    json["status"]["lastStop"]["reason"] = "solarFlare".into();
    json["kind"] = "microvm".into();
    let vm: Vm = read(&json);
    assert_eq!(vm.kind, Kind::Unknown);
    assert_eq!(vm.status.phase, VmPhase::Unknown);
    assert_eq!(vm.status.agent.state, AgentState::Unknown);
    assert_eq!(vm.status.agent.ssh_keys, Some(GuestKeys::Unknown));
    assert_eq!(vm.status.last_stop.unwrap().reason, StopReason::Unknown);

    let ceilings = json!({ "maxVms": 3, "gpus": 1 });
    let quota = json!({ "grants": [{
        "grant": "agents", "ceilings": ceilings, "usage": { "vms": 0, "vcpus": 0, "memory": 0, "disk": 0 },
        "expiresAt": null,
    }] });
    assert_eq!(read::<Quota>(&quota).grants[0].ceilings.max_vms, 3);

    let mut json = operation();
    json["kind"] = "snapshot".into();
    assert_eq!(read::<Operation>(&json).kind, OpKind::Unknown);

    let access: EffectiveAccess =
        read(&json!({ "path": "/", "privileges": ["vm.read", "vm.migrate"] }));
    assert_eq!(access.privileges, PrivilegeSet::from([Privilege::VmRead]));
}

/// Otherwise one VM with something new would hide all others from an older client.
#[test]
fn a_vm_can_require_what_only_a_newer_release_knows() {
    let mut newer = vm();
    let require = json!({ "capabilities": ["cpu.later", "identity.vmgenid"] });
    newer["spec"]["placement"] = json!({ "require": require });
    let list: List<Vm> = read(&json!({ "items": [vm(), newer], "unreachable": [] }));
    let require = &list.items[1].spec.placement.require;
    let keys: Vec<_> = require
        .capabilities
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(keys, ["identity.vmgenid", "cpu.later"]);
}

#[test]
fn an_audit_record_with_a_new_verdict_is_still_a_record() {
    let record: AuditRecord = read(&json!({
        "at": 0, "node": NodeId::new([1; 16]), "requestId": "", "principal": null,
        "op": "vm.get", "target": "", "verdict": { "quarantined": { "until": 5 } },
        "peer": "carrierPigeon", "proof": null,
    }));
    assert_eq!(record.verdict, Verdict::Unknown);
    assert_eq!(record.peer, PeerKind::Unknown);
    assert_eq!(record.count, 1);
}

/// A client reads a plan before each create, and only people read this part of it.
#[test]
fn a_plan_with_a_new_kind_of_lifetime_is_still_a_plan() {
    let node = json!({
        "node": NodeId::new([1; 16]), "name": "attic", "total": 5, "headroom": 1, "cached": 1,
        "near": 1, "history": 1, "wishes": 1,
    });
    let mut reply = json!({
        "decision": { "chosen": [node], "rejected": [] },
        "pins": { "debian": Sha256::of(b"debian") },
    });
    let older: PlanReply = read(&reply);
    assert_eq!(older.lifetime, None);
    assert_eq!((older.decision.chosen.len(), older.pins.len()), (1, 1));
    reply["lifetime"] = json!({ "archived": { "afterSeconds": 5 } });
    assert_eq!(read::<PlanReply>(&reply), older);
    reply["lifetime"] = json!({ "persistent": { "ttlSeconds": 5 } });
    let known = Lifetime::Persistent {
        stop_after: Some(5),
    };
    assert_eq!(read::<PlanReply>(&reply).lifetime, Some(known));
}

#[test]
fn an_image_can_be_in_a_state_with_data() {
    let mut image = json!({
        "kind": "image",
        "metadata": vm()["metadata"],
        "spec": { "sha256": "0".repeat(64), "format": "qcow2" },
        "status": {
            "state": "ready", "node": NodeId::new([1; 16]),
            "size": 0, "virtualSize": 0, "importedAt": null, "usedBy": [],
        },
    });
    survives::<Image>(&image);
    let state = |image: &Value| read::<Image>(image).status.state;
    image["status"]["state"] = json!({ "downloading": { "received": 5, "total": 9 } });
    assert_eq!(state(&image), ImageState::Downloading { received: 5 });
    image["status"]["state"] = json!({ "converting": { "percent": 5 } });
    assert_eq!(state(&image), ImageState::Unknown);
}

#[test]
fn user_data_can_be_left_out_of_a_reply() {
    let vm: Vm = read(&vm());
    let user_data = |vm: &Vm| vm.spec.cloud_init.as_ref()?.user_data.clone();
    assert!(user_data(&vm).is_some());
    assert_eq!(user_data(&vm.clone().without_user_data()), None);
    assert_eq!(
        user_data(&vm.clone().as_asked(Labels::default(), vm.spec)),
        None
    );
}

#[test]
fn an_owner_is_the_chain_above_the_vm() {
    let node = NodeId::new([1; 16]);
    let id = |n: u8| VmId::new(UnixMillis(0), [n; 10]);
    let root = OwnerChain::new(Creator::LocalAdmin { node, uid: 0 }, id(0), node);
    assert_eq!(OwnerInfo::of(&root), None);
    let child = root
        .child(OwnerLink {
            vm: id(1),
            node,
            grant: Some(UniqueName {
                name: "agents".parse().unwrap(),
                id: ObjectId::new([5; 16]),
            }),
            privileges: PrivilegeSet::new(),
        })
        .unwrap();
    let owner = OwnerInfo::of(&child).unwrap();
    assert_eq!(owner.grant.as_str(), "agents");
    assert_eq!(owner.chain, [id(0)]);
}

proptest! {
    #[test]
    fn broken_replies_and_manifests_never_panic(
        path in prop::sample::select(vec![
            "/spec", "/spec/cpu", "/status", "/status/agent", "/status/phase", "/metadata",
            "/status/lastStop", "/spec/cloudInit",
        ]),
        junk in prop_oneof![
            Just(Value::Null),
            any::<i64>().prop_map(Value::from),
            "\\PC{0,12}".prop_map(Value::from),
            Just(json!([])),
            Just(json!({ "": {} })),
        ],
        text in "\\PC{0,64}",
    ) {
        let mut json = vm();
        *json.pointer_mut(path).unwrap() = junk;
        let _ = serde_json::from_value::<Vm>(json);
        let _ = serde_json::from_str::<Manifest>(&text);
    }
}
