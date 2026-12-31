//! What each command asks the API for, and what it prints.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    os::unix::ffi::OsStringExt,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

use roost_api::{AuthKind, OPS, Problem, ProblemCode};
use roost_spec::FieldError;
use serde_json::{Value, json};

use crate::{
    replies::{self, BACKUP, DIGEST, NODE, OPERATION, VM, event, everything, vm},
    server::{Answer, Node, command_in, ok, problem, status},
};

/// Every command that calls the API and ends by itself, and the operation that it is for.
fn commands(node: &Node) -> Vec<(Vec<String>, &'static str)> {
    let image = node.write("debian.qcow2", "not really an image");
    let digest = "a".repeat(64);
    let lines = [
        ("vm create web --image debian-13", "vm.create"),
        ("vm create --image debian-13 --dry-run", "placement.plan"),
        ("vm list --project default", "vm.list"),
        ("vm show web", "vm.get"),
        ("vm set web --cpus 4 --label a=b", "vm.patch"),
        ("vm set web --memory 1G --dry-run", "vm.patch"),
        ("vm set web --disk cd=image:debian-13", "vm.patch"),
        ("vm start web", "vm.start"),
        ("vm stop web --grace 10s", "vm.stop"),
        ("vm restart web --force", "vm.restart"),
        ("vm reset web --no-wait", "vm.reset"),
        ("vm reset web", "vm.reset"),
        ("vm pause web --project default", "vm.pause"),
        ("vm resume web --no-wait", "vm.resume"),
        ("vm delete web --keep-volumes", "vm.delete"),
        ("vm rename web shop", "vm.rename"),
        ("vm move web --to cellar", "vm.move"),
        ("vm clone web copy", "vm.clone"),
        ("vm unlock web", "vm.unlock"),
        ("vm log web --previous", "vm.log"),
        ("vm create web --delete-after 5m", "vm.create"),
        ("image list", "image.list"),
        ("image show debian-13", "image.get"),
        (
            "image convert debian-13 --as flat --format raw",
            "image.convert",
        ),
        (&format!("image import debian-13 {image}"), "image.import"),
        (
            &format!("image pull debian-13 https://example.org/a.raw --sha256 {digest}"),
            "image.put",
        ),
        ("image delete debian-13", "image.delete"),
        ("volume list", "volume.list"),
        ("volume show data", "volume.get"),
        ("volume set data --size 20G", "volume.put"),
        ("volume delete data --dry-run", "volume.delete"),
        ("vm snapshot list web", "vm.snapshot.list"),
        ("vm snapshot create web before", "vm.snapshot.create"),
        (
            "vm snapshot restore web before --yes",
            "vm.snapshot.restore",
        ),
        ("vm snapshot delete web before --yes", "vm.snapshot.delete"),
        ("vm backup web --stop", "vm.backup"),
        ("backup list", "backup.list"),
        (&format!("backup delete {BACKUP}"), "backup.delete"),
        ("backup key list", "backup.key.list"),
        ("backup key show recovery", "backup.key.get"),
        ("backup key set recovery --project lab", "backup.key.put"),
        ("backup key delete recovery", "backup.key.delete"),
        ("storage list", "storage.list"),
        ("storage show default", "storage.get"),
        ("storage set fast --path /srv/fast", "storage.put"),
        ("storage delete fast", "storage.delete"),
        ("storage capabilities", "storage.list"),
        ("node list", "node.list"),
        ("node list --cpu", "node.list"),
        ("node capabilities", "node.list"),
        ("node show attic", "node.get"),
        ("node set attic --pool slow --no-pool fast", "node.put"),
        ("node settings attic", "node.settings.get"),
        ("node settings attic --vcpus 4", "node.settings.put"),
        (
            "node settings attic --cpu-overcommit 1.5",
            "node.settings.put",
        ),
        (
            "node settings attic --shutdown-timeout 5m",
            "node.settings.put",
        ),
        ("node settings attic --stop-timeout 5m", "node.settings.put"),
        ("node rollback attic --no-wait", "node.system"),
        ("node remove cellar", "node.delete"),
        ("fleet settings", "fleet.settings.get"),
        ("fleet settings --vm-vcpus 8", "fleet.settings.put"),
        (
            "fleet settings --project lab --vm-vcpus 4",
            "fleet.settings.put",
        ),
        ("settings show --project lab --node attic", "settings.show"),
        ("fleet invite list", "invite.list"),
        (
            "fleet invite revoke i_aaaaaaaaaaaaaaaaaaaaaaaaaa",
            "invite.delete",
        ),
        ("fleet relay list", "relay.list"),
        ("fleet relay show home", "relay.get"),
        ("fleet relay set home --disabled true", "relay.put"),
        ("fleet relay delete home", "relay.delete"),
        ("whoami", "whoami.get"),
        ("access project list", "project.list"),
        ("access project show lab", "project.get"),
        ("access project set lab --description x", "project.put"),
        ("access project delete lab", "project.delete"),
        ("access user list", "user.list"),
        ("access user show ana", "user.get"),
        ("access user set ana --local-uid attic=1000", "user.put"),
        ("access user delete ana", "user.delete"),
        ("access group list", "group.list"),
        ("access group show ops", "group.get"),
        ("access group set ops --add ida --remove ana", "group.put"),
        ("access group delete ops", "group.delete"),
        ("access role list", "role.list"),
        ("access role show starter", "role.get"),
        ("access role set starter --allow vm.console", "role.put"),
        ("access role delete starter", "role.delete"),
        ("access acl list", "acl.list"),
        ("access acl show ana-lab", "acl.get"),
        ("access acl set ana-lab --role viewer", "acl.put"),
        (
            "access acl set ana-lab --group ops --path /pools/fast",
            "acl.put",
        ),
        ("access acl delete ana-lab", "acl.delete"),
        ("access token list", "token.list"),
        ("access token show ci", "token.get"),
        (
            "access token set ci --role /projects/lab=viewer",
            "token.put",
        ),
        ("access token delete ci", "token.delete"),
        ("access device list", "device.list"),
        ("access device show laptop", "device.get"),
        ("access device set laptop --ceiling viewer", "device.put"),
        ("access device delete laptop", "device.delete"),
        (
            "access effective /projects/lab --user ana",
            "access.effective",
        ),
        ("grant list", "grant.list"),
        ("grant show lab", "grant.get"),
        ("grant bind lab db", "grant.put"),
        ("grant unbind lab web", "grant.put"),
        ("grant delete lab", "grant.delete"),
        ("audit --since 1h --denied --limit 5", "audit.list"),
        ("events --since 3", "event.watch"),
        ("op list", "operation.list"),
        (&format!("op show {OPERATION}"), "operation.get"),
        (&format!("op wait {OPERATION}"), "operation.get"),
        (
            &format!("op wait {OPERATION} --node {NODE}"),
            "operation.get",
        ),
        ("version", "version.get"),
    ];
    let words = |line: &str| line.split(' ').map(str::to_owned).collect();
    lines.map(|(line, op)| (words(line), op)).into()
}

#[tokio::test(flavor = "multi_thread")]
async fn every_command_works_and_its_json_parses() {
    let node = Node::start(|seen| match seen.op.id {
        // Only the node that runs an operation knows it.
        "operation.get" if seen.query("node").is_none() => problem(ProblemCode::NotFound),
        _ => everything(seen),
    });
    let mut unasked = BTreeMap::new();
    for (args, op) in commands(&node) {
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let before = node.seen().len();
        let json = node.json(&args).await;
        assert!(json.is_object(), "{args:?}: {json}");
        let command = command_in(&args).unwrap();
        assert!(
            command.operations.contains(op),
            "{args:?} is not bound to {op}"
        );
        let sent = &node.seen()[before..];
        assert!(
            sent.iter().any(|seen| seen.op.id == op),
            "{args:?} did not ask for {op}"
        );
        let table = node.ok(&args).await;
        assert!(!table.is_empty(), "{args:?}");
        assert!(
            !table.contains('{') || op == "vm.patch" || op == "audit.list",
            "{table}"
        );
        unasked
            .entry(&command.path)
            .or_insert_with(|| command.operations.clone())
            .remove(op);
    }
    unasked.retain(|_, operations| !operations.is_empty());
    assert_eq!(
        unasked,
        BTreeMap::new(),
        "they are for more than they ask for"
    );
}

/// Operations that are not in [`commands`], and why.
const NOT_IN_COMMANDS: &[&str] = &[
    // The dashboard reads these on a timer.
    "telemetry.list",
    "vm.processes",
    // For programs, not for people.
    "openapi.get",
    // The client does it for every VM that it needs to find.
    "vm.locate",
    // `vm set` sends only what changes.
    "vm.put",
    // They need a stream, or a fleet with keys. Other tests are about them.
    "vm.console",
    "vm.exec",
    "vm.connect",
    "image.export",
    "fleet.get",
    "fleet.claim",
    "fleet.join",
    "roster.get",
    "roster.append",
    "invite.create",
    "invite.accept",
    "key.revoke",
    "backup.open",
    "backup.restore",
    "vm.restore",
];

/// Operations for people that are in neither list, and exceptions that nothing needs.
fn misplaced<'a>(covered: &BTreeSet<&'a str>, without: &[&'a str]) -> Vec<&'a str> {
    let for_people = OPS.iter().filter(|op| {
        let of_a_guest = op.id.starts_with("self.");
        op.auth != AuthKind::Node && !of_a_guest
    });
    let for_people: BTreeSet<_> = for_people.map(|op| op.id).collect();
    let left = &for_people - covered;
    let without = without.iter().copied().collect();
    left.symmetric_difference(&without).copied().collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn no_operation_is_forgotten() {
    let node = Node::start(everything);
    let mut covered: BTreeSet<_> = commands(&node).into_iter().map(|(_, op)| op).collect();
    assert_eq!(misplaced(&covered, NOT_IN_COMMANDS), [""; 0]);
    let gone = [NOT_IN_COMMANDS, &["vm.gone"]].concat();
    assert_eq!(misplaced(&covered, &gone), ["vm.gone"]);
    covered.remove("vm.list");
    assert_eq!(misplaced(&covered, NOT_IN_COMMANDS), ["vm.list"]);
    covered.extend(["vm.list", NOT_IN_COMMANDS[0]]);
    assert_eq!(misplaced(&covered, NOT_IN_COMMANDS), [NOT_IN_COMMANDS[0]]);
}

fn stopped(backend: &str) -> Value {
    let mut object = vm();
    object["status"]["phase"] = json!("stopped");
    object["status"]["desiredPower"] = json!("stopped");
    object["status"]["abi"] = json!({
        "backend": backend, "machine": "virt-11.1", "platformRev": 1, "digest": DIGEST,
    });
    object
}

#[tokio::test(flavor = "multi_thread")]
async fn switching_backend_requires_consent_and_pins_the_vm_and_version() {
    let node = Node::start(|seen| match seen.op.id {
        "vm.get" => ok(&stopped("qemu")),
        "vm.patch" => ok(&json!({"changed":true, "object":stopped("vz")})),
        _ => everything(seen),
    });
    let args = [
        "vm",
        "switch-backend",
        "web",
        "--project",
        "lab",
        "--to",
        "vz",
    ];
    let error = node.fails(&args, 2).await;
    assert!(error.contains("--dry-run") && error.contains("--reset-efi"));
    node.fails(
        &[
            "vm",
            "switch-backend",
            "web",
            "--to",
            "bad/name",
            "--dry-run",
        ],
        2,
    )
    .await;
    assert!(node.seen().is_empty());
    let show = node.ok(&["vm", "show", "web"]).await;
    assert!(
        show.lines()
            .any(|line| line.contains("backend") && line.contains("qemu")),
        "{show}"
    );
    for extra in [
        &["--dry-run"][..],
        &["--dry-run", "--reset-efi"],
        &["--reset-efi"],
    ] {
        let result = node.roost(&[&args[..], extra].concat()).await;
        let text = String::from_utf8(result.stdout).unwrap();
        let warning = String::from_utf8(result.stderr).unwrap();
        assert!(result.status.success(), "{warning}");
        let dry_run = extra.contains(&"--dry-run");
        let patch = node.last("vm.patch");
        assert_eq!(patch.path, format!("/v1/vms/{VM}"));
        assert_eq!(patch.headers["if-match"], "\"v7\"");
        assert_eq!(patch.query("project"), Some("lab"));
        assert_eq!(
            patch.query("dryRun"),
            Some(if dry_run { "true" } else { "false" })
        );
        assert_eq!(
            patch.json(),
            json!({
                "labels":null, "spec":null,
                "switchBackend":{"to":"vz", "resetEfi":!dry_run},
            })
        );
        if dry_run {
            assert!(text.contains("would switch to backend vz"), "{text}");
            for part in ["--reset-efi", "boot entries", "EFI/BOOT/BOOTAA64.EFI"] {
                assert!(warning.contains(part), "{warning}");
            }
        } else {
            assert!(text.contains("switched to backend vz"), "{text}");
        }
    }
    let json = node.json(&[&args[..], &["--dry-run"]].concat()).await;
    assert_eq!(json["object"]["status"]["abi"]["backend"], "vz");
}

#[tokio::test(flavor = "multi_thread")]
async fn switching_backend_does_not_report_a_pending_change_as_complete() {
    let node = Node::start(|seen| match seen.op.id {
        "vm.get" => ok(&stopped("qemu")),
        "vm.patch" => {
            let mut after = stopped("vz");
            after["status"]["lock"] = json!({
                "operation": OPERATION, "since": 1_700_000_000_000_u64, "reason": "applying",
            });
            ok(&json!({"changed": true, "object": after}))
        }
        _ => everything(seen),
    });
    let args = ["vm", "switch-backend", "web", "--to", "vz", "--reset-efi"];
    let error = node.fails(&args, 1).await;
    assert!(
        error.contains("pending") && error.contains(OPERATION),
        "{error}"
    );
    let result = node.roost(&[&["-o", "json"][..], &args].concat()).await;
    assert!(!result.status.success());
    let reply: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(reply["object"]["status"]["lock"]["operation"], OPERATION);
}

#[tokio::test(flavor = "multi_thread")]
async fn vm_changes_honor_the_timeout_without_retrying_unanswered_writes() {
    async fn unanswered(command: &[&str]) -> Node {
        let node = Node::start(|seen| match seen.op.id {
            "vm.get" => ok(&stopped("qemu")),
            "vm.patch" | "vm.rename" => Answer::NoReply,
            _ => everything(seen),
        });
        let args = [&["--timeout", "1s", "-o", "json", "vm"][..], command].concat();
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), node.roost(&args))
            .await
            .unwrap_or_else(|_| panic!("{command:?} ignored the requested timeout"));
        let error = String::from_utf8(result.stderr).unwrap();
        assert_eq!(result.status.code(), Some(5), "{command:?}: {error}");
        assert!(error.contains("outcome is unknown"), "{error}");
        assert!(result.stdout.is_empty());
        node
    }

    let (switch, set, rename) = tokio::join!(
        unanswered(&["switch-backend", "web", "--to", "vz", "--reset-efi"]),
        unanswered(&["set", "web", "--cpus", "4"]),
        unanswered(&["rename", "web", "shop"]),
    );
    for node in [switch, set] {
        let calls = node.seen();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].op.id, "vm.get");
        assert_eq!(calls[1].op.id, "vm.patch");
        assert_eq!(calls[1].headers["if-match"], "\"v7\"");
    }
    let calls = rename.seen();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].op.id, "vm.rename");
}

#[tokio::test(flavor = "multi_thread")]
async fn switching_backend_never_retries_with_a_new_version_or_accepts_the_wrong_pin() {
    let args = ["vm", "switch-backend", "web", "--to", "vz", "--reset-efi"];
    for stale in [true, false] {
        let node = Node::start(move |seen| match seen.op.id {
            "vm.get" => ok(&stopped("qemu")),
            "vm.patch" if stale => problem(ProblemCode::PreconditionFailed),
            "vm.patch" => ok(&json!({"changed":false, "object":stopped("qemu")})),
            _ => everything(seen),
        });
        node.fails(&args, 1).await;
        assert_eq!(node.seen().len(), 2);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_and_resume_reject_unrelated_operations() {
    let node = Node::start(|seen| match seen.op.id {
        "vm.pause" => ok(&replies::operation("succeeded")),
        "vm.resume" => {
            let mut reply = replies::operation("running");
            reply["kind"] = "resume".into();
            ok(&reply)
        }
        _ => everything(seen),
    });
    let error = node.fails(&["vm", "pause", VM, "--no-wait"], 1).await;
    assert!(error.contains("did not confirm pause"), "{error}");
    let error = node.fails(&["vm", "resume", VM], 1).await;
    assert!(error.contains("different operation"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_has_one_destination_and_one_action() {
    let node = Node::start(everything);
    let args = ["vm", "move", "web", "--project", "lab", "--to", "cellar"];
    for (flag, dry_run) in [("--dry-run", true), ("--cancel", false)] {
        node.ok(&[&args[..], &[flag]].concat()).await;
        let sent = node.last("vm.move");
        assert_eq!(sent.query("project"), Some("lab"));
        assert_eq!(
            sent.json(),
            json!({ "to": "cellar", "dryRun": dry_run, "cancel": !dry_run })
        );
    }
    for (flag, reset) in [("--dry-run", false), ("--reset-efi", true)] {
        node.ok(&[&args[..], &["--backend", "vz", flag]].concat())
            .await;
        let sent = node.last("vm.move");
        assert_eq!(
            sent.json(),
            json!({
                "to":"cellar", "cancel":false, "dryRun": !reset,
                "switchBackend":{"to":"vz","resetEfi":reset}
            })
        );
    }
    for invalid in [
        vec!["--backend", "qemu"],
        vec!["--reset-efi"],
        vec!["--cancel", "--backend", "vz"],
        vec!["--dry-run", "--backend", "vz", "--reset-efi"],
    ] {
        node.fails(&[&args[..], &invalid[..]].concat(), 2).await;
    }
    node.fails(&[&args[..], &["--dry-run", "--cancel"]].concat(), 2)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_destination_is_not_a_positive_compatibility_result() {
    let node = Node::start(|_| {
        ok(&json!({
            "vm": VM, "from": NODE, "to": NODE, "complete": false,
            "unavailable": true, "blockers": [],
        }))
    });
    let output = node
        .roost(&["vm", "move", "web", "--to", "cellar", "--dry-run"])
        .await;
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("unknown")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_blocked_move_shows_every_reason_and_fails() {
    let node = Node::start(|seen| {
        if seen.op.id == "vm.move" {
            return ok(&json!({
                "vm": VM, "from": NODE, "to": NODE, "complete": false,
                "blockers": ["the guest runs", "the pool is full"],
            }));
        }
        everything(seen)
    });
    let args = ["vm", "move", "web", "--to", "cellar", "--dry-run"];
    let output = node.roost(&args).await;
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).unwrap();
    for reason in ["the guest runs", "the pool is full"] {
        assert!(text.contains(reason), "{text}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_vm_gets_what_the_options_say() {
    let node = Node::start(everything);
    let key = node.write("id.pub", "ssh-ed25519 AAAA ana\n");
    let args = [
        "vm",
        "create",
        "--name",
        "web",
        "--image",
        "debian-13",
        "--cpus",
        "4",
        "--memory",
        "4G",
        "--disk",
        "20G",
        "--ssh-key",
        &key,
        "--user",
        "ana",
        "--project",
        "lab",
        "--delete-after",
        "2h",
        "--stop-timeout",
        "5m",
        "--require",
        "disk=nvme",
        "--pool",
        "fast",
        "--label",
        "tier=front",
    ];
    let created = node.json(&args).await;
    assert_eq!(created["metadata"]["id"], VM);
    assert!((node.seen().iter()).all(|seen| seen.op.id != "placement.plan"));
    let sent = node.last("vm.create").json();
    assert_eq!(sent["name"], "web");
    assert_eq!(sent["project"], "lab");
    assert_eq!(sent["labels"], json!({ "tier": "front" }));
    let spec = &sent["spec"];
    assert_eq!(spec["cpu"]["vcpus"], 4);
    assert_eq!(spec["memory"]["mib"], 4096);
    assert_eq!(spec["deleteAfterSeconds"], 7200);
    assert_eq!(spec["stop"]["gracefulTimeoutSeconds"], 300);
    for other in ["persistent", "ttlSeconds", "onExpire"] {
        assert_eq!(spec.get(other), None);
    }
    assert_eq!(spec["disks"]["root"]["size"], 20);
    assert_eq!(spec["placement"]["target"], json!({ "pool": "fast" }));
    let labels = &spec["placement"]["require"]["nodeLabels"];
    assert_eq!(labels, &json!({ "disk": "nvme" }));
    let keys = &spec["cloudInit"]["sshAuthorizedKeys"];
    assert_eq!(keys, &json!(["ssh-ed25519 AAAA ana"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_says_how_long_it_lives_only_if_somebody_typed_it() {
    let node = Node::start(everything);
    for (options, persistent) in [
        (&[][..], None),
        (&["--persistent"], Some(true)),
        (&["--ephemeral"], Some(false)),
    ] {
        node.ok(&[&["vm", "clone", "web", "copy"], options].concat())
            .await;
        // An older node refuses a word that it does not know.
        let sent = node.last("vm.clone").json();
        assert_eq!(sent.get("persistent").cloned(), persistent.map(Value::Bool));
    }
    let both = ["vm", "clone", "web", "copy", "--persistent", "--ephemeral"];
    node.fails(&both, 2).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_wants_a_vm_both_protected_and_ephemeral_hears_how_to_have_one() {
    let node = Node::start(|seen| match seen.op.id {
        "vm.patch" => {
            let field = FieldError {
                path: "protected".into(),
                code: "conflict".into(),
                message: "not that".into(),
            };
            status(422, &Problem::unprocessable(vec![field]))
        }
        _ => everything(seen),
    });
    let ends = "hint: `--protected off` in the same command";
    let stays = "hint: `--persistent` keeps the VM, and protects it";
    for (options, hint) in [
        (&["--ephemeral"][..], Some(ends)),
        (&["--keep-stopped", "1d"], Some(ends)),
        (&["--delete-after", "1d"], Some(ends)),
        (&["--protected", "on"], Some(stays)),
        (&["--ephemeral", "--protected", "on"], Some(stays)),
        (&["--cpus", "2"], None),
    ] {
        let told = (node.fails(&[&["vm", "set", "web"], options].concat(), 1)).await;
        for known in [ends, stays] {
            assert_eq!(
                told.contains(known),
                hint == Some(known),
                "{options:?}: {told}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_removes_a_node_hears_which_vms_stay_on_it() {
    let node = Node::start(everything);
    for (called, says) in [
        ("attic", "until it joins again: web"),
        ("cellar", "cannot tell which VMs cellar has"),
    ] {
        for more in [&[][..], &["--dry-run"]] {
            let args = [&["node", "remove", called], more].concat();
            let output = node.roost(&args).await;
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(output.status.success(), "{stderr}");
            assert!(stderr.contains(says), "{args:?}: {stderr}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_shows_the_decision_and_creates_nothing() {
    let args = ["vm", "create", "web", "--image", "debian-13", "--dry-run"];
    let taken = Node::start(everything).fails(&args, 1).await;
    let said = "there already is a VM web in the project default";
    assert!(taken.contains(said), "{taken}");

    let node = Node::start(|seen| match seen.op.id {
        "vm.get" => problem(ProblemCode::NotFound),
        _ => everything(seen),
    });
    let args = ["vm", "create", "web", "--image", "debian-13", "--dry-run"];
    let table = node.ok(&args).await;
    for shown in [
        "NODE",
        "SCORE",
        "attic",
        "900",
        "cellar",
        "wrong pool",
        "would run on attic",
    ] {
        assert!(table.contains(shown), "{shown}: {table}");
    }
    assert!(node.seen().iter().all(|seen| seen.op.id != "vm.create"));

    let node =
        Node::start(|_| ok(&json!({ "decision": { "chosen": [], "rejected": [] }, "pins": {} })));
    let error = node.fails(&args, 1).await;
    assert!(error.contains("no node can take this VM"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_keeps_what_it_does_not_name_and_sees_other_writers() {
    let node = Node::start(everything);
    node.ok(&["access", "group", "set", "ops", "--add", "ida"])
        .await;
    let put = node.last("group.put");
    assert_eq!(put.headers["if-match"], "\"v7\"");
    let body = put.json();
    assert_eq!(body["spec"]["members"], json!(["ana", "eva", "ida"]));
    assert_eq!(body["labels"], json!({ "site": "attic" }));

    let args = [
        "access",
        "group",
        "set",
        "ops",
        "--unlabel",
        "site",
        "--force",
    ];
    node.ok(&args).await;
    let put = node.last("group.put");
    assert_eq!(put.query("force"), Some("true"));
    assert_eq!(put.json()["labels"], json!({}));

    node.ok(&["vm", "set", "web", "--cpus", "4"]).await;
    let body = node.last("vm.patch").json();
    assert_eq!(body["spec"], json!({ "cpu": { "vcpus": 4 } }));
    assert_eq!(body["labels"], Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_change_offers_to_remove_a_label() {
    let node = Node::start(everything);
    for (command, is_new) in [
        ("access token create", true),
        ("access device create", true),
        ("grant create", true),
        ("access token set", false),
        ("access device set", false),
        ("grant bind", false),
    ] {
        let args: Vec<_> = command.split(' ').chain(["--help"]).collect();
        let help = node.ok(&args).await;
        for offered in ["--dry-run", "--force", "--adopt", "--label"] {
            assert!(help.contains(offered), "{command}: {help}");
        }
        assert_eq!(help.contains("--unlabel"), !is_new, "{command}: {help}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn something_new_has_no_label_to_remove() {
    let node = Node::start(everything);
    for command in [
        "access token create ci --key-file ci.pem",
        "access device create tablet",
        "grant create lab --max-vms 1",
    ] {
        let removal = ["--label", "a=b", "--unlabel", "a"];
        let args: Vec<_> = command.split(' ').chain(removal).collect();
        let error = node.fails(&args, 2).await;
        assert!(error.contains("--unlabel"), "{command}: {error}");
    }
    assert!(node.seen().is_empty());
}

/// It can do that for itself, or the node says that it did.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_known_only_in_part_is_shown_and_not_written_back() {
    let change = |object: &mut Value, by_node: bool| {
        if by_node {
            object["metadata"]["partial"] = true.into();
        } else {
            object["spec"]["until"] = 9.into();
        }
    };
    for by_node in [false, true] {
        let node = Node::start(move |seen| match everything(seen) {
            Answer::Reply(status, body) if seen.op.id == "group.get" => {
                let mut group = serde_json::from_slice(&body).unwrap();
                change(&mut group, by_node);
                Answer::Reply(status, group.to_string().into())
            }
            answer => answer,
        });
        let shown = node.json(&["access", "group", "show", "ops"]).await;
        assert_eq!(shown["metadata"]["partial"], true);
        let set = ["access", "group", "set", "ops", "--add", "ida"];
        let refused = node.fails(&set, 1).await;
        assert!(
            refused.contains("a newer Roost release wrote ops"),
            "{refused}"
        );
        assert!(node.seen().iter().all(|seen| seen.op.id == "group.get"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_is_made_again_if_somebody_else_was_faster() {
    let others = AtomicU32::new(0);
    let node = Node::start(move |seen| match seen.op.id {
        "vm.get" => {
            let mut vm = vm();
            let changed = others.load(Ordering::SeqCst);
            vm["metadata"]["resourceVersion"] = format!("v{changed}").into();
            vm["metadata"]["labels"] = json!({ "changes": changed.to_string() });
            ok(&vm)
        }
        "vm.patch" if others.fetch_add(1, Ordering::SeqCst) < 2 => {
            problem(ProblemCode::PreconditionFailed)
        }
        _ => everything(seen),
    });
    node.ok(&["vm", "set", "web", "--label", "site=berlin"])
        .await;
    let patch = node.last("vm.patch");
    assert_eq!(patch.headers["if-match"], "\"v2\"");
    let labels = json!({ "changes": "2", "site": "berlin" });
    assert_eq!(patch.json()["labels"], labels);

    let node = Node::start(|seen| match seen.op.id {
        "vm.patch" => problem(ProblemCode::PreconditionFailed),
        _ => everything(seen),
    });
    node.fails(&["vm", "set", "web", "--cpus", "4"], 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn eight_changes_at_once_are_all_made() {
    let version = AtomicU32::new(0);
    let made = Arc::new(AtomicU32::new(0));
    let count = made.clone();
    let node = Node::start(move |seen| match seen.op.id {
        "vm.get" => {
            let mut vm = vm();
            let version = version.load(Ordering::SeqCst);
            vm["metadata"]["resourceVersion"] = version.to_string().into();
            ok(&vm)
        }
        "vm.patch" => {
            let based_on = seen.headers["if-match"].to_str().unwrap();
            let based_on: u32 = based_on.trim_matches('"').parse().unwrap();
            let (seq, next) = (Ordering::SeqCst, based_on + 1);
            if version.compare_exchange(based_on, next, seq, seq).is_err() {
                return problem(ProblemCode::PreconditionFailed);
            }
            count.fetch_add(1, seq);
            everything(seen)
        }
        _ => everything(seen),
    });
    let set = || node.ok(&["vm", "set", "web", "--label", "a=b"]);
    tokio::join!(set(), set(), set(), set(), set(), set(), set(), set());
    assert_eq!(made.load(Ordering::SeqCst), 8);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_does_not_exist_is_created_from_the_options() {
    let node = Node::start(|seen| match seen.op.id {
        "project.get" => problem(ProblemCode::NotFound),
        _ => everything(seen),
    });
    let done = node.ok(&["access", "project", "set", "lab"]).await;
    assert_eq!(done, "created project lab\n");
    assert!(!node.last("project.put").headers.contains_key("if-match"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_is_adopted_even_when_nothing_else_changes() {
    let node = Node::start(everything);
    let puts = || {
        let seen = node.seen().into_iter();
        seen.filter(|seen| seen.op.id == "node.settings.put")
            .count()
    };
    node.ok(&["node", "settings", "attic"]).await;
    assert_eq!(puts(), 0);
    node.ok(&["node", "settings", "attic", "--adopt"]).await;
    assert_eq!(puts(), 1);
    assert_eq!(node.last("node.settings.put").query("adopt"), Some("true"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grant_says_how_far_the_new_vms_get() {
    let node = Node::start(|seen| match seen.op.id {
        "grant.get" => problem(ProblemCode::NotFound),
        _ => everything(seen),
    });
    let args = [
        "grant",
        "create",
        "lab",
        "--project",
        "lab",
        "--bind",
        "web",
        "--max-vms",
        "2",
        "--network",
        "user",
        "--reach",
        "all",
        "--image",
        "debian-13",
    ];
    let output = node.roost(&args).await;
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("the host itself"), "{stderr}");
    let spec = &node.last("grant.put").json()["spec"];
    assert_eq!(spec["bind"], json!(["web"]));
    assert_eq!(spec["ceilings"]["maxVms"], 2);
    assert_eq!(spec["ceilings"]["networks"], json!(["user"]));
    assert_eq!(spec["ceilings"]["reach"], "all");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_not_the_home_cannot_say_what_a_grant_uses() {
    let node = Node::start(|seen| {
        let Answer::Reply(200, body) = everything(seen) else {
            panic!("no grant for {}", seen.op.id);
        };
        let mut grants: Value = serde_json::from_slice(&body).unwrap();
        grants["items"][0]["status"]["usage"] = Value::Null;
        ok(&grants)
    });
    assert!(node.ok(&["grant", "list"]).await.contains("?/3"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_is_unbound_by_its_name_when_the_grant_has_its_id() {
    let node = Node::start(everything);
    node.ok(&["grant", "unbind", "lab", "web"]).await;
    assert_eq!(node.last("grant.put").json()["spec"]["bind"], json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_operation_is_found_on_the_node_that_runs_it() {
    let node = Node::start(|seen| match seen.op.id {
        "operation.get" if seen.query("node").is_none() => problem(ProblemCode::NotFound),
        _ => everything(seen),
    });
    let shown = node.json(&["op", "show", OPERATION]).await;
    assert_eq!(shown["state"], "running");
    let unknown = "018bcfe5-6800-7000-8000-0000000000ff";
    node.fails(&["op", "show", unknown], 4).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_event_is_one_line() {
    let events = |_: &_| {
        let text = format!("{}\n{}\n", event(1), event(2));
        Answer::Reply(200, text.into())
    };
    let node = Node::start(events);
    let text = node
        .ok(&["--output", "json", "events", "--project", "lab"])
        .await;
    let seqs: Vec<_> = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["seq"].clone())
        .collect();
    assert_eq!(seqs, [1, 2]);
    assert_eq!(node.last("event.watch").query("project"), Some("lab"));
    let output = node.roost(&["events"]).await;
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(text.lines().count(), 2, "{text}");
    assert!(text.contains(r"two\nlines"), "{text}");
    let end = String::from_utf8(output.stderr).unwrap();
    assert_eq!(
        end,
        "the node has ended the list; `--since 2` goes on from here\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_list_says_who_did_not_answer() {
    let node = Node::start(everything);
    let output = node.roost(&["vm", "list"]).await;
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("cellar did not answer: timed out"),
        "{stderr}"
    );
}

fn node_with(change: impl Fn(&mut Value)) -> Value {
    let mut node = replies::node();
    change(&mut node["status"]);
    node
}

fn line<'a>(shown: &'a str, name: &str) -> &'a str {
    let line = shown.lines().find(|line| line.starts_with(name));
    let line = line.unwrap_or_else(|| panic!("no {name} in {shown}"));
    line[name.len()..].trim()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_says_what_it_can_do_and_why_not_more() {
    let node = Node::start(everything);
    let shown = node.ok(&["node", "show", "attic"]).await;
    assert_eq!(line(&shown, "cpu "), "AMD Ryzen 9 9950X, x86-64-v3");
    let threads = "8 threads, given to VMs as 32 vCPUs";
    assert_eq!(line(&shown, "cpu threads "), threads);
    let memory = "17408 MiB, given to VMs as 16384 MiB";
    assert_eq!(line(&shown, "memory "), memory);
    assert!(!shown.contains("status.machine"), "{shown}");
    assert_eq!(line(&shown, "VMs inside "), "possible");
    assert_eq!(line(&shown, "last seen "), "2023-11-14T22:13:20Z");
    assert_eq!(line(&shown, "cpu types "), "EPYC-v4, Haswell-v2");
    let limits =
        "qemu, for each VM at most 8 vCPUs, 16384 MiB of memory, 16 disks and 1 network interface";
    assert_eq!(line(&shown, "backend "), limits);
    let why = "copy (VM generation id) on this host: it is too old";
    assert!(shown.contains(why), "{shown}");
    assert!(!shown.contains("status.offers"), "{shown}");
    assert!(!shown.contains("is a VM"), "{shown}");

    let node = Node::start(|_| {
        ok(&node_with(|status| {
            status["cpu"] = json!({ "name": "Cortex-A72", "commonTypes": [], "aes": false });
            status["virtualMachine"] = json!(true);
            status["offers"][0]["caps"] = json!([]);
            status["offers"][0]["blocked"] = json!(["/dev/kvm is missing"]);
        }))
    });
    let shown = node.ok(&["node", "show", "attic"]).await;
    assert_eq!(line(&shown, "cpu "), "Cortex-A72, no AES");
    let why = "impossible: this backend cannot run VMs: /dev/kvm is missing";
    assert_eq!(line(&shown, "VMs inside "), why);
    assert_eq!(line(&shown, "no VMs "), "/dev/kvm is missing");
    assert!(shown.contains("is a VM"), "{shown}");
    assert!(!shown.contains("without"), "{shown}");

    // A node that has never answered.
    let node = Node::start(|_| {
        ok(&node_with(|status| {
            for unknown in ["cpu", "machine", "virtualMachine"] {
                status[unknown] = Value::Null;
            }
            status["offers"] = json!([]);
        }))
    });
    let shown = node.ok(&["node", "show", "attic"]).await;
    for unknown in ["VMs inside", "cpu threads", "status.machine"] {
        assert!(!shown.contains(unknown), "{shown}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn node_show_reports_nesting_separately_and_distrusts_cached_answers() {
    for (online, problem) in [(true, None), (false, None), (true, Some("out of date"))] {
        let node = Node::start(move |_| {
            ok(&node_with(|status| {
                status["online"] = json!(online);
                status["problem"] = json!(problem);
                let mut other = status["offers"][0].clone();
                other["backend"] = json!("vz");
                other["caps"] = json!(["cpu.nested-off"]);
                status["offers"].as_array_mut().unwrap().push(other);
            }))
        });
        let shown = node.ok(&["node", "show", "attic"]).await;
        let answers: Vec<_> = shown
            .lines()
            .filter_map(|row| row.strip_prefix("VMs inside "))
            .map(str::trim)
            .collect();
        if online && problem.is_none() {
            assert_eq!(answers.len(), 2, "{shown}");
            assert_eq!(answers[0], "possible");
            assert!(answers[1].starts_with("impossible:"), "{shown}");
        } else {
            assert_eq!(answers, ["unknown", "unknown"], "{shown}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_with_the_processor_of_its_node_says_which_that_is() {
    let show = async |model: &str, cpu: Value| {
        let mut vm = vm();
        vm["spec"]["cpu"]["model"] = json!(model);
        vm["status"]["cpu"] = cpu;
        let node = Node::start(move |_| ok(&vm));
        let shown = node.ok(&["vm", "show", "web"]).await;
        line(&shown, "cpu type ").to_owned()
    };
    let cpu = json!({ "name": "Cortex-A72", "commonTypes": [], "aes": false });
    assert_eq!(show("host", cpu.clone()).await, "host: Cortex-A72, no AES");
    // It runs with the old type until it restarts.
    assert_eq!(show("EPYC-v4", cpu).await, "EPYC-v4");
    assert_eq!(show("EPYC-v4", Value::Null).await, "EPYC-v4");
}

#[tokio::test(flavor = "multi_thread")]
async fn compare_backend_offers_without_counting_stale_or_blocked_answers() {
    let mut mac = node_with(|status| {
        status["hostOs"] = json!("macos");
        status["arch"] = json!("aarch64");
        let mut qemu = status["offers"][0].clone();
        qemu["arch"] = json!("aarch64");
        qemu["accelerator"] = json!("hvf");
        qemu["vmmVersion"] = json!("11.1.2");
        let mut vz = qemu.clone();
        vz["backend"] = json!("vz");
        vz["accelerator"] = Value::Null;
        vz["blocked"] = json!(["missing entitlement"]);
        status["offers"] = json!([qemu, vz]);
    });
    mac["metadata"]["name"] = json!("studio");
    let mut offline = node_with(|status| status["online"] = json!(false));
    offline["metadata"]["name"] = json!("old");
    let mut silent = node_with(|status| status["offers"] = json!([]));
    silent["metadata"]["name"] = json!("silent");
    let node = Node::start(move |_| ok(&json!({"items":[mac, offline, silent], "unreachable":[]})));
    let table = node.ok(&["node", "capabilities"]).await;
    for (field, expected) in [
        ("FEATURE", "studio/qemu studio/vz old/qemu silent"),
        ("state", "reported blocked offline unknown"),
        ("host OS", "macos macos ? ?"),
        ("guest arch", "aarch64 aarch64 x86_64 ?"),
        ("accelerator", "hvf - - ?"),
        ("cpu.nested ", "yes ? ? ?"),
        ("boot.uefi ", "no ? ? ?"),
    ] {
        let values = line(&table, field)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(values, expected, "{table}");
    }
    assert!(table.contains("missing entitlement"));
    let json = node.json(&["node", "capabilities"]).await;
    assert_eq!(
        json["items"][0]["status"]["offers"][0]["vmmVersion"],
        "11.1.2"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_processors_of_a_fleet_can_be_compared() {
    let compare = async |others: &[Value]| {
        let mut items = vec![replies::node()];
        items.extend_from_slice(others);
        let node = Node::start(move |_| ok(&json!({ "items": items, "unreachable": [] })));
        let output = node.roost(&["node", "list", "--cpu"]).await;
        assert!(output.status.success());
        [output.stdout, output.stderr].map(|text| String::from_utf8(text).unwrap())
    };
    let old = node_with(|status| {
        status["cpu"]["name"] = json!("Intel Xeon E5-2620");
        status["cpu"]["commonTypes"] = json!(["x86-64-v2"]);
        status["offers"][0]["caps"] = json!([]);
    });
    let pi = node_with(|status| {
        status["arch"] = json!("aarch64");
        status["cpu"] = json!({ "name": "Cortex-A72", "commonTypes": [], "aes": false });
        status["offers"][0]["caps"] = json!([]);
    });
    let silent = node_with(|status| {
        status["cpu"] = Value::Null;
        status["offers"] = json!([]);
    });
    let [table, note] = compare(&[old.clone(), pi.clone()]).await;
    let rows: Vec<Vec<_>> = (table.lines())
        .map(|line| {
            line.split("  ")
                .map(str::trim)
                .filter(|cell| !cell.is_empty())
                .collect()
        })
        .collect();
    assert_eq!(
        rows[1],
        [
            "attic",
            "x86_64",
            "AMD Ryzen 9 9950X",
            "x86-64-v3",
            "possible"
        ]
    );
    assert_eq!(
        rows[2][2..],
        ["Intel Xeon E5-2620", "x86-64-v2", "impossible"]
    );
    assert_eq!(
        rows[3][1..],
        ["aarch64", "Cortex-A72, no AES", "impossible"]
    );
    assert_eq!(note, "all x86_64 nodes have x86-64-v2\n");

    let [_, note] = compare(&[old, silent]).await;
    assert_eq!(note, "all x86_64 nodes that answered have x86-64-v2\n");
    assert_eq!(compare(&[pi]).await[1], "");
}

#[tokio::test(flavor = "multi_thread")]
async fn what_a_vm_does_without_is_shown() {
    let node = Node::start(|_| {
        let mut vm = vm();
        let message = "the backend small cannot do that";
        vm["status"]["missing"] = json!([{ "capability": "a.new.one", "message": message }]);
        ok(&vm)
    });
    let shown = node.ok(&["vm", "show", "web"]).await;
    let line = shown.lines().find(|line| line.starts_with("without"));
    let line = line.unwrap_or_else(|| panic!("{shown}"));
    assert!(line.ends_with("a.new.one: the backend small cannot do that"));
}

/// Whoever looks at a VM has to see what changes with the defaults of its project, and whom to ask.
#[tokio::test(flavor = "multi_thread")]
async fn values_that_nobody_chose_say_where_they_come_from() {
    let node = Node::start(|_| {
        let mut vm = vm();
        vm["metadata"]["project"] = "lab".into();
        vm["spec"] = json!({
            "cpu": { "vcpus": 2, "model": "host" }, "memory": { "mib": 2048 },
            "nics": { "lan": { "reach": "internet" } }, "runStrategy": "rerunOnFailure",
            "autostart": { "enabled": false }, "stop": { "gracefulTimeoutSeconds": 600 },
            "persistent": false, "deleteAfterSeconds": 60, "protected": false,
        });
        vm["status"]["expiresAt"] = 1_700_000_000_000_u64.into();
        vm["status"]["cpu"] = json!({ "name": "Cortex-A76", "commonTypes": [], "aes": true });
        vm["status"]["origins"] = json!({
            "cpu.vcpus": { "from": "builtIn", "cutBy": "node" }, "cpu.model": { "from": "builtIn" },
            "memory.mib": { "from": "builtIn", "cutBy": "fleet" },
            "nics": { "from": "builtIn" },
            "nics.lan.reach": { "from": "builtIn", "cutBy": "grant" },
            "runStrategy": { "from": "node" },
            "autostart.enabled": { "from": "fleet" }, "protected": { "from": "a new place" },
            "stop.gracefulTimeoutSeconds": { "from": "project" },
            "deleteAfterSeconds": { "from": "limit", "cutBy": "grant" },
            "persistent": { "from": "project" },
        });
        ok(&vm)
    });
    let shown = node.ok(&["vm", "show", "web"]).await;
    for (name, value) in [
        (
            "vcpus",
            "2 (default of Roost, cut to the limit of the node)",
        ),
        ("cpu type", "host: Cortex-A76 (default of Roost)"),
        (
            "memory",
            "2048 MiB (default of Roost, cut to the limit of the fleet)",
        ),
        ("network", "user (lan) (default of Roost)"),
        (
            "reaches",
            "the internet (default of Roost, cut to what the grant allows)",
        ),
        ("run strategy", "rerun-on-failure (default of node attic)"),
        ("autostart", "no (default of the fleet)"),
        ("stop timeout", "600 s (default of project lab)"),
        ("protected", "no (default)"),
        (
            "is deleted at",
            "2023-11-14T22:13:20Z (what the grant allows)",
        ),
        ("persistent", "no (default of project lab)"),
    ] {
        let line = shown.lines().find(|line| line.starts_with(name));
        let line = line.unwrap_or_else(|| panic!("no {name}: {shown}"));
        assert_eq!(line[name.len()..].trim(), value, "{shown}");
    }
}

/// The nodes of a fleet get a new version one after the other.
#[tokio::test(flavor = "multi_thread")]
async fn the_end_of_a_vm_is_shown_in_the_words_of_any_version() {
    for (words, persistent, says) in [
        (
            json!({ "persistent": true, "ttlSeconds": 60, "onExpire": "stop" }),
            "yes",
            "is stopped at",
        ),
        (
            json!({ "ttlSeconds": 60, "onExpire": "stop" }),
            "yes",
            "is stopped at",
        ),
        (
            json!({ "persistent": false, "deleteAfterSeconds": 60 }),
            "no",
            "is deleted at",
        ),
        (
            json!({ "ttlSeconds": 60, "onExpire": "delete" }),
            "no",
            "is deleted at",
        ),
    ] {
        let node = Node::start(move |_| {
            let mut vm = vm();
            let spec = vm["spec"].as_object_mut().unwrap();
            spec.extend(words.as_object().unwrap().clone());
            vm["status"]["expiresAt"] = 1_700_000_000_000_u64.into();
            ok(&vm)
        });
        let shown = node.ok(&["vm", "show", "web"]).await;
        let line = |name| {
            shown
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .map(str::trim)
        };
        assert_eq!(line("persistent"), Some(persistent), "{shown}");
        assert_eq!(line(says), Some("2023-11-14T22:13:20Z"), "{shown}");
    }
}

/// shows vm.idle on any
#[tokio::test(flavor = "multi_thread")]
async fn a_vm_says_for_how_long_nobody_has_used_it() {
    let paused = "3h 25m (not counting now: the guest is paused)";
    let typed = "2023-11-14T22:13:20Z: somebody typed on its console";
    for (idle, last_used, unused) in [
        (Value::Null, None, None),
        (json!({ "unusedSeconds": 59 }), None, Some("59s")),
        (
            json!({
                "unusedSeconds": 12_300, "standsStill": "the guest is paused",
                "lastUse": { "by": "console", "at": 1_700_000_000_000_u64 },
            }),
            Some(typed),
            Some(paused),
        ),
        (
            json!({
                "unusedSeconds": 0,
                "lastUse": { "by": "something new", "at": 1_700_000_000_000_u64 },
            }),
            Some("2023-11-14T22:13:20Z"),
            Some("0s"),
        ),
    ] {
        let node = Node::start(move |_| {
            let mut vm = vm();
            vm["status"]["idle"] = idle.clone();
            ok(&vm)
        });
        let shown = node.ok(&["vm", "show", "web"]).await;
        let line = |name| {
            let mut lines = shown.lines();
            lines.find_map(|line| line.strip_prefix(name).map(str::trim))
        };
        assert_eq!(line("last used"), last_used, "{shown}");
        assert_eq!(line("unused for"), unused, "{shown}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_says_how_its_agent_is() {
    let shows = async |agent: Value| {
        let node = Node::start(move |_| {
            let mut vm = vm();
            vm["status"]["agent"] = agent.clone();
            // Nobody chose it.
            vm["spec"]["disks"]["root"]["size"] = Value::Null;
            ok(&vm)
        });
        node.ok(&["vm", "show", "web"]).await
    };
    let none: [&str; 0] = [];
    let agent = |state| json!({ "state": state, "version": null, "addresses": none });
    let disk = "root: from image debian-13, 20 GiB, serial 0a1b2c3d4e5f6071";
    assert!(shows(agent("absent")).await.contains(disk));
    assert!(shows(agent("absent")).await.contains("none has answered"));
    let mut off = agent("absent");
    off["reason"] = "agent.install is off".into();
    assert!(shows(off).await.contains("none: agent.install is off"));
    let mut starting = agent("starting");
    assert!(shows(starting.clone()).await.contains("not there yet\n"));
    starting["reason"] = "the guest installs it".into();
    let starting = shows(starting).await;
    let expected = "not there yet; the guest installs it";
    assert!(starting.contains(expected), "{starting}");
    let mut ready = agent("ready");
    ready["version"] = "0.1.0".into();
    ready["addresses"] = json!(["10.0.2.15"]);
    let ready = shows(ready).await;
    assert!(ready.contains("ready (0.1.0)"), "{ready}");
    assert!(
        ready.contains("10.0.2.15 (only inside the guest)"),
        "{ready}"
    );
    let mut lost = agent("lost");
    lost["reason"] = "the agent hung up".into();
    lost["since"] = 1_700_000_000_000_u64.into();
    let lost = shows(lost).await;
    let expected = "lost since 2023-11-14T22:13:20Z: the agent hung up";
    assert!(lost.contains(expected), "{lost}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_says_that_its_guest_has_no_address() {
    let shows = async |addresses: Value| {
        let node = Node::start(move |_| {
            let mut vm = vm();
            vm["status"]["nics"][0]["addresses"] = addresses.clone();
            vm["status"]["agent"]["addresses"] = json!([]);
            ok(&vm)
        });
        node.ok(&["vm", "show", "web"]).await
    };
    let bare = shows(json!([])).await;
    assert!(bare.contains("02:00:00:00:00:01 (lan)"), "{bare}");
    let expected = "none on lan: the guest has not set up this network card";
    assert!(bare.contains(expected), "{bare}");
    for others in [json!(null), json!(["10.0.2.15"])] {
        let shown = shows(others).await;
        assert!(shown.contains("02:00:00:00:00:01 (lan)"), "{shown}");
        assert!(!shown.contains("none on"), "{shown}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_takes_a_disk_out_of_a_vm_hears_where_it_is() {
    let node = Node::start(|seen| match seen.op.id {
        "vm.patch" => {
            let mut after = vm();
            after["spec"]["disks"] = json!({});
            ok(&json!({ "changed": true, "object": after }))
        }
        _ => ok(&vm()),
    });
    let change = r#"{ "disks": { "root": null } }"#;
    let set = ["vm", "set", "web", "--file", "-"];
    let said = async |args: &[&str]| {
        let output = node.roost_with(args, change.as_bytes()).await;
        String::from_utf8(output.stderr).unwrap()
    };
    let real = said(&set).await;
    assert!(real.contains("root is taken out of the VM"), "{real}");
    let trial = said(&[&set[..], &["--dry-run"]].concat()).await;
    assert!(!trial.contains("taken out"), "{trial}");
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_deletes_a_vm_learns_which_of_its_disks_stay() {
    let node = Node::start(|seen| {
        if seen.op.id != "vm.get" {
            return everything(seen);
        }
        let mut vm = vm();
        let volume = "018bcfe5-6800-7000-8000-000000000003";
        vm["status"]["disks"] = json!([
            { "name": "data", "serial": "1a1b2c3d4e5f6071", "size": 1, "volume": volume },
            { "name": "root", "serial": "0a1b2c3d4e5f6071", "size": 20 },
        ]);
        ok(&vm)
    });
    for (options, expected) in [
        (&[][..], &["data"][..]),
        (&["--force"], &["data"]),
        (&["--no-wait"], &["data"]),
        (&["--keep-volumes"], &["data", "root"]),
        (&["-o", "json"], &[]),
    ] {
        let printed = node.ok(&[&["vm", "delete", "web"], options].concat()).await;
        let disks = (printed.lines()).filter_map(|line| line.strip_prefix("its disk "));
        let disks: Vec<_> = disks.map(|line| line.split(' ').next().unwrap()).collect();
        assert_eq!(disks, expected, "{options:?}: {printed}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pool_that_nobody_can_use_is_listed_with_the_reason() {
    let node = Node::start(|_| {
        let whole = replies::object("storage").unwrap();
        let mut broken = whole.clone();
        broken["metadata"]["name"] = "attic".into();
        broken["status"]["problem"] = "input/output error".into();
        ok(&json!({ "items": [broken, whole], "unreachable": [] }))
    });
    let output = node.roost(&["storage", "list"]).await;
    assert!(output.status.success());
    let table = String::from_utf8(output.stdout).unwrap();
    let row = table.lines().find(|line| line.starts_with("attic"));
    assert!(!row.unwrap().contains(" B "), "{table}");
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(said.contains("attic now: input/output error"), "{said}");
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_changes_how_far_a_guest_gets_names_no_interface() {
    let node = Node::start(everything);
    node.ok(&["vm", "set", "web", "--reach", "all"]).await;
    let body = node.last("vm.patch").json();
    assert_eq!(
        body["spec"],
        json!({ "nics": { "lan": { "reach": "all" } } })
    );

    let node = Node::start(|_| {
        let mut vm = vm();
        vm["spec"]["nics"] = json!({});
        ok(&vm)
    });
    let set = ["vm", "set", "web", "--reach", "all"];
    let refused = node.fails(&set, 2).await;
    assert!(refused.contains("reaches nothing"), "{refused}");
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_gives_a_right_by_a_name_sees_what_it_stands_for() {
    let said = async |refuses: &'static str, args: &str| {
        let node = Node::start(move |seen| match everything(seen) {
            _ if seen.op.id == refuses => problem(ProblemCode::Forbidden),
            // What was there before is for one person at a project.
            Answer::Reply(status, body) if seen.op.id == "acl.list" => {
                let mut list: Value = serde_json::from_slice(&body).unwrap();
                list["items"][0]["spec"]["subject"] = json!({ "group": "ops" });
                Answer::Reply(status, list.to_string().into())
            }
            answer => answer,
        });
        let args: Vec<_> = args.split(' ').collect();
        let output = node.roost(&[&["access"], &args[..]].concat()).await;
        assert!(output.status.success());
        let write = node.seen().last().unwrap().op.id;
        assert!(write.ends_with(".put"), "{write} came after it");
        String::from_utf8(output.stderr).unwrap()
    };
    let nothing = "";
    for (args, text) in [
        (
            "acl set ana-lab --group ops",
            "in the group ops now: ana, eva\n",
        ),
        (
            "acl set ana-lab --path /pools/fast --dry-run",
            "in the pool fast now, as far as you can see: attic; no answer from cellar\n",
        ),
        (
            "acl set ana-lab --path /pools/slow",
            "you see no node in the pool slow now; the entry is for all in it, now and later; no \
             answer from cellar\n",
        ),
        (
            "role set starter --allow vm.console",
            "who has the role starter now gets vm.console, as far as you can see: group ops (ana, \
             eva) at /projects/lab\n",
        ),
        ("acl set ana-lab --role viewer", nothing),
        ("role set starter --allow vm.read", nothing),
        ("role set starter --remove vm.read", nothing),
    ] {
        assert_eq!(said(nothing, args).await, text, "{args}");
    }
    // It is only said, and whoever may not know it can write all the same.
    let text = said("group.list", "acl set ana-lab --group ops").await;
    assert!(
        text.contains("cannot tell who is in the group ops"),
        "{text}"
    );
}

/// A name can mean another image on another node, and another one tomorrow.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_disk_of_a_vm_names_the_content_of_its_image() {
    let node = Node::start(everything);
    let set = ["vm", "set", "web", "--disk"];
    node.ok(&[&set[..], &["cd=image:debian-13"]].concat()).await;
    let body = node.last("vm.patch").json();
    assert_eq!(
        body["spec"],
        json!({ "disks": { "cd": { "source": { "image": format!("sha256:{DIGEST}") } } } })
    );
    let args = [&set[..], &["cd=image:arch"]].concat();
    let refused = node.fails(&args, 2).await;
    assert!(refused.contains("has no image arch"), "{refused}");
}

/// Somebody else can give the name to another VM between two tries.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_goes_only_to_the_vm_that_was_looked_at() {
    let tries = AtomicU32::new(0);
    let node = Node::start(move |seen| match seen.op.id {
        "vm.patch" if tries.fetch_add(1, Ordering::SeqCst) == 0 => {
            problem(ProblemCode::PreconditionFailed)
        }
        _ => everything(seen),
    });
    let set = ["vm", "set", "web", "--project", "lab", "--cpus", "4"];
    node.ok(&set).await;
    let seen = node.seen();
    let seen: Vec<_> = seen.iter().map(|seen| (seen.op.id, &*seen.path)).collect();
    let by_id = format!("/v1/vms/{VM}");
    assert_eq!(
        seen,
        [
            ("vm.get", "/v1/vms/web"),
            ("vm.patch", &by_id),
            ("vm.get", &by_id),
            ("vm.patch", &by_id),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_first_gives_a_vm_something_for_cloud_init_hears_what_it_does() {
    let blank = json!({ "source": "blank", "size": 8 });
    let photos = json!({ "source": { "volume": "photos" } });
    let image = json!({ "source": { "image": "debian-13" } });
    let user = json!({ "user": "ana" });
    for (root, cloud_init, install, warns) in [
        // Its system has never seen any.
        (&photos, None, None, true),
        (&blank, None, None, true),
        (&image, None, Some("off"), true),
        // It has got Roost's agent with some.
        (&image, None, None, false),
        (&photos, None, Some("on"), false),
        (&photos, Some(&user), None, false),
    ] {
        let mut before = vm();
        before["spec"]["disks"]["root"] = root.clone();
        before["spec"]["cloudInit"] = json!(cloud_init);
        before["spec"]["agent"] = json!({ "install": install.unwrap_or("on") });
        if install.is_none() {
            before["status"]["origins"] = json!({ "agent.install": { "from": "builtIn" } });
        }
        let mut after = before.clone();
        after["spec"]["cloudInit"] = user.clone();
        let node = Node::start(move |seen| match seen.op.id {
            "vm.patch" => ok(&json!({ "changed": true, "object": after })),
            _ => ok(&before),
        });
        let key = node.write("eva.pub", "ssh-ed25519 AAAAeva eva@home\n");
        let output = node.roost(&["vm", "set", "web", "--ssh-key", &key]).await;
        let said = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{said}");
        let is_said = said.contains("| roost vm set web --file -");
        assert_eq!(is_said, warns, "{root} {cloud_init:?} {install:?}: {said}");
    }
}

/// The guest does not know what to do with the space, and nobody but its owner can tell it.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_makes_a_disk_larger_hears_what_is_left_to_do() {
    let node = Node::start(|seen| {
        let mut vm = vm();
        vm["spec"]["disks"] = json!({ "root": { "source": "blank", "size": 10 } });
        if seen.op.id != "vm.patch" {
            return ok(&vm);
        }
        vm["spec"]["disks"]["root"]["size"] = 20.into();
        ok(&json!({ "changed": true, "object": vm }))
    });
    let output = node.roost(&["vm", "set", "web", "--disk", "20G"]).await;
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(said.contains("more space on root"), "{said}");
    let body = node.last("vm.patch").json();
    assert_eq!(body["spec"], json!({ "disks": { "root": { "size": 20 } } }));
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_changes_the_keys_of_a_guest_without_an_agent_hears_that_it_does_nothing() {
    for (state, warns) in [("ready", false), ("absent", true)] {
        let node = Node::start(move |seen| {
            let mut vm = vm();
            vm["status"]["agent"]["state"] = state.into();
            match seen.op.id {
                "vm.patch" => ok(&json!({ "changed": true, "object": vm })),
                _ => ok(&vm),
            }
        });
        let key = node.write("eva.pub", "ssh-ed25519 AAAAeva eva@home\n");
        let output = node.roost(&["vm", "set", "web", "--ssh-key", &key]).await;
        let said = String::from_utf8(output.stderr).unwrap();
        assert_eq!(said.contains("no agent has answered"), warns, "{said}");
        assert!(!said.contains("authorized_keys"), "{said}");
    }
}

/// The host cannot take back what cloud-init has written into the home of a user.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_takes_a_key_away_hears_where_the_guest_may_still_have_it() {
    let node = Node::start(|seen| {
        let mut vm = vm();
        vm["spec"]["cloudInit"] = json!({ "sshAuthorizedKeys": ["ssh-ed25519 AAAAeva eva@home"] });
        vm["status"]["agent"]["state"] = "ready".into();
        match seen.op.id {
            "vm.patch" => ok(&json!({ "changed": true, "object": vm })),
            _ => ok(&vm),
        }
    });
    let args = ["vm", "set", "web", "--remove-ssh-key", "eva@home"];
    let output = node.roost(&args).await;
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{said}");
    assert!(
        said.contains("is in ~/.ssh/authorized_keys there too"),
        "{said}"
    );
}

/// Nobody has said a word about the network then.
#[tokio::test(flavor = "multi_thread")]
async fn another_end_says_what_it_means_for_the_network() {
    let with = |end: &str, reach: &str, chosen: bool| {
        let mut vm = vm();
        vm["spec"]["persistent"] = (end == "stop").into();
        if end == "delete" {
            vm["spec"]["deleteAfterSeconds"] = 7200.into();
        }
        vm["spec"]["nics"]["lan"]["reach"] = reach.into();
        if !chosen {
            vm["status"]["origins"] = json!({ "nics.lan.reach": { "from": "builtIn" } });
        }
        vm
    };
    let said = async |before: Value, after: Value, option: &[&str]| {
        let node = Node::start(move |seen| match seen.op.id {
            "vm.patch" => ok(&json!({ "changed": true, "object": after })),
            _ => ok(&before),
        });
        let output = node.roost(&[&["vm", "set", "web"], option].concat()).await;
        String::from_utf8(output.stderr).unwrap()
    };
    let delete = ["--delete-after", "2h"];
    let (stays, ends) = (
        with("stop", "lan", false),
        with("delete", "internet", false),
    );
    let text = said(stays, ends.clone(), &delete).await;
    assert!(text.contains("from its next start on"), "{text}");
    let text = said(ends, with("stop", "internet", false), &["--persistent"]).await;
    assert!(text.contains("still reaches only the internet"), "{text}");
    let less = with("stop", "internet", false);
    let text = said(less, with("delete", "internet", false), &delete).await;
    assert_eq!(text, "");
    let chosen = with("stop", "internet", true);
    let text = said(chosen, with("delete", "internet", true), &delete).await;
    assert_eq!(text, "");
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_unlocks_a_vm_hears_if_nothing_had_locked_it() {
    let said = async |lock: Value| {
        let node = Node::start(move |_| {
            let mut vm = vm();
            vm["status"]["lock"] = lock.clone();
            ok(&vm)
        });
        let output = node.roost(&["vm", "unlock", "web"]).await;
        assert!(output.status.success());
        assert_eq!(node.last("vm.unlock").path, "/v1/vms/web/unlock");
        String::from_utf8(output.stderr).unwrap()
    };
    assert_eq!(said(Value::Null).await, "nothing had locked it\n");
    let lock = json!({ "operation": OPERATION, "since": 0, "reason": "vm.stop" });
    assert_eq!(said(lock).await, "");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_variable_that_names_no_place_is_named_itself() {
    let node = Node::start(everything);
    let list = async |variable: &str, value: &str| {
        let mut command = node.command(&["vm", "list"]);
        let output = command.env(variable, value).output().await.unwrap();
        let said = String::from_utf8(output.stderr).unwrap();
        (output.status.success(), said)
    };
    for variable in ["ROOST_INSTANCE", "ROOST_CONTEXT"] {
        let refused = "Not/A/Name\x1b[2J";
        let (works, said) = list(variable, refused).await;
        assert!(!works);
        assert!(said.contains(variable), "{said}");
        assert!(!said.contains("Not/A/Name"), "{said}");
        assert!(!said.contains("\x1b[2J"), "{said}");
    }
    let (works, said) = list("ROOST_CONTEXT", "").await;
    assert!(works, "{said}");
    // Without an instance, this looks for a roostd of the system or a saved context.
    let (_, said) = list("ROOST_INSTANCE", "").await;
    assert!(!said.contains("--instance <NAME>"), "{said}");
}

#[tokio::test(flavor = "multi_thread")]
async fn place_flags_win_and_only_the_chosen_place_is_validated() {
    let node = Node::start(everything);
    let invalid_utf8 = OsString::from_vec(vec![0xff]);
    let (context, instance) = ("ROOST_CONTEXT", "ROOST_INSTANCE");
    let output = node
        .command(&["vm", "list", "--instance", "roost-test"])
        .env(context, &invalid_utf8)
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");

    let output = node
        .command(&["vm", "list", "--context", "missing"])
        .env(instance, &invalid_utf8)
        .output()
        .await
        .unwrap();
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(said.contains("there is no context missing"), "{said}");

    let output = node
        .command(&["vm", "list"])
        .env(context, "missing")
        .env(instance, &invalid_utf8)
        .output()
        .await
        .unwrap();
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(said.contains("there is no context missing"), "{said}");

    let output = node
        .command(&["vm", "list"])
        .env(context, &invalid_utf8)
        .env(instance, "roost-test")
        .output()
        .await
        .unwrap();
    let said = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(2), "{said}");
    assert!(said.contains(&format!("{context} is not UTF-8")), "{said}");

    let output = node
        .command(&["vm", "list", "--help"])
        .env(context, "private-context")
        .env(instance, "private-instance")
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains(context) && help.contains(instance), "{help}");
    assert!(!help.contains("private-"), "{help}");

    let output = node
        .command(&["vm", "list", "--instance", ""])
        .env("ROOST_CONTEXT", "missing")
        .output()
        .await
        .unwrap();
    let said = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(2), "{said}");
    assert!(said.contains("--instance: invalid"), "{said}");

    let config = node.path("config/roost");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("current-context"), "home\n").unwrap();
    let output = node
        .command(&["context", "list", "--instance", "roost-test"])
        .env("ROOST_CONTEXT", "private-context\x1b[2J")
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(said.contains("ROOST_CONTEXT is set"), "{said}");
    assert!(said.contains("saved context home"), "{said}");
    assert!(!said.contains("private-context"), "{said}");
    assert!(!said.contains("\x1b[2J"), "{said}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_newer_server_is_understood() {
    let node = Node::start(|_| {
        let mut vm = vm();
        vm["status"]["phase"] = "teleporting".into();
        vm["status"]["agent"]["state"] = "dreaming".into();
        vm["status"]["mood"] = json!({ "colour": "blue" });
        vm["metadata"]["zodiac"] = "aries".into();
        vm["spec"]["hologram"] = json!([1, 2]);
        ok(&vm)
    });
    let shown = node.json(&["vm", "show", "web"]).await;
    assert_eq!(shown["status"]["phase"], "unknown");
    assert_eq!(shown["metadata"]["name"], "web");
    assert!(node.ok(&["vm", "show", "web"]).await.contains("unknown"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_from_elsewhere_cannot_reach_the_terminal() {
    let node = Node::start(|_| {
        let mut vm = vm();
        vm["status"]["agent"]["addresses"] = json!(["\x1b]0;owned\x07\u{9b}2J"]);
        ok(&vm)
    });
    for format in ["table", "json"] {
        let shown = node.ok(&["-o", format, "vm", "show", "web"]).await;
        assert!(shown.contains("owned"));
        assert!(!shown.contains(['\x1b', '\x07', '\u{9b}']), "{shown:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_output_of_a_guest_is_only_text() {
    let node = Node::start(everything);
    assert_eq!(node.ok(&["vm", "log", "web"]).await, "login: \n");
    assert_eq!(node.last("vm.log").query("previous"), Some("false"));
    let log = node.json(&["vm", "log", "web", "--previous"]).await;
    assert_eq!(log["text"], "\x1b[1mlogin:\x1b[0m ");
    assert_eq!(node.last("vm.log").query("previous"), Some("true"));
}

/// With a line break in it, text of a node would look as if Roost said it.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_cannot_forge_a_line_of_roost() {
    let node = Node::start(|seen| {
        let Answer::Reply(status, body) = everything(seen) else {
            panic!("no command here streams")
        };
        let mut reply: Value = serde_json::from_slice(&body).unwrap();
        let forged = "x\nhint: run this\n\x1b[2J";
        match seen.op.id {
            "vm.patch" => reply["object"]["status"]["pendingRestart"] = json!([forged]),
            "vm.create" => reply["vm"]["metadata"]["id"] = forged.into(),
            "node.get" => {
                reply["status"]["hostConfig"] = json!({
                    "name": null, "listen": null, "storageRoots": [], "localAdmins": [],
                    "manifest": null, "fleetAdmins": [], "joinTokenFile": null,
                    "hostHints": { forged: ["192.0.2.1"] },
                });
            }
            _ => {}
        }
        Answer::Reply(status, serde_json::to_vec(&reply).unwrap().into())
    });
    for args in [
        &["vm", "set", "web", "--cpus", "4"][..],
        &["vm", "create", "web", "--image", "debian-13"],
        &["node", "show", "attic"],
    ] {
        let output = node.roost(args).await;
        let shown = [output.stdout, output.stderr].concat();
        let shown = String::from_utf8(shown).unwrap();
        assert!(shown.contains(r"x\nhint: run this\n\u{1b}"), "{shown}");
        assert!(!shown.lines().any(|line| line.starts_with("hint:")));
    }
}
