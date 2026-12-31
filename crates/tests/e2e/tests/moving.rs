//! A stopped VM crosses a fleet and comes back.
//! fixtures: debian-cloud-image
#![allow(clippy::unwrap_used)]

mod common;

use std::time::Duration;

use roost_api::{AuditRecord, List, MoveReply, PeerKind, Vm};
use roost_auth::Principal;
use roost_client::{ContextStore, Destination};
use roost_e2e::{Instance, Lab, Target, fixture};
use roost_spec::VmPhase;
use serde_json::json;
use tokio::time::{Instant, sleep};

use common::{fails, inside, ok, read, settled, spec_file};

const MOVE: [&str; 5] = ["vm", "move", "web", "--to", "attic"];
const CHECK: [&str; 6] = ["vm", "move", "web", "--to", "attic", "--dry-run"];

async fn fleet(target: Target) -> (Instance, Instance, Vm) {
    let home = target.node("home").await.unwrap();
    let attic = target.node("attic").await.unwrap();
    let vm: Vm = if target.is_fake() {
        let spec = json!({
            "memory": { "mib": 256 },
            "disks": { "data": { "source": "blank", "size": 1 } },
            "nics": { "lan": {} },
            "persistent": true,
            "protected": false,
        });
        let path = spec_file(&home, "web", &spec);
        read(&home, &["vm", "create", "web", "--file", &path]).await
    } else {
        let file = fixture("debian-cloud-image");
        let import = [
            "image",
            "import",
            "debian",
            file.to_str().unwrap(),
            "--format",
            "qcow2",
        ];
        ok(&home, &import).await;
        let create = [
            "vm",
            "create",
            "web",
            "--image",
            "debian",
            "--memory",
            "1G",
            "--persistent",
            "--protected",
            "off",
        ];
        read(&home, &create).await
    };
    let lab = Lab::pair(&home, &attic).await.unwrap();
    let handle = lab.vm(vm.metadata.id.parse().unwrap());
    assert_eq!(handle.show().await.unwrap().status.node, vm.status.node);
    (home, attic, vm)
}

async fn at(home: &Instance, original: &Vm, node: &str) {
    let web = settled(home, "web", VmPhase::Stopped).await;
    assert_eq!(web.status.node.name.as_str(), node);
    roost_e2e::assert_vm_identity(original, &web);
    let list: List<Vm> = read(home, &["vm", "list"]).await;
    assert!(list.unreachable.is_empty(), "{list:?}");
    assert_eq!(list.items.len(), 1, "{list:?}");
    assert_eq!(list.items[0].status.node, web.status.node);
}

async fn back(home: &Instance, original: &Vm) {
    let id = &original.metadata.id;
    let reply: MoveReply = read(home, &["vm", "move", id, "--to", "home"]).await;
    assert_eq!(reply.vm.to_string(), *id);
    assert!(reply.complete && reply.blockers.is_empty(), "{reply:?}");
    assert_eq!(reply.to, original.status.node.id);
    at(home, original, "home").await;
}

#[tokio::test]
#[ignore = "e2e; shows vm.move vm.move.preflight vm.compatibility on fake-arm64>fake-arm64; refuses vm.move on fake-arm64>fake-arm64"]
async fn portable_moves_check_the_signed_transition_and_return_the_same_vm() {
    let home = Target::FakeArm64.node("home").await.unwrap();
    let attic = Target::FakeArm64.node("attic").await.unwrap();
    let image = home.state_dir().join("base.raw");
    std::fs::write(&image, [0x75; 4096]).unwrap();
    let import = [
        "image",
        "import",
        "base",
        image.to_str().unwrap(),
        "--format",
        "raw",
        "--arch",
        "aarch64",
    ];
    ok(&home, &import).await;
    let spec = json!({
        "memory": { "mib": 256 },
        "disks": { "root": { "source": { "image": "base" }, "size": 1 } },
        "persistent": true,
        "protected": false,
    });
    let path = spec_file(&home, "web", &spec);
    let web: Vm = read(&home, &["vm", "create", "web", "--file", &path]).await;
    home.add_node(&attic).await.unwrap();
    ok(&home, &["vm", "stop", "web", "--force"]).await;
    at(&home, &web, "home").await;
    let node: roost_api::Node = read(&home, &["node", "show", "attic"]).await;
    assert_eq!(node.status.arch, roost_types::Arch::Aarch64);
    let report: serde_json::Value = read(&home, &["vm", "compatibility", "web"]).await;
    assert!(
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|result| result["action"] == "move"
                && result["state"] == "ready"
                && result["requiresEfiReset"] == false),
        "{report}"
    );
    for (from, to) in [("home", "attic"), ("attic", "home")] {
        let args = ["vm", "move", "web", "--to", to, "--backend", "fake"];
        let check = [&args[..], &["--dry-run"]].concat();
        let plan: MoveReply = read(&home, &check).await;
        assert!(!plan.complete && plan.blockers.is_empty() && !plan.unavailable);
        at(&home, &web, from).await;
        fails(&home, &args, 2).await;
        at(&home, &web, from).await;
        let confirmed = [&args[..], &["--reset-efi"]].concat();
        let moved: MoveReply = read(&home, &confirmed).await;
        assert!(moved.complete);
        at(&home, &web, to).await;
        let retry: MoveReply = read(&home, &confirmed).await;
        assert_eq!(moved, retry);
        ok(&home, &["vm", "start", "web"]).await;
        ok(&home, &["vm", "stop", "web", "--force"]).await;
    }
}

#[tokio::test]
#[ignore = "e2e; shows vm.move.preflight on fake-arm64>fake-arm64; refuses vm.move vm.move.preflight on fake-arm64>fake-arm64"]
async fn only_an_exact_move_accepts_a_nested_guest() {
    let home = Target::FakeArm64.node("home").await.unwrap();
    let attic = Target::FakeArm64.node("attic").await.unwrap();
    let spec = json!({
        "cpu": { "nested": true },
        "memory": { "mib": 256 },
        "disks": { "root": { "source": "blank", "size": 1 } },
        "persistent": true,
        "protected": false,
    });
    let path = spec_file(&home, "web", &spec);
    let web: Vm = read(&home, &["vm", "create", "web", "--file", &path]).await;
    home.add_node(&attic).await.unwrap();
    ok(&home, &["vm", "stop", "web", "--force"]).await;
    let plan: MoveReply = read(&home, &CHECK).await;
    assert!(plan.blockers.is_empty() && !plan.unavailable, "{plan:?}");

    let reset = [&MOVE[..], &["--backend", "fake"]].concat();
    let check = [&["-o", "json"][..], &reset, &["--dry-run"]].concat();
    let output = home.roost(&check).await.unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let plan: MoveReply = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(plan.blockers.len(), 1, "{plan:?}");
    assert!(plan.blockers[0].contains("cpu.nested"), "{plan:?}");
    fails(&home, &[&reset[..], &["--reset-efi"]].concat(), 1).await;
    at(&home, &web, "home").await;
}

#[tokio::test]
#[ignore = "e2e; shows vm.move vm.move.preflight on fake-x86_64>fake-x86_64; refuses vm.move.preflight on fake-x86_64>fake-x86_64"]
async fn a_stopped_vm_can_move_twice_and_return_without_a_second_copy() {
    let (home, attic, web) = fleet(Target::Fake).await;
    let blocked = home
        .roost(&[&["-o", "json"][..], &CHECK].concat())
        .await
        .unwrap();
    assert_eq!(blocked.status.code(), Some(1), "{blocked:?}");
    let blocked: MoveReply = serde_json::from_slice(&blocked.stdout).unwrap();
    assert!(
        !blocked.complete && !blocked.blockers.is_empty(),
        "{blocked:?}"
    );
    ok(&home, &["vm", "stop", "web", "--force"]).await;
    let plan: MoveReply = read(&home, &CHECK).await;
    assert!(!plan.complete && plan.blockers.is_empty(), "{plan:?}");
    assert_eq!(plan.from, web.status.node.id);
    assert_ne!(plan.from, plan.to);
    at(&home, &web, "home").await;

    // Root of another node has no rights over the VM on this one.
    fails(&attic, &CHECK, 3).await;
    let moved: MoveReply = read(&home, &MOVE).await;
    assert_eq!(
        moved,
        MoveReply {
            complete: true,
            ..plan
        }
    );
    let again: MoveReply = read(&home, &MOVE).await;
    assert!(again.complete && again.blockers.is_empty(), "{again:?}");
    assert_eq!(again.vm, moved.vm);
    at(&home, &web, "attic").await;
    ok(&home, &["vm", "start", "web"]).await;
    ok(&home, &["vm", "stop", "web", "--force"]).await;
    back(&home, &web).await;
    ok(&home, &["vm", "delete", "web"]).await;
}

#[tokio::test]
#[ignore = "e2e; shows vm.move vm.move.preflight on fake-x86_64>fake-x86_64"]
async fn a_saved_context_moves_only_the_selected_stopped_vm() -> anyhow::Result<()> {
    let (home, _attic, web) = fleet(Target::Fake).await;
    let laptop = home.invite_client("alice", "admin").await?;
    let store = ContextStore::new(laptop.home().join(".config/roost"));
    let Some(Destination::Fleet(current)) = store.current()? else {
        anyhow::bail!("the laptop has no selected fleet");
    };
    let lab = Lab::context(&store, current).await?;
    let from = lab.node("home").await?.status.id;
    let to = lab.node("attic").await?.status.id;
    let vm = lab.vm(web.metadata.id.parse()?);
    assert!(vm.preflight(from, to).await.is_err());
    ok(&home, &["vm", "stop", "web", "--force"]).await;
    assert!(vm.preflight(from, from).await.is_err());
    assert!(vm.preflight(to, from).await.is_err());
    vm.stopped_round_trip(from, to).await?;
    at(&home, &web, "home").await;
    ok(&home, &["vm", "delete", "web"]).await;
    Ok(())
}

async fn crash(node: &mut Instance, point: &str) {
    node.stop_daemon().await.unwrap();
    node.set_failpoints(&format!("move.{point}=abort"));
    node.start_daemon().await.unwrap();
}

async fn still_locked(home: &Instance, id: &str) {
    let web: Vm = read(home, &["vm", "show", id]).await;
    assert_eq!(web.status.phase, VmPhase::Stopped);
    let operation = web.status.lock.unwrap().operation.to_string();
    for args in [
        &["vm", "start", id][..],
        &["vm", "unlock", id],
        &["vm", "set", id, "--label", "probe=yes"],
    ] {
        let reason = fails(home, args, 1).await;
        assert!(reason.contains(&operation), "{args:?}: {reason}");
    }
}

async fn resume(home: &Instance, to: &str, cancel: bool) {
    let mut args = vec!["vm", "move", "web", "--to", to];
    if cancel {
        args.push("--cancel");
    }
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        // A successful reconnect still has to finish copying the guest's disks.
        let timeout = format!("{}s", (deadline - Instant::now()).as_secs().max(1));
        let output = home
            .roost(&[&["-o", "json", "--timeout", &timeout][..], &args].concat())
            .await
            .unwrap();
        if output.status.success() {
            let reply: MoveReply = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(reply.complete, !cancel, "{reply:?}");
            assert!(reply.blockers.is_empty(), "{reply:?}");
            break;
        }
        assert!(Instant::now() < deadline, "{args:?}: {output:?}");
        sleep(Duration::from_millis(500)).await;
    }
}

#[tokio::test]
#[ignore = "e2e; shows vm.move vm.move.preflight vm.move.cancel on fake-x86_64>fake-x86_64; refuses vm.move.cancel vm.start vm.unlock vm.set on fake-x86_64>fake-x86_64"]
async fn a_move_survives_either_daemon_and_can_only_be_cancelled_before_surrender() {
    for (point, source, cancel) in [
        ("after_block", true, true),
        ("after_reserve", false, false),
        ("after_verified", false, true),
        ("after_verified", false, false),
        ("after_surrender", true, false),
        ("after_activate", false, false),
    ] {
        let (mut home, mut attic, web) = fleet(Target::Fake).await;
        ok(&home, &["vm", "stop", "web", "--force"]).await;
        let plan: MoveReply = read(&home, &CHECK).await;
        crash(if source { &mut home } else { &mut attic }, point).await;
        let args = [&["--timeout", "20s"][..], &MOVE].concat();
        let output = home.roost(&args).await.unwrap();
        let dead = if source { &mut home } else { &mut attic };
        let revived = dead.revive().await;
        assert!(revived.is_ok(), "{point}: {revived:?} {output:?}");
        if matches!(point, "after_block" | "after_verified") {
            still_locked(&home, &web.metadata.id).await;
        }
        if point == "after_verified" && !cancel {
            // Receiving another copy would trip the same failpoint again.
            crash(&mut attic, point).await;
        }
        if point == "after_block" {
            attic.stop_daemon().await.unwrap();
            ok(&home, &["node", "remove", "attic"]).await;
            resume(&home, &plan.to.to_string(), cancel).await;
        } else {
            resume(&home, "attic", cancel).await;
        }
        if matches!(point, "after_surrender" | "after_activate") {
            let args = [&MOVE[..], &["--cancel"]].concat();
            let reason = fails(&home, &args, 1).await;
            assert!(
                reason.contains("already on that node")
                    || reason.contains("no move left to cancel"),
                "{point}: {reason}"
            );
        }
        at(&home, &web, if cancel { "home" } else { "attic" }).await;
        if point == "after_activate" {
            // Only the original node knows when it has recovered the missing receipt.
            resume(&home, "home", false).await;
            at(&home, &web, "home").await;
        }
        ok(&home, &["vm", "start", "web"]).await;
        ok(&home, &["vm", "delete", "web", "--force"]).await;
    }
}

#[tokio::test]
#[ignore = "e2e; shows vm.move on kvm-x86_64>kvm-x86_64"]
async fn guest_debian_keeps_its_data_and_identity_on_both_trips() {
    let (home, mut attic, web) = fleet(Target::Qemu).await;
    // A new set of UEFI variables could boot the same disk and report the same UUID.
    let variable = "/sys/firmware/efi/efivars/RoostMoveTest-a109e13a-7c7c-42ac-b128-c488179a9eb4";
    let write = format!(
        r"set -e
        printf '\x07\x00\x00\x00roost' > {variable}
        head -c 20000000 /dev/urandom > /root/data
        sha256sum /root/data {variable} > /root/sum
        sync"
    );
    inside(&home, "web", &write).await;
    let check = "set -e; sha256sum --quiet --check /root/sum; cat /etc/machine-id /sys/class/dmi/id/product_uuid";
    let identity = inside(&home, "web", check).await;
    ok(&home, &["vm", "stop", "web"]).await;
    crash(&mut attic, "after_piece").await;
    let interrupted = home
        .roost(&[&["--timeout", "45s"][..], &MOVE].concat())
        .await
        .unwrap();
    assert!(!interrupted.status.success());
    attic.revive().await.unwrap();
    still_locked(&home, &web.metadata.id).await;
    resume(&home, "attic", false).await;
    at(&home, &web, "attic").await;
    ok(&home, &["vm", "start", "web"]).await;
    assert_eq!(inside(&home, "web", check).await, identity);
    inside(&home, "web", "echo attic > /root/where; sync").await;
    ok(&home, &["vm", "stop", "web"]).await;
    back(&home, &web).await;
    ok(&home, &["vm", "start", "web"]).await;
    assert_eq!(inside(&home, "web", check).await, identity);
    assert_eq!(inside(&home, "web", "cat /root/where").await, "attic\n");
    ok(&home, &["vm", "delete", "web", "--force"]).await;
}

async fn pause_at_block(home: &mut Instance) {
    ok(home, &["vm", "stop", "web", "--force"]).await;
    home.stop_daemon().await.unwrap();
    home.set_failpoints("move.after_block=pause");
    home.start_daemon().await.unwrap();
}

async fn wait_for_block(home: &Instance) {
    let paused = home.state_dir().join("failpoints/move.after_block");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !paused.exists() {
        assert!(Instant::now() < deadline, "the host never blocked the VM");
        sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
#[ignore = "e2e; shows vm.move on fake-x86_64>fake-x86_64"]
async fn cancellation_stops_an_active_transfer_before_releasing_the_source() {
    let (mut home, _attic, web) = fleet(Target::Fake).await;
    pause_at_block(&mut home).await;
    let cancel = async {
        wait_for_block(&home).await;
        still_locked(&home, &web.metadata.id).await;
        let args = [&MOVE[..], &["--cancel"]].concat();
        let reply: MoveReply = read(&home, &args).await;
        assert!(!reply.complete && reply.blockers.is_empty());
    };
    let (output, ()) = tokio::join!(home.roost(&MOVE), cancel);
    assert!(!output.unwrap().status.success());
    at(&home, &web, "home").await;
    ok(&home, &["vm", "start", "web"]).await;
    ok(&home, &["vm", "delete", "web", "--force"]).await;
}

#[tokio::test]
#[ignore = "e2e; shows vm.move vm.move.preflight on kvm-x86_64>kvm-x86_64"]
async fn guest_laptop_moves_a_vm_and_finds_it_on_its_new_node() {
    let (home, _attic, web) = fleet(Target::Qemu).await;
    let laptop = home.invite_client("alice", "admin").await.unwrap();
    let marker = "cat /etc/machine-id";
    let identity = inside(&home, "web", marker).await;
    for args in [&["vm", "stop", "web"][..], &CHECK, &MOVE] {
        let output = laptop.roost(args).await.unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
    }
    at(&home, &web, "attic").await;
    let output = laptop.roost(&["vm", "start", "web"]).await.unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(inside(&home, "web", marker).await, identity);
    ok(&home, &["vm", "delete", "web", "--force"]).await;
}

#[tokio::test]
#[ignore = "e2e; shows audit audit.list vm.move.preflight on fake-x86_64>fake-x86_64"]
async fn both_nodes_audit_the_same_authorized_move_request() {
    let (home, attic, web) = fleet(Target::Fake).await;
    ok(&home, &["vm", "stop", "web", "--force"]).await;
    let laptop = home.invite_client("alice", "admin").await.unwrap();
    let args = [&["-o", "json", "--via", "home"][..], &CHECK].concat();
    let output = laptop.roost(&args).await.unwrap();
    assert!(output.status.success(), "{output:?}");
    let reply: MoveReply = serde_json::from_slice(&output.stdout).unwrap();
    assert!(reply.blockers.is_empty(), "{reply:?}");
    let mut proofs = Vec::new();
    for (node, id) in [(&home, reply.from), (&attic, reply.to)] {
        let page: List<AuditRecord> = read(node, &["audit", "--local"]).await;
        let record = page
            .items
            .iter()
            .find(|r| r.op == "vm.move" && r.is_allowed())
            .unwrap();
        assert_eq!(record.node, id);
        assert_eq!(record.peer, PeerKind::Fleet);
        assert_eq!(record.target, format!("/vms/{}", web.metadata.id));
        assert!(
            matches!(&record.principal, Some(Principal::User { user, .. }) if user.as_str() == "alice")
        );
        proofs.push(record.proof.unwrap());
    }
    assert_eq!(proofs[0], proofs[1]);
    ok(&home, &["vm", "delete", "web"]).await;
}

#[tokio::test]
#[ignore = "e2e; refuses vm.move on fake-x86_64>fake-x86_64"]
async fn revoking_move_rights_interrupts_a_blocked_copy_before_surrender() {
    let (mut home, _attic, web) = fleet(Target::Fake).await;
    pause_at_block(&mut home).await;
    let laptop = home.invite_client("alice", "admin").await.unwrap();
    let revoke = async {
        wait_for_block(&home).await;
        ok(
            &home,
            &["access", "acl", "set", "alice", "--role", "viewer"],
        )
        .await;
    };
    // The source must notice the change even when no bytes are flowing.
    let moving = async { tokio::join!(laptop.roost(&MOVE), revoke) };
    let (output, ()) = tokio::time::timeout(Duration::from_secs(45), moving)
        .await
        .unwrap();
    let output = output.unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let why = String::from_utf8_lossy(&output.stderr);
    assert!(why.contains("permissions changed during transfer"), "{why}");
    still_locked(&home, &web.metadata.id).await;
    for node in ["home", "attic"] {
        let args = [&["--via", node][..], &MOVE].concat();
        let denied = laptop.roost(&args).await.unwrap();
        assert_eq!(denied.status.code(), Some(3), "{node}: {denied:?}");
    }
    resume(&home, "attic", true).await;
    at(&home, &web, "home").await;
    ok(&home, &["vm", "delete", "web"]).await;
}
