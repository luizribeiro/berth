//! Defaults and limits: what the options write, and what counts in the end.

use roost_api::{Problem, ProblemCode};
use roost_spec::{Asker, FieldError, Level, code, resolve};
use roost_types::{SettingLimits, SettingOrigin, VmDefaults};
use serde_json::{Value, json};

use crate::{
    replies::everything,
    server::{Node, ok, problem, status},
};

/// What the command wrote, for settings that say something already.
async fn written(node: &Node, op: &'static str, line: &str) -> Value {
    let args: Vec<_> = line.split(' ').collect();
    node.ok(&args).await;
    node.last(op).json()["spec"].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_option_changes_one_limit_and_keeps_the_others() {
    let node = Node::start(everything);
    let stop = json!({ "stop": { "gracefulTimeoutSeconds": 600 } });
    let lab = json!({ "lab": { "vm": { "vcpus": 2 } }, "yard": {} });
    for (options, expected) in [
        (
            "--vm-vcpus 8 --vm-cpu-weight 200 --vm-memory 64G --vm-disk 1T --max-ttl none",
            json!({
                "defaults": stop,
                "limits": { "vm": {
                    "vcpus": 8, "cpuWeight": 200, "memoryMib": 65536, "diskGib": 1024,
                } },
                "projectLimits": lab,
            }),
        ),
        (
            "--project web --node-vms 8 --node-vcpus 16 --node-memory 32G --node-disk 1T",
            json!({
                "defaults": stop,
                "limits": { "vm": { "vcpus": 16, "ttlSeconds": 3600 } },
                "projectLimits": {
                    "lab": { "vm": { "vcpus": 2 } },
                    "web": { "perNode": {
                        "vms": 8, "vcpus": 16, "memoryMib": 32768, "diskGib": 1024,
                    } },
                    "yard": {},
                },
            }),
        ),
        (
            "--stop-timeout none --vm-vcpus none --max-ttl 30d",
            json!({
                "limits": { "vm": { "ttlSeconds": 2_592_000 } }, "projectLimits": lab,
            }),
        ),
        (
            "--agent off --vm-agent off --stop-timeout none --max-ttl none --vm-vcpus none",
            json!({
                "defaults": { "agent": { "install": "off" } },
                "limits": { "agent": { "install": ["off"] } },
                "projectLimits": lab,
            }),
        ),
        (
            "--vm-persistent off --max-idle-timeout 1h --max-keep-stopped 0s --max-delete-after 30d",
            json!({
                "defaults": stop,
                "limits": { "vm": {
                    "vcpus": 16, "ttlSeconds": 3600, "persistent": false,
                    "idleTimeoutSeconds": 3600, "keepStoppedSeconds": 0,
                    "deleteAfterSeconds": 2_592_000,
                } },
                "projectLimits": lab,
            }),
        ),
        (
            "--persistent off --idle-timeout 2h --keep-stopped 0s",
            json!({
                "defaults": {
                    "stop": stop["stop"], "persistent": false, "idleTimeoutSeconds": 7200,
                    "keepStoppedSeconds": 0,
                },
                "limits": { "vm": { "vcpus": 16, "ttlSeconds": 3600 } },
                "projectLimits": lab,
            }),
        ),
        (
            "--project web --max-ttl 1h",
            json!({
                "defaults": stop,
                "limits": { "vm": { "vcpus": 16, "ttlSeconds": 3600 } },
                "projectLimits": {
                    "lab": { "vm": { "vcpus": 2 } }, "web": { "vm": { "ttlSeconds": 3600 } },
                    "yard": {},
                },
            }),
        ),
        (
            "--project lab --vm-vcpus none",
            json!({
                "defaults": stop,
                "limits": { "vm": { "vcpus": 16, "ttlSeconds": 3600 } },
                "projectLimits": { "yard": {} },
            }),
        ),
    ] {
        let line = format!("fleet settings {options}");
        let spec = written(&node, "fleet.settings.put", &line).await;
        assert_eq!(spec, expected, "{options}");
    }
    let limits = json!({ "limits": { "vm": {
        "persistent": false, "idleTimeoutSeconds": 3600, "keepStoppedSeconds": 0,
        "deleteAfterSeconds": 60,
    } } });
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("settings.json");
    std::fs::write(&file, limits.to_string()).unwrap();
    let options = "--vm-persistent none --max-idle-timeout none --max-keep-stopped none \
                   --max-delete-after none";
    let line = format!("fleet settings --file {} {options}", file.display());
    let spec = written(&node, "fleet.settings.put", &line).await;
    assert_eq!(spec.get("limits"), None, "{spec}");
    let defaults = json!({ "defaults": {
        "persistent": true, "idleTimeoutSeconds": 3600, "keepStoppedSeconds": 60,
    } });
    std::fs::write(&file, defaults.to_string()).unwrap();
    let options = "--persistent none --idle-timeout none --keep-stopped none";
    let line = format!("fleet settings --file {} {options}", file.display());
    let spec = written(&node, "fleet.settings.put", &line).await;
    assert_eq!(spec.get("defaults"), None, "{spec}");
    std::fs::write(&file, r#"{"defaults":{"deleteAfterSeconds":3600}}"#).unwrap();
    let args = ["fleet", "settings", "--file", file.to_str().unwrap()];
    let told = node.fails(&args, 1).await;
    assert!(told.contains("the limit `deleteAfterSeconds`"), "{told}");
    let args = ["fleet", "settings", "--persistent", "yes"];
    let told = node.fails(&args, 2).await;
    assert!(told.contains("expected on or off, or none"), "{told}");
    // It would limit nothing.
    let args = ["fleet", "settings", "--vm-persistent", "on"];
    let told = node.fails(&args, 2).await;
    assert!(told.contains("expected off, or none"), "{told}");
    // A project has defaults of its own, and they belong into the project.
    for options in ["--stop-timeout 5m", "--persistent off", "--keep-stopped 1d"] {
        let line = format!("fleet settings --project lab {options}");
        let args: Vec<_> = line.split(' ').collect();
        node.fails(&args, 2).await;
    }

    let line = "access project set lab --stop-timeout 5m";
    let spec = written(&node, "project.put", line).await;
    let of_lab = json!({ "stop": { "gracefulTimeoutSeconds": 300 } });
    assert_eq!(
        spec,
        json!({ "description": "for tests", "defaults": of_lab })
    );
    let line = "access project set lab --persistent on --idle-timeout 5m --keep-stopped 1d";
    let spec = written(&node, "project.put", line).await;
    let lives =
        json!({ "persistent": true, "idleTimeoutSeconds": 300, "keepStoppedSeconds": 86400 });
    assert_eq!(spec["defaults"], lives);
    // How long a VM lives must not depend on where it was placed.
    let args = ["node", "settings", "attic", "--persistent", "off"];
    node.fails(&args, 2).await;
    let line = "node settings attic --stop-timeout 5m --cpu-overcommit 1.5";
    let spec = written(&node, "node.settings.put", line).await;
    assert_eq!(spec["defaults"], of_lab);
    assert_eq!(spec["capacity"]["cpuOvercommit"], 1.5);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_is_told_how_to_treat_images() {
    let node = Node::start(everything);
    let line = "node settings attic --image-max-size 128G --keep-unused-images 7d \
                --private-image-host images.lan --private-image-host 10.0.0.5 \
                --no-private-image-host 10.0.0.5";
    let spec = written(&node, "node.settings.put", line).await;
    let expected = json!({
        "maxSizeGib": 128, "keepUnusedHours": 168, "privateHosts": ["images.lan"],
    });
    assert_eq!(spec["images"], expected);
    let line = ["node", "settings", "attic", "--keep-unused-images", "90m"];
    let told = node.fails(&line, 2).await;
    assert!(told.contains("whole hours"), "{told}");
}

#[tokio::test(flavor = "multi_thread")]
async fn what_a_node_offers_can_be_said_and_left_to_roost_again() {
    let node = Node::start(everything);
    let line = "node settings attic --vcpus 6 --memory 8G --memory-overcommit 1.5 \
                --host-reserve 2G --disk 1T";
    let args: Vec<_> = line.split_whitespace().collect();
    let output = node.roost(&args).await;
    let told = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{told}");
    assert!(told.contains("lose its power"), "{told}");
    let expected = json!({
        "vcpus": 6, "cpuOvercommit": null, "memory": 8192, "memoryOvercommit": 1.5,
        "hostReserveMib": 2048, "disk": 1024,
    });
    let written = node.last("node.settings.put").json()["spec"]["capacity"].clone();
    assert_eq!(written, expected);
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("settings.json");
    std::fs::write(&file, json!({ "capacity": written }).to_string()).unwrap();
    let args = [
        "node",
        "settings",
        "attic",
        "--file",
        file.to_str().unwrap(),
    ];
    let output = node.roost(&args).await;
    let told = String::from_utf8(output.stderr).unwrap();
    assert!(told.contains("lose its power"), "{told}");

    let line = "node settings attic --vcpus none --memory-overcommit none --disk 7G \
                --forward-ports 40000-40999";
    let spec = self::written(&node, "node.settings.put", line).await;
    assert_eq!(
        spec["forwardPorts"],
        json!({ "first": 40000, "last": 40999 })
    );
    assert_eq!(spec["capacity"]["vcpus"], json!(null));
    assert_eq!(spec["images"], json!({ "privateHosts": [] }));
    assert_eq!(spec["capacity"]["disk"], 7);
}

/// They may say something that has no effect, which is no reason to write them again.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_only_looks_changes_nothing() {
    let node = Node::start(everything);
    for args in [
        &["fleet", "settings"][..],
        &["fleet", "settings", "--dry-run"],
        &["fleet", "settings", "--project", "lab"],
        &["fleet", "settings", "--project", "yard"],
        &["fleet", "settings", "--project", "web"],
        &["node", "settings", "attic"],
    ] {
        node.ok(args).await;
    }
    let seen = node.seen();
    let writes = seen.iter().filter(|seen| seen.op.id.ends_with(".put"));
    assert_eq!((seen.len() >= 6, writes.count()), (true, 0));
}

/// Another node may have answered, with settings that are out of date by now. Whoever hears that the
/// limit is there already would go away without one.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_node_that_decides_says_that_nothing_changes() {
    let node = Node::start(|seen| match seen.op.id {
        "fleet.settings.put" | "node.settings.put" => problem(ProblemCode::PreconditionFailed),
        _ => everything(seen),
    });
    // All of this is in what the test's node shows.
    for (line, op) in [
        ("fleet settings --vm-vcpus 16", "fleet.settings.put"),
        ("fleet settings --vm-disk none", "fleet.settings.put"),
        (
            "fleet settings --project lab --vm-vcpus 2",
            "fleet.settings.put",
        ),
        (
            "fleet settings --project web --vm-vcpus none",
            "fleet.settings.put",
        ),
        ("fleet settings --label site=attic", "fleet.settings.put"),
        ("node settings attic --guest-api true", "node.settings.put"),
    ] {
        let args: Vec<_> = line.split(' ').collect();
        let told = node.fails(&args, 1).await;
        assert!(told.contains("changed in the meantime"), "{line}: {told}");
        assert_eq!(node.last(op).headers["if-match"], "\"v7\"", "{line}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_limits_a_project_that_is_not_there_hears_of_it() {
    for (answer, limit, is_told) in [
        (Some(ProblemCode::NotFound), "2", true),
        (Some(ProblemCode::NotFound), "none", false),
        // It may be there, and the limit is set.
        (Some(ProblemCode::Forbidden), "2", false),
        (None, "2", false),
    ] {
        let node = Node::start(move |seen| match (seen.op.id, answer) {
            ("project.get", Some(code)) => problem(code),
            _ => everything(seen),
        });
        let args = ["fleet", "settings", "--project", "web", "--vm-vcpus", limit];
        let done = node.roost(&args).await;
        assert!(done.status.success(), "{done:?}");
        let told = String::from_utf8_lossy(&done.stderr);
        assert_eq!(told.contains("no project web"), is_told, "{told}");
    }
}

/// The API speaks of a field, and whoever types a command knows the options.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_has_to_say_an_end_hears_how() {
    for (path, more, options) in [
        (
            "ttlSeconds",
            &[][..],
            &["--stop-after", "--delete-after"][..],
        ),
        (
            "ttlSeconds",
            &["--dry-run"],
            &["--stop-after", "--delete-after"],
        ),
        ("ttlSeconds", &["--stop-after", "8d"], &[]),
        ("deleteAfterSeconds", &[], &["--delete-after"]),
        ("deleteAfterSeconds", &["--delete-after", "8d"], &[]),
        ("persistent", &["--stop-after", "8d"], &["--ephemeral"]),
    ] {
        let node = Node::start(move |_| {
            let end = FieldError {
                path: path.into(),
                code: code::OVER_LIMIT.into(),
                message: "not that".into(),
            };
            status(422, &Problem::unprocessable(vec![end]))
        });
        let create = ["vm", "create", "web", "--no-wait"];
        let told = node.fails(&[&create, more].concat(), 1).await;
        for option in ["--stop-after", "--delete-after", "--ephemeral"] {
            let is_told = options.contains(&option);
            assert_eq!(told.contains(option), is_told, "{path} {more:?}: {told}");
        }
    }
}

/// With the words of the server itself, because only they tell a default from a limit.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_protects_a_vm_that_would_be_ephemeral_hears_how_it_stays() {
    let goes: SettingLimits =
        serde_json::from_value(json!({ "vm": { "persistent": false } })).unwrap();
    let by_default = VmDefaults {
        persistent: Some(false),
        ..VmDefaults::default()
    };
    let default = Level::new(SettingOrigin::Project, Some(&by_default), None);
    let limit = Level::new(SettingOrigin::Fleet, None, Some(&goes));
    for (levels, is_told) in [(&[][..], true), (&[default], true), (&[limit], false)] {
        let asked = serde_json::from_value(json!({ "protected": true })).unwrap();
        let errors = resolve(&asked, Asker::Person, levels).unwrap_err();
        let node = Node::start(move |_| status(422, &Problem::unprocessable(errors.clone())));
        let create = ["vm", "create", "web", "--no-wait", "--protected", "on"];
        let told = node.fails(&create, 1).await;
        assert_eq!(told.contains("`--persistent`"), is_told, "{told}");
    }
}

/// They exist all the same, so that somebody can change them.
#[tokio::test(flavor = "multi_thread")]
async fn settings_that_nobody_has_written_have_no_date() {
    let node = Node::start(|_| {
        ok(&json!({
            "kind": "fleetSettings",
            "metadata": {
                "id": "fleet", "name": "fleet", "project": null, "labels": {}, "generation": 0,
                "resourceVersion": "0-0", "createdAt": 0, "owner": null, "managedBy": null,
            },
            "spec": { "projectLimits": {} },
            "status": {},
        }))
    });
    assert_eq!(node.ok(&["fleet", "settings"]).await, "name  fleet\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_asks_hears_what_counts_and_who_says_so() {
    let node = Node::start(everything);
    let args = ["settings", "show", "--project", "lab", "--node", "attic"];
    let shown = node.roost(&args).await;
    let expected = "\
SETTING                           DEFAULT  FROM                         MANAGER  AT MOST   SAYS
cpu.vcpus                         1        Roost, cut to the limit               1         node attic
stop.gracefulTimeoutSeconds       10m      the fleet                    nix
ttlSeconds                                                                       1h        the fleet, for project lab
persistent                        false    Roost, cut to the limit               false     the fleet
idleTimeoutSeconds, if ephemeral  2h       project lab                  nix
keepStoppedSeconds, if ephemeral  0s       the fleet, cut to the limit           0s        node attic
deleteAfterSeconds, if ephemeral  1d       the limit                             1d        the fleet
agent.install                     off      Roost, cut to the limit               only off  the fleet
";
    assert_eq!(String::from_utf8_lossy(&shown.stdout), expected);
    let warning = "too old to understand limits.vm.gpus, which the fleet says";
    let told = String::from_utf8_lossy(&shown.stderr);
    assert!(told.contains(warning), "{told}");
}
