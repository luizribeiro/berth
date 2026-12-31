#![allow(clippy::unwrap_used)]

use proptest::prelude::*;
use roost_spec::{
    Asker, CompleteSpec, MAX_EPHEMERAL_SECONDS, VmSpec, resolve, spec_hash, validate,
};
use serde_json::{Value, json};

fn parse(spec: Value) -> VmSpec {
    serde_json::from_value(spec).expect("a spec")
}

/// `path code` of every problem.
fn problems(spec: Value) -> Vec<String> {
    validate(&parse(spec))
        .err()
        .unwrap_or_default()
        .into_iter()
        .map(|error| format!("{} {}", error.path, error.code))
        .collect()
}

fn blank() -> Value {
    json!({ "source": "blank", "size": 1 })
}

#[test]
fn good_specs_pass() {
    for spec in [
        json!({}),
        json!({
            "ttlSeconds": 600,
            "cpu": { "vcpus": 4, "model": "Skylake-Server-v5" },
            "disks": {
                "root": { "source": { "image": "debian-13" }, "size": 20, "bootOrder": 1 },
                "iso": { "source": { "image": "tools" }, "readOnly": true, "bootOrder": 2 },
                "data": { "source": { "volume": "data" } },
            },
            "nics": { "lan": { "mac": "52:54:00:12:34:56", "forwards": {
                "ssh": { "guestPort": 22 },
                "web": { "guestPort": 80, "hostPort": 8080 },
                "dns": { "guestPort": 80, "hostPort": 8080, "protocol": "udp" },
                "other": { "guestPort": 80, "hostPort": 8080, "hostAddress": "127.0.0.2" },
            } } },
            "cloudInit": {
                "hostname": "web-1.example.net",
                "user": "alice",
                "sshAuthorizedKeys": ["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5 alice@laptop"],
            },
            "delegate": { "privileges": ["vm.create", "vm.read"], "ceilings": { "maxVms": 2 } },
        }),
        json!({ "autostart": { "enabled": true, "order": 3 }, "runStrategy": "manual" }),
        json!({ "cloudInit": { "userData": "#cloud-config\n" } }),
        json!({ "persistent": true, "ttlSeconds": 600, "onExpire": "stop", "protected": true }),
        json!({ "persistent": false, "deleteAfterSeconds": 600, "protected": false }),
        json!({ "idleTimeoutSeconds": 300, "keepStoppedSeconds": 0, "deleteAfterSeconds": 1 }),
        json!({
            "idleTimeoutSeconds": MAX_EPHEMERAL_SECONDS,
            "keepStoppedSeconds": MAX_EPHEMERAL_SECONDS,
        }),
    ] {
        assert_eq!(problems(spec.clone()), [""; 0], "{spec}");
    }
}

#[test]
fn each_rule_names_the_field_that_breaks_it() {
    let forward = |forwards: Value| json!({ "nics": { "lan": { "forwards": forwards } } });
    let cases = [
        (json!({ "ttlSeconds": 0 }), "ttlSeconds out_of_range"),
        (
            json!({ "deleteAfterSeconds": 60, "protected": true }),
            "protected conflict",
        ),
        (json!({ "ttlSeconds": u64::MAX }), "ttlSeconds out_of_range"),
        (
            json!({ "idleTimeoutSeconds": 299 }),
            "idleTimeoutSeconds out_of_range",
        ),
        (
            json!({ "idleTimeoutSeconds": MAX_EPHEMERAL_SECONDS + 1 }),
            "idleTimeoutSeconds out_of_range",
        ),
        (
            json!({ "keepStoppedSeconds": MAX_EPHEMERAL_SECONDS + 1 }),
            "keepStoppedSeconds out_of_range",
        ),
        (
            json!({ "deleteAfterSeconds": 0 }),
            "deleteAfterSeconds out_of_range",
        ),
        (
            json!({ "persistent": true, "idleTimeoutSeconds": 600 }),
            "idleTimeoutSeconds conflict",
        ),
        (
            json!({ "persistent": true, "keepStoppedSeconds": 0, "ttlSeconds": 60 }),
            "keepStoppedSeconds conflict",
        ),
        (
            json!({ "onExpire": "stop", "deleteAfterSeconds": 60, "ttlSeconds": 60 }),
            "deleteAfterSeconds conflict",
        ),
        (
            json!({ "persistent": false, "onExpire": "stop" }),
            "onExpire conflict",
        ),
        (
            json!({ "persistent": true, "onExpire": "delete" }),
            "onExpire unsupported",
        ),
        (
            json!({ "onExpire": "delete", "ttlSeconds": 60 }),
            "onExpire unsupported",
        ),
        (
            json!({ "persistent": false, "ttlSeconds": 60 }),
            "ttlSeconds conflict",
        ),
        (
            json!({ "deleteAfterSeconds": 60, "ttlSeconds": 60 }),
            "ttlSeconds conflict",
        ),
        (
            json!({ "persistent": false, "protected": true }),
            "protected conflict",
        ),
        (
            json!({ "keepStoppedSeconds": 60, "protected": true }),
            "protected conflict",
        ),
        (
            json!({ "runStrategy": "halted", "autostart": { "enabled": true } }),
            "autostart.enabled conflict",
        ),
        (
            json!({ "autostart": { "order": 5 } }),
            "autostart.enabled required",
        ),
        (
            json!({ "stop": { "gracefulTimeoutSeconds": 3601 } }),
            "stop.gracefulTimeoutSeconds out_of_range",
        ),
        (json!({ "cpu": { "vcpus": 0 } }), "cpu.vcpus out_of_range"),
        (json!({ "cpu": { "vcpus": 256 } }), "cpu.vcpus out_of_range"),
        (json!({ "cpu": { "weight": 0 } }), "cpu.weight out_of_range"),
        (
            json!({ "cpu": { "weight": 10_001 } }),
            "cpu.weight out_of_range",
        ),
        (json!({ "cpu": { "model": "EPYC" } }), "cpu.model invalid"),
        (
            json!({ "cpu": { "model": "x86-64-v3" } }),
            "cpu.model unsupported",
        ),
        (
            json!({ "memory": { "mib": 127 } }),
            "memory.mib out_of_range",
        ),
        (
            json!({ "firmware": { "secureBoot": true } }),
            "firmware.secureBoot unsupported",
        ),
        (
            json!({ "disks": { "data": { "source": "blank" } } }),
            "disks.data.size required",
        ),
        (
            json!({ "disks": { "data": { "source": "blank", "size": 0 } } }),
            "disks.data.size out_of_range",
        ),
        (
            json!({ "disks": { "data": { "source": "blank", "size": 1, "readOnly": true } } }),
            "disks.data.readOnly conflict",
        ),
        (
            json!({ "disks": { "data": { "source": { "volume": "v" }, "size": 1 } } }),
            "disks.data.size conflict",
        ),
        (
            json!({ "disks": { "data": { "source": { "volume": "v" }, "storage": "fast" } } }),
            "disks.data.storage conflict",
        ),
        (
            json!({ "disks": {
                "a": { "source": { "volume": "v" } },
                "b": { "source": { "volume": "v" } },
            } }),
            "disks.b.source duplicate",
        ),
        (
            json!({ "disks": {
                "a": { "source": "blank", "size": 1, "bootOrder": 1 },
                "b": { "source": "blank", "size": 1, "bootOrder": 1 },
            } }),
            "disks.b.bootOrder duplicate",
        ),
        (
            json!({ "nics": { "lan": { "network": "br0" } } }),
            "nics.lan.network unsupported",
        ),
        (
            json!({ "nics": { "lan": { "mac": "01:00:5e:00:00:01" } } }),
            "nics.lan.mac invalid",
        ),
        (
            json!({ "nics": { "lan": { "mac": "00:00:00:00:00:00" } } }),
            "nics.lan.mac invalid",
        ),
        (
            json!({ "nics": {
                "a": { "mac": "52:54:00:12:34:56" },
                "b": { "mac": "52:54:00:12:34:56" },
            } }),
            "nics.b.mac duplicate",
        ),
        (
            forward(json!({ "x": { "guestPort": 0 } })),
            "nics.lan.forwards.x.guestPort out_of_range",
        ),
        (
            forward(json!({ "x": { "guestPort": 1, "hostPort": 0 } })),
            "nics.lan.forwards.x.hostPort out_of_range",
        ),
        (
            forward(json!({ "x": { "guestPort": 1, "hostAddress": "224.0.0.1" } })),
            "nics.lan.forwards.x.hostAddress invalid",
        ),
        (
            forward(json!({
                "a": { "guestPort": 1, "hostPort": 80 },
                "b": { "guestPort": 2, "hostPort": 80, "hostAddress": "0.0.0.0" },
            })),
            "nics.lan.forwards.b.hostPort duplicate",
        ),
        (
            json!({ "cloudInit": { "hostname": "bad host" } }),
            "cloudInit.hostname invalid",
        ),
        (
            json!({ "cloudInit": { "hostname": "a..b" } }),
            "cloudInit.hostname invalid",
        ),
        (
            json!({ "cloudInit": { "user": "a".repeat(33) } }),
            "cloudInit.user too_long",
        ),
        (
            json!({ "cloudInit": { "sshAuthorizedKeys": ["ssh-ed25519 AAAA\nruncmd: [x]"] } }),
            "cloudInit.sshAuthorizedKeys.0 invalid",
        ),
        (
            json!({ "cloudInit": { "sshAuthorizedKeys": ["alice laptop"] } }),
            "cloudInit.sshAuthorizedKeys.0 invalid",
        ),
        (
            json!({ "cloudInit": { "sshAuthorizedKeys": ["ssh-ed25519 laptop12"] } }),
            "cloudInit.sshAuthorizedKeys.0 invalid",
        ),
        (
            json!({ "cloudInit": { "user": "alice", "userData": "#cloud-config\n" } }),
            "cloudInit.userData conflict",
        ),
        (
            json!({ "cloudInit": { "userData": "x".repeat(65_537) } }),
            "cloudInit.userData too_long",
        ),
        (
            json!({ "placement": { "target": { "node": "a" }, "require": { "notOn": ["a"] } } }),
            "placement.require.notOn conflict",
        ),
        (
            json!({ "arch": "x86_64", "placement": { "require": { "arch": "aarch64" } } }),
            "placement.require.arch conflict",
        ),
        (
            json!({
                "cpu": { "nested": true },
                "placement": { "require": { "capabilities": ["cpu.nested-off"] } },
            }),
            "placement.require.capabilities conflict",
        ),
        (
            json!({
                "cpu": { "nested": false },
                "placement": { "require": { "capabilities": ["cpu.nested"] } },
            }),
            "placement.require.capabilities conflict",
        ),
        (
            json!({ "delegate": { "privileges": ["access.modify"] } }),
            "delegate.privileges invalid",
        ),
    ];
    for (spec, problem) in cases {
        assert_eq!(problems(spec.clone()), [problem], "{spec}");
    }
}

#[test]
fn counts_are_bounded() {
    let many = |count: usize, value: &Value| -> Value {
        (0..count)
            .map(|n| (format!("x{n}"), value.clone()))
            .collect::<serde_json::Map<_, _>>()
            .into()
    };
    let forwards = many(65, &json!({ "guestPort": 1 }));
    for (spec, problem) in [
        (json!({ "disks": many(17, &blank()) }), "disks too_many"),
        (json!({ "nics": many(9, &json!({})) }), "nics too_many"),
        (
            json!({ "nics": { "lan": { "forwards": forwards } } }),
            "nics too_many",
        ),
        (
            json!({ "cloudInit": { "sshAuthorizedKeys": vec!["ssh-ed25519 AAAA"; 65] } }),
            "cloudInit.sshAuthorizedKeys too_many",
        ),
    ] {
        assert_eq!(problems(spec), [problem]);
    }
}

#[test]
fn every_problem_is_reported_at_once() {
    let found = problems(json!({
        "cpu": { "vcpus": 0 },
        "disks": { "data": { "source": "blank", "readOnly": true } },
    }));
    assert_eq!(
        found,
        [
            "cpu.vcpus out_of_range",
            "disks.data.size required",
            "disks.data.readOnly conflict",
        ]
    );
}

fn hash(spec: Value) -> roost_types::Blake3 {
    spec_hash(&resolve(&parse(spec), Asker::Person, &[]).unwrap().spec)
}

/// A change here means that every stored hash changes, and with it what drift detection reports.
#[test]
fn the_hash_of_a_spec_is_stable() {
    assert_eq!(
        hash(json!({ "persistent": true })).to_string(),
        "cd16208592161aff9bc2fa4ff89f89d83619536258f430f47b17a826ea5f5131"
    );
    // A VM from before `persistent` keeps its spec as it was stored, and so its hash.
    let stays = parse(json!({ "persistent": true }));
    let vm = resolve(&stays, Asker::Person, &[]).unwrap();
    let mut stored = serde_json::to_value(vm.spec).unwrap();
    stored.as_object_mut().unwrap().remove("persistent");
    stored["onExpire"] = json!("stop");
    let stored: CompleteSpec = serde_json::from_value(stored).unwrap();
    assert_eq!(
        spec_hash(&stored).to_string(),
        "39bf400ce13888600d2f6c7c5d237d2280027674f042030e76d50e2dc2f8d4c1"
    );
}

#[test]
fn equal_specs_have_one_hash_and_different_ones_do_not() {
    let written_out = json!({ "arch": null, "cpu": { "vcpus": 2, "model": "host" } });
    assert_eq!(hash(written_out), hash(json!({})));
    let one = json!({ "disks": { "a": blank(), "b": blank() } });
    let other = json!({ "disks": { "b": blank(), "a": blank() } });
    assert_eq!(hash(one), hash(other));
    let bigger = json!({ "memory": { "mib": 2049 } });
    assert_ne!(hash(bigger), hash(json!({})));
}

/// Floats have no canonical JSON form.
#[test]
fn no_spec_contains_a_float() {
    fn assert_no_number(schema: &Value) {
        assert_ne!(schema["type"], "number", "{schema}");
        match schema {
            Value::Object(fields) => fields.values().for_each(assert_no_number),
            Value::Array(items) => items.iter().for_each(assert_no_number),
            _ => {}
        }
    }
    assert_no_number(schemars::schema_for!(VmSpec).as_value());
}

/// JSON that is close enough to a spec to get past the first field.
fn almost_a_spec() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<u32>().prop_map(Value::from),
        any::<u64>().prop_map(Value::from),
        "[a-z0-9:. \\-\n]{0,20}".prop_map(Value::from),
        Just(json!("blank")),
        Just(json!("delete")),
        Just(json!("host")),
    ];
    let key = prop::sample::select(vec![
        "onExpire",
        "arch",
        "cpu",
        "vcpus",
        "model",
        "named",
        "memory",
        "mib",
        "disks",
        "nics",
        "source",
        "image",
        "volume",
        "size",
        "mac",
        "forwards",
        "guestPort",
        "hostPort",
        "a",
        "b",
        "cloudInit",
        "hostname",
        "userData",
        "ttlSeconds",
        "persistent",
        "idleTimeoutSeconds",
        "keepStoppedSeconds",
        "deleteAfterSeconds",
        "autostart",
        "enabled",
        "order",
        "stop",
    ]);
    leaf.prop_recursive(5, 48, 6, move |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::from),
            prop::collection::btree_map(key.clone().prop_map(str::to_owned), inner, 0..6)
                .prop_map(|fields| Value::Object(fields.into_iter().collect())),
        ]
    })
}

proptest! {
    #[test]
    fn parsing_and_validating_never_panics(spec in almost_a_spec()) {
        if let Ok(spec) = serde_json::from_value::<VmSpec>(spec) {
            let _ = validate(&spec);
            let text = serde_json::to_string(&spec).unwrap();
            let again: VmSpec = serde_json::from_str(&text).unwrap();
            prop_assert_eq!(again, spec);
        }
    }
}
