//! Native UEFI guests on Linux, using the same pause probe as the Apple guests.
//! fixtures: roost-guest-image
#![allow(clippy::unwrap_used)]

mod common;

use std::env::consts::ARCH;

use common::{agent, inside, leaves_nothing, ok, read, settled, spec_file, start};
use roost_api::{DesiredPower, List, Node, Vm};
use roost_checks::lifecycle;
use roost_e2e::{Console, Instance, Target, assert_vm_identity, fixture};
use roost_spec::VmPhase;
use serde_json::json;

async fn boot(node: &Instance) -> Vm {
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
    let spec = json!({
        "arch": ARCH, "cpu": {"vcpus": 2}, "memory": {"mib": 1024},
        "firmware": {"kind": "uefi"}, "runStrategy": "always", "protected": false,
        "disks": {"root": {"source": {"image": "guest"}, "size": 6, "bootOrder": 1}},
        "nics": {}, "agent": {"install": "off"}
    });
    let file = spec_file(node, "guest", &spec);
    ok(node, &["vm", "create", "web", "--file", &file]).await;
    let vm = agent(node, "web").await;
    assert_eq!(vm.status.abi.as_ref().unwrap().backend, "qemu");
    assert_eq!(inside(node, "web", "uname -m").await.trim(), ARCH);
    vm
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
