//! Native UEFI guests on Linux, using the same pause probe as the Apple guests.
//! fixtures: roost-guest-image
#![allow(clippy::unwrap_used)]

mod common;

use std::{
    env::consts::ARCH,
    fs,
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use common::{
    agent, fails, inside, leaves_nothing, ok, read, settled, spec_file, start, try_inside,
};
use roost_api::{DesiredPower, List, Node, StopReason, Vm};
use roost_checks::lifecycle;
use roost_e2e::{Console, Instance, Target, assert_vm_identity, fixture};
use roost_spec::VmPhase;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

async fn boot(node: &Instance) -> Vm {
    boot_with(node, json!({ "protected": false })).await
}

async fn boot_with(node: &Instance, lifetime: Value) -> Vm {
    import(node).await;
    create(node, &lifetime).await;
    is_up(node).await
}

async fn import(node: &Instance) {
    let nodes: List<Node> = read(node, &["node", "list"]).await;
    let host = &nodes.items[0].status;
    assert_eq!(host.arch.as_str(), ARCH);
    assert!(host.offers.iter().any(|offer| {
        offer.backend.as_str() == "qemu"
            && offer.arch == host.arch
            && offer.accelerator.as_deref() == Some("kvm")
    }));
    let image = fixture("roost-guest-image").canonicalize().unwrap();
    let import = ["image", "import", "guest", image.to_str().unwrap()];
    ok(
        node,
        &[&import[..], &["--format", "qcow2", "--arch", ARCH]].concat(),
    )
    .await;
}

fn guest(lifetime: &Value) -> Value {
    let mut spec = json!({
        "arch": ARCH, "cpu": {"vcpus": 2}, "memory": {"mib": 1024},
        "firmware": {"kind": "uefi"}, "runStrategy": "always",
        "disks": {"root": {"source": {"image": "guest"}, "size": 6, "bootOrder": 1}},
        "nics": {}, "agent": {"install": "off"}
    });
    spec.as_object_mut()
        .unwrap()
        .extend(lifetime.as_object().unwrap().clone());
    spec
}

async fn create(node: &Instance, lifetime: &Value) {
    let file = spec_file(node, "guest", &guest(lifetime));
    ok(node, &["vm", "create", "web", "--file", &file]).await;
}

async fn is_up(node: &Instance) -> Vm {
    let vm = agent(node, "web").await;
    assert_eq!(vm.status.abi.as_ref().unwrap().backend, "qemu");
    assert_eq!(inside(node, "web", "uname -m").await.trim(), ARCH);
    vm
}

/// The node has deleted its only VM by itself within so many seconds.
async fn is_gone(node: &Instance, within: u64) {
    let since = Instant::now();
    loop {
        let all: List<Vm> = read(node, &["vm", "list"]).await;
        if all.items.is_empty() {
            return;
        }
        assert!(since.elapsed() < Duration::from_secs(within), "{all:?}");
        sleep(Duration::from_secs(1)).await;
    }
}

// The NixOS login prompt owns this port. Give it to a one-shot reader for this boot only.
const PROBE: &str = r#"
set -eu
test -d /sys/firmware/efi
test "$(cat /sys/devices/system/cpu/online)" = 0-1
read -r tty </sys/class/tty/console/active
test -c "/dev/$tty"
systemctl stop "serial-getty@$tty.service"
cat >/run/probe <<'EOF'
set -eu
exec <"$1" >"$1"
stty sane -echo
boot=$(cat /proc/sys/kernel/random/boot_id)
echo "$boot" >/root/original
sync
echo BEFORE-$boot
read -r request
test "$request" = verify
test "$(cat /root/original)" = "$boot"
echo QUEUED-$boot
EOF
systemd-run --quiet --setenv=PATH="$PATH" "$(command -v bash)" /run/probe "/dev/$tty"
"#;

#[tokio::test]
#[ignore = "e2e; shows lifecycle.pause lifecycle.readopt console.serial boot.uefi vm.pause vm.resume vm.restart on kvm-x86_64 kvm-arm64"]
async fn paused_guest_outlives_the_daemon_and_restarts() {
    let mut node = start(Target::Qemu).await;
    let first = boot(&node).await;
    let id = first.metadata.id.parse().unwrap();
    let original = node.boot_id(&id).await.unwrap();
    assert_eq!(original.len(), 36);
    node.wait_console(&id, "login:").await.unwrap();
    inside(&node, "web", PROBE).await;
    node.wait_console(&id, &format!("BEFORE-{original}"))
        .await
        .unwrap();

    let same_run = |vm: Vm| {
        assert_vm_identity(&first, &vm);
        assert_eq!(vm.status.abi, first.status.abi);
        assert_eq!(vm.status.incarnation, first.status.incarnation);
        assert_eq!(vm.status.desired_power, DesiredPower::Running);
    };
    ok(&node, &["vm", "pause", "web"]).await;
    same_run(settled(&node, "web", VmPhase::Paused).await);
    node.kill_daemon().await.unwrap();
    node.start_daemon().await.unwrap();
    same_run(settled(&node, "web", VmPhase::Paused).await);
    Console::replay(node.roost_command(), "web", 4096).queued_input(&original, "verify", || {
        let output = node
            .roost_command()
            .args(["vm", "resume", "web"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    });
    same_run(settled(&node, "web", VmPhase::Running).await);
    agent(&node, "web").await;
    assert_eq!(node.boot_id(&id).await.unwrap(), original);

    ok(&node, &["vm", "restart", "web"]).await;
    let second = agent(&node, "web").await;
    assert_vm_identity(&first, &second);
    let run = |vm: &Vm| {
        (
            vm.status.incarnation.unwrap(),
            vm.status.abi.clone().unwrap(),
        )
    };
    lifecycle::restarted(run(&first), run(&second)).unwrap();
    let current = node.boot_id(&id).await.unwrap();
    assert_eq!(current.len(), 36);
    assert_ne!(current, original);
    let saved = inside(&node, "web", "test ! -e /run/probe && cat /root/original").await;
    assert_eq!(saved.trim(), original);
    ok(&node, &["vm", "delete", "web", "--force"]).await;
    leaves_nothing(node).await;
}

/// Takes about eight minutes, because no VM is stopped as idle in less than five.
#[tokio::test]
#[ignore = "e2e; shows vm.idle on kvm-x86_64 kvm-arm64"]
async fn a_vm_that_nobody_uses_shuts_down_and_goes() {
    let node = start(Target::Qemu).await;
    let timers = json!({ "idleTimeoutSeconds": 300, "keepStoppedSeconds": 60 });
    let run = boot_with(&node, timers).await.status.incarnation;
    // It also counts as use until the command has ended.
    let used = Instant::now();
    inside(&node, "web", "sleep 20").await;
    let show = async || -> Vm { read(&node, &["vm", "show", "web"]).await };
    let stopped = loop {
        let now = show().await;
        if now.status.phase == VmPhase::Stopped && now.status.delete_at.is_some() {
            break now.status;
        }
        // It has none while it is down, and never another one.
        assert!(now.status.incarnation.is_none() || now.status.incarnation == run);
        assert!(used.elapsed() < Duration::from_secs(480), "{now:?}");
        sleep(Duration::from_secs(1)).await;
    };
    assert!(used.elapsed() >= Duration::from_secs(320));
    assert_eq!(stopped.desired_power, DesiredPower::Stopped);
    assert_eq!(stopped.last_stop.unwrap().reason, StopReason::Idle);
    let down = Instant::now();
    is_gone(&node, 90).await;
    assert!(down.elapsed() >= Duration::from_secs(50));
    leaves_nothing(node).await;
}

/// Only a real VMM tells whether its guest shut down by itself.
#[tokio::test]
#[ignore = "e2e; shows vm.idle on kvm-x86_64 kvm-arm64"]
async fn a_stopped_vm_goes_at_once_only_if_somebody_wanted_its_end() {
    let node = start(Target::Qemu).await;
    import(&node).await;
    let show = async || -> Vm { read(&node, &["vm", "show", "web"]).await };
    let lifetime = json!({
        "runStrategy": "manual",
        "idleTimeoutSeconds": 3600,
        "keepStoppedSeconds": 0,
    });
    for end in ["poweroff", "stop"] {
        create(&node, &lifetime).await;
        ok(&node, &["vm", "start", "web"]).await;
        is_up(&node).await;
        match end {
            // The connection may end before the command does.
            "poweroff" => drop(try_inside(&node, "web", "systemctl poweroff").await),
            _ => drop(ok(&node, &["vm", "stop", "web"]).await),
        }
        is_gone(&node, 120).await;
    }

    create(&node, &lifetime).await;
    ok(&node, &["vm", "start", "web"]).await;
    let vm = is_up(&node).await;
    let unit = format!("roost-{}-vm@{}.service", node.name(), vm.metadata.id);
    let kill = ["--user", "kill", "--kill-whom=main", "--signal=KILL", &unit];
    let killed = Command::new("systemctl").args(kill).status().unwrap();
    assert!(killed.success());
    // Longer than it takes the node to delete one.
    sleep(Duration::from_secs(30)).await;
    let killed = show().await.status;
    assert_eq!(killed.last_stop.unwrap().reason, StopReason::Crashed);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let left = Duration::from_millis(killed.delete_at.unwrap().0) - now;
    let week = Duration::from_secs(604_800);
    assert!(left.abs_diff(week) < Duration::from_secs(120), "{left:?}");
    ok(&node, &["vm", "delete", "web", "--force"]).await;
    leaves_nothing(node).await;
}

/// Takes about seven minutes. The VMs wait at the same time, because none is stopped as idle in less
/// than five.
#[tokio::test]
#[ignore = "e2e; shows vm.idle vm.exec vm.ssh vm.cp vm.connect on kvm-x86_64 kvm-arm64"]
async fn a_vm_that_nobody_used_comes_back_for_whoever_needs_its_guest() {
    const VMS: [&str; 4] = ["ssh", "exec", "cp", "connect"];
    let node = start(Target::Qemu).await;
    import(&node).await;
    let key = node.state_dir().join("key");
    let key = key.to_str().unwrap();
    let mut keygen = Command::new("ssh-keygen");
    keygen.args(["-q", "-t", "ed25519", "-N", "", "-f", key]);
    assert!(keygen.status().unwrap().success());
    let public = format!("{key}.pub");
    // Kept for long enough that none goes before its turn.
    let mut spec = guest(&json!({ "idleTimeoutSeconds": 300, "keepStoppedSeconds": 3600 }));
    spec["cpu"]["vcpus"] = 1.into();
    let file = spec_file(&node, "guest", &spec);
    let mut runs = Vec::new();
    for vm in VMS {
        let create = ["vm", "create", vm, "--file", &file, "--ssh-key", &public];
        ok(&node, &create).await;
        runs.push(agent(&node, vm).await.status.incarnation);
        inside(&node, vm, &format!("echo {vm} >/var/tmp/marker; sync")).await;
    }
    // Only the first one is sure to have its turn before the stop is over. It goes with that stop unless
    // the node hears that somebody wants it.
    ok(&node, &["vm", "set", "ssh", "--keep-stopped", "0"]).await;
    let cat = ["cat", "/var/tmp/marker"];
    let identity = format!("--ssh-arg=-i{key}");
    // Whatever HOME says, ssh would read the configuration of whoever runs this test.
    let options = [&*identity, "--ssh-arg=-Fnone", "--ssh-arg=-oBatchMode=yes"];
    let ssh = [&["vm", "ssh", "ssh"], &options[..], &["--"], &cat[..]].concat();
    // Whether the key is right shows here. Afterwards there is one try as well, and the guest has to have
    // its keys by then.
    assert_eq!(ok(&node, &ssh).await, "ssh\n");
    let used = Instant::now();

    // Each command has to wait for the end of the idle stop, or finds it only just over.
    let begins_to_stop = async |vm: &str| {
        loop {
            let now: Vm = read(&node, &["vm", "show", vm]).await;
            let lock = now.status.lock.as_ref();
            let last = now.status.last_stop.as_ref();
            if lock.is_some_and(|lock| lock.reason == "idle")
                || last.is_some_and(|stop| stop.reason == StopReason::Idle)
            {
                break;
            }
            assert!(used.elapsed() < Duration::from_secs(480), "{now:?}");
            sleep(Duration::from_millis(200)).await;
        }
    };
    let comes_back = async |vm: &str, args: &[&str]| {
        begins_to_stop(vm).await;
        let output = node.roost(args).await.unwrap();
        let said = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{args:?}: {said}");
        let starting = format!("roost: {vm} was stopped, because nobody used it; starting it\n");
        assert!(said.contains(&starting), "{args:?}: {said}");
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(comes_back("ssh", &ssh).await, "ssh\n");
    ok(&node, &["vm", "set", "ssh", "--keep-stopped", "1h"]).await;
    let exec = [&["vm", "exec", "exec", "--no-stdin", "--"], &cat[..]].concat();
    assert_eq!(comes_back("exec", &exec).await, "exec\n");
    let copy = node.state_dir().join("marker");
    let cp = ["vm", "cp", "cp:/var/tmp/marker", copy.to_str().unwrap()];
    assert_eq!(comes_back("cp", &cp).await, "");
    assert_eq!(fs::read_to_string(&copy).unwrap(), "cp\n");
    let connect = ["vm", "connect", "connect", "22", "--stdio"];
    let banner = comes_back("connect", &connect).await;
    assert!(banner.starts_with("SSH-2.0-"), "{banner}");

    for (vm, before) in VMS.into_iter().zip(runs) {
        let now = agent(&node, vm).await.status.incarnation;
        assert!(now.is_some() && now != before, "{vm}");
        // Nobody brings back what somebody has stopped.
        ok(&node, &["vm", "stop", vm]).await;
        let exec = [&["vm", "exec", vm, "--no-stdin", "--"], &cat[..]].concat();
        fails(&node, &exec, 1).await;
        settled(&node, vm, VmPhase::Stopped).await;
        ok(&node, &["vm", "delete", vm]).await;
    }
    leaves_nothing(node).await;
}
