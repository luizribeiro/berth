//! Replies of the API. They are JSON and not types, so a change of the API that the program does
//! not follow makes a test fail.

use roost_auth::{Signer, SoftwareKey};
use serde_json::{Value, json};

use crate::server::{Answer, Seen, ok, status};

pub const VM: &str = "018bcfe5-6800-7000-8000-000000000001";
pub const OPERATION: &str = "018bcfe5-6800-7000-8000-000000000002";
pub const BACKUP: &str = "018bcfe5-6800-7000-8000-000000000004";
pub const NODE: &str = "n_aaaaaaaaaaaaaaaaaaaaaaaaaa";
pub const DIGEST: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn public_key(seed: u8) -> String {
    let key = SoftwareKey::from_secret(&[seed; 32]).unwrap();
    key.public().to_string()
}

fn resource(kind: &str, name: &str, spec: Value, status: Value) -> Value {
    json!({
        "kind": kind,
        "metadata": {
            "id": name, "name": name, "project": null, "labels": { "site": "attic" },
            "generation": 1, "resourceVersion": "v7", "managedBy": null,
            "createdAt": 1_700_000_000_000_u64, "owner": null,
        },
        "spec": spec,
        "status": status,
    })
}

pub fn vm() -> Value {
    let mut vm = resource(
        "vm",
        "web",
        json!({
            "cpu": { "vcpus": 2 },
            "disks": { "root": { "source": { "image": "debian-13" }, "size": 20 } },
            "nics": { "lan": { "forwards": { "ssh": { "guestPort": 22 } } } },
            "cloudInit": { "user": "ana" },
        }),
        json!({
            "phase": "running", "desiredPower": "running",
            "node": { "id": NODE, "name": "attic" },
            "observedGeneration": 1, "incarnation": null, "lastStop": null,
            "agent": { "state": "ready", "version": "1", "addresses": ["10.0.2.15"] },
            "disks": [{ "name": "root", "serial": "0a1b2c3d4e5f6071", "size": 20 }],
            "nics": [{ "name": "lan", "mac": "02:00:00:00:00:01", "addresses": ["10.0.2.15"] }],
            "forwards": [{
                "nic": "lan", "name": "ssh", "protocol": "tcp",
                "host": "127.0.0.1:40022", "guestPort": 22,
            }],
            "pendingRestart": [], "expiresAt": null, "lock": null, "conditions": [],
            "missing": [], "userDataDigest": null, "abi": null, "cpu": null,
        }),
    );
    vm["metadata"]["id"] = VM.into();
    vm["metadata"]["project"] = "default".into();
    vm
}

pub fn operation(state: &str) -> Value {
    json!({
        "id": OPERATION, "node": NODE, "vm": VM, "kind": "start", "state": state,
        "error": null, "steps": [], "createdAt": 1_700_000_000_000_u64, "finishedAt": null,
    })
}

fn image() -> Value {
    resource(
        "image",
        "debian-13",
        json!({ "sha256": DIGEST, "format": "qcow2" }),
        json!({
            "state": "ready", "node": NODE, "size": 1 << 20, "virtualSize": 1 << 30,
            "importedAt": 1, "usedBy": [VM],
        }),
    )
}

pub fn node() -> Value {
    let capacity = json!({ "vcpus": 32, "memory": 16384, "disk": 500 });
    resource(
        "node",
        "attic",
        json!({ "pools": ["fast"], "explicitOnly": false }),
        json!({
            "id": NODE, "home": true, "online": true, "arch": "x86_64", "kernel": "6.18",
            "version": "0.1.0", "capacity": capacity, "free": capacity,
            "machine": { "cpuThreads": 8, "memory": 17408 },
            "cpu": {
                "name": "AMD Ryzen 9 9950X", "commonTypes": ["x86-64-v2", "x86-64-v3"], "aes": true,
            },
            "virtualMachine": false,
            "offers": [{
                "backend": "qemu", "arch": "x86_64", "caps": ["cpu.nested", "cpu.models"],
                "lacking": { "identity.vmgenid": "it is too old" }, "conflicts": [],
                "limits": { "maxVcpus": 8, "maxMemory": 16384, "maxDisks": 16, "maxNics": 1 },
                "cpuModels": ["EPYC-v4", "Haswell-v2"], "blocked": [],
            }],
            "isolation": "user", "guestReach": ["internet", "lan", "all"], "outdated": false,
            "hostConfig": null, "os": os(), "path": "direct", "lastSeen": 1_700_000_000_000_u64,
        }),
    )
}

/// What a node says that runs Roost's appliance.
fn os() -> Value {
    json!({
        "imageVersion": "0.1.0", "bootId": "first", "verity": "ok", "rootReadOnly": true,
        "trial": false, "otherVersion": "0.0.9", "lastChange": null,
    })
}

fn settings() -> Value {
    resource(
        "nodeSettings",
        "attic",
        json!({ "guestApi": true }),
        json!({}),
    )
}

pub fn plan() -> Value {
    json!({
        "decision": {
            "chosen": [{
                "node": NODE, "name": "attic", "total": 900, "headroom": 800, "cached": 1000,
                "near": 1000, "history": 1000, "wishes": 1000,
            }],
            "rejected": [{ "node": NODE, "name": "cellar", "reasons": ["wrong pool"] }],
        },
        "pins": { "debian-13": DIGEST },
    })
}

/// The object that `get`, `put` and `list` of a kind return.
pub fn object(kind: &str) -> Option<Value> {
    let none = json!({});
    Some(match kind {
        "vm" => vm(),
        "image" => image(),
        "node" => node(),
        "node.settings" => settings(),
        "fleet.settings" => resource(
            "fleetSettings",
            "fleet",
            json!({
                "defaults": { "stop": { "gracefulTimeoutSeconds": 600 } },
                "limits": { "vm": { "vcpus": 16, "ttlSeconds": 3600 } },
                "projectLimits": { "lab": { "vm": { "vcpus": 2 } }, "yard": {} },
            }),
            none,
        ),
        "volume" => resource(
            kind,
            "data",
            json!({ "size": 10 }),
            json!({
                "id": "018bcfe5-6800-7000-8000-000000000003", "node": NODE,
                "attachedTo": null, "allocated": 4096,
            }),
        ),
        "storage" => resource(
            "storagePool",
            "default",
            json!({ "path": null }),
            json!({ "node": NODE, "total": 3, "used": 1, "free": 2 }),
        ),
        "project" => resource(kind, "lab", json!({ "description": "for tests" }), none),
        "user" => resource(kind, "ana", json!({ "localUids": { "attic": 1000 } }), none),
        "group" => resource(kind, "ops", json!({ "members": ["ana", "eva"] }), none),
        "role" => resource(
            kind,
            "starter",
            json!({ "privileges": ["vm.read", "vm.power"] }),
            json!({ "builtin": false }),
        ),
        "acl" => resource(
            "aclEntry",
            "ana-lab",
            json!({ "path": "/projects/lab", "subject": { "user": "ana" }, "role": "starter" }),
            none,
        ),
        "token" => resource(
            kind,
            "ci",
            json!({
                "owner": "ana", "publicKey": public_key(1),
                "roles": [{ "path": "/", "role": "viewer" }],
            }),
            json!({ "id": "t_aaaaaaaaaaaaaaaaaaaaaaaaaa", "revoked": false }),
        ),
        "device" => resource(
            kind,
            "laptop",
            json!({ "user": "ana", "publicKey": public_key(2) }),
            json!({ "id": "d_aaaaaaaaaaaaaaaaaaaaaaaaaa", "revoked": false }),
        ),
        "grant" => resource(
            kind,
            "lab",
            json!({ "project": "lab", "bind": [VM], "ceilings": { "maxVms": 3 } }),
            json!({
                "creator": "user:ana",
                "bound": [{ "vm": VM, "node": NODE, "name": "web" }],
                "images": {},
                "usage": { "vms": 1, "vcpus": 2, "memory": 1024, "disk": 10 },
            }),
        ),
        "backup" => json!({
            "id": BACKUP, "node": NODE, "root": "usb", "vm": VM, "vmName": "web",
            "project": "default", "madeBy": NODE, "origin": "member",
            "fleet": "f_aaaaaaaaaaaaaaaaaaaaaaaaaa", "takenAt": 1_700_000_000_000_u64,
            "how": "stopped", "disks": { "root": 1 << 30 }, "leftOut": [], "number": 1,
            "bytes": 4096, "staysUntil": 1_700_000_000_000_u64, "problem": null,
        }),
        "backup.key" => resource(
            "backupKey",
            "recovery",
            json!({ "recipient": "age1pq1kvzza2", "project": "lab" }),
            none,
        ),
        "relay" => resource(
            kind,
            "home",
            json!({ "url": "https://relay.example.org", "hostHints": ["192.0.2.1"] }),
            none,
        ),
        _ => return None,
    })
}

fn other(op: &str) -> Value {
    match op {
        "version.get" => json!({ "version": "0.1.0", "api": "v1" }),
        "whoami.get" => json!({
            "principal": { "localAdmin": { "node": NODE, "uid": 1000, "manifest": null } },
            "node": NODE,
        }),
        "vm.snapshot.list" => json!({
            "vm": VM, "resourceVersion": "v9",
            "snapshots": [{
                "name": "before", "ready": true, "createdAt": 1_700_000_000_000_u64,
                "size": 20, "how": "stopped", "backend": "qemu"
            }],
        }),
        "vm.pause"
        | "vm.resume"
        | "vm.snapshot.create"
        | "vm.snapshot.restore"
        | "vm.snapshot.delete" => {
            let mut reply = operation("succeeded");
            reply["kind"] = op.trim_start_matches("vm.").replace('.', "-").into();
            reply
        }
        "vm.backup" | "vm.restore" => operation("succeeded"),
        "vm.start" | "vm.stop" | "vm.restart" | "vm.reset" | "vm.delete" | "operation.get" => {
            operation("succeeded")
        }
        "vm.create" | "vm.clone" => {
            json!({ "vm": vm(), "operation": operation("succeeded") })
        }
        "vm.unlock" | "vm.rename" => vm(),
        "vm.log" => json!({ "incarnation": VM, "text": "\x1b[1mlogin:\x1b[0m " }),
        "image.import" | "image.convert" => image(),
        "placement.plan" => plan(),
        "settings.show" => json!({
            "project": "lab",
            "node": { "id": NODE, "name": "attic" },
            "settings": [
                { "path": "cpu.vcpus", "value": 1, "from": "builtIn", "cutBy": "node", "limit": 1,
                  "limitFrom": "node" },
                { "path": "stop.gracefulTimeoutSeconds", "value": 600, "from": "fleet",
                  "managedBy": "nix" },
                { "path": "ttlSeconds", "limit": 3600, "limitFrom": "project" },
                { "path": "persistent", "value": false, "from": "builtIn", "cutBy": "fleet",
                  "limit": false, "limitFrom": "fleet" },
                { "path": "idleTimeoutSeconds", "value": 7200, "from": "project", "managedBy": "nix" },
                { "path": "keepStoppedSeconds", "value": 0, "from": "fleet", "cutBy": "node",
                  "limit": 0, "limitFrom": "node" },
                { "path": "deleteAfterSeconds", "value": 86400, "from": "limit", "cutBy": "fleet",
                  "limit": 86400, "limitFrom": "fleet" },
                { "path": "agent.install", "value": "off", "from": "builtIn", "cutBy": "fleet",
                  "limit": ["off"], "limitFrom": "fleet" },
            ],
            "unknown": [{ "from": "fleet", "path": "limits.vm.gpus" }],
        }),
        "access.effective" => json!({ "path": "/", "privileges": ["vm.read", "vm.power"] }),
        "operation.list" => json!({ "items": [operation("running")] }),
        "invite.list" => json!({ "items": [{
            "id": "i_aaaaaaaaaaaaaaaaaaaaaaaaaa",
            "kind": { "device": { "user": "ana", "rolesCeiling": null } },
            "notAfter": 1_700_000_000_000_u64, "state": "open",
        }] }),
        "audit.list" => json!({ "items": [{
            "at": 1, "node": NODE, "requestId": "r", "principal": null, "op": "vm.get",
            "target": "vm web", "verdict": { "deny": { "code": "noRole" } },
            "peer": "localSocket", "proof": null,
        }] }),
        _ => panic!("no reply for {op}"),
    }
}

pub fn event(seq: u64) -> Value {
    json!({
        "seq": seq, "at": 1, "kind": "vm", "action": "created", "id": VM, "name": null,
        "project": null, "message": "two\nlines",
    })
}

/// A node on which everything exists and works.
pub fn everything(seen: &Seen) -> Answer {
    let (kind, action) = seen.op.id.rsplit_once('.').unwrap();
    let object = object(kind);
    match (action, object) {
        ("move", _) => ok(&json!({
            "vm": VM, "from": NODE, "to": "n_aaaaaaaaaaaaaaaaaaaaaaaaae",
            "complete": seen.json()["dryRun"] != true && seen.json()["cancel"] != true,
            "blockers": [],
        })),
        ("list", Some(object)) => ok(&json!({
            "items": [object],
            "unreachable": [{ "id": NODE, "name": "cellar", "reason": "timed out" }],
        })),
        ("get", Some(object)) => ok(&object),
        ("put" | "patch", Some(object)) => ok(&json!({ "changed": true, "object": object })),
        ("watch", _) => Answer::Reply(200, format!("{}\n", event(1)).into()),
        _ if seen.op.success == 204 => Answer::Reply(204, bytes::Bytes::new()),
        _ => status(seen.op.success, &other(seen.op.id)),
    }
}
