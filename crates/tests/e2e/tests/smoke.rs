//! The life of a VM, through the real programs.
//! fixtures: none
#![allow(clippy::unwrap_used)]

mod common;

use roost_api::{DesiredPower, List, StopReason, Vm};
use roost_spec::VmPhase;
use serde_json::json;

use common::{fails, fake, leaves_nothing, ok, read, settled, spec_file};

#[tokio::test]
#[ignore = "e2e; shows vm.create vm.list vm.start vm.stop vm.show vm.set vm.delete on fake-x86_64; refuses vm.show on fake-x86_64"]
async fn a_vm_is_created_stopped_started_and_deleted() {
    let node = fake().await;
    assert!(ok(&node, &["vm", "list"]).await.starts_with("NAME"));

    let vm: Vm = read(
        &node,
        &["vm", "create", "web", "--cpus", "1", "--memory", "512M"],
    )
    .await;
    assert_eq!(vm.metadata.name.as_str(), "web");
    assert_eq!(vm.spec.cpu.vcpus, Some(1));
    assert_eq!(vm.spec.memory.mib.map(|mib| mib.0), Some(512));
    assert_eq!(vm.status.phase, VmPhase::Running);
    assert_eq!(vm.status.node.name.as_str(), "attic");
    assert!(vm.status.lock.is_none());
    let first = vm.status.incarnation.unwrap();

    let list: List<Vm> = read(&node, &["vm", "list"]).await;
    assert_eq!(list.items.len(), 1);
    assert_eq!(list.items[0].metadata.id, vm.metadata.id);

    let stopped: Vm = read(&node, &["vm", "stop", "web"]).await;
    assert_eq!(stopped.status.phase, VmPhase::Stopped);
    assert_eq!(stopped.status.desired_power, DesiredPower::Stopped);
    let stop = stopped.status.last_stop.unwrap();
    assert_eq!(
        (stop.reason, stop.incarnation),
        (StopReason::Requested, first)
    );

    let started: Vm = read(&node, &["vm", "start", &vm.metadata.id]).await;
    assert_eq!(started.status.phase, VmPhase::Running);
    assert_ne!(started.status.incarnation, Some(first));
    assert!(ok(&node, &["vm", "show", "web"]).await.contains("running"));

    ok(&node, &["vm", "set", "web", "--persistent"]).await;
    ok(&node, &["vm", "set", "web", "--protected", "off"]).await;
    ok(&node, &["vm", "delete", "web"]).await;
    fails(&node, &["vm", "show", "web"], 4).await;
    let list: List<Vm> = read(&node, &["vm", "list"]).await;
    assert_eq!(list.items, []);
    leaves_nothing(node).await;
}

#[tokio::test]
#[ignore = "e2e; shows vm.create vm.delete on fake-x86_64; refuses vm.create on fake-x86_64"]
async fn a_vm_with_disks_and_ports_leaves_nothing_behind() {
    let node = fake().await;
    let spec = json!({
        "cpu": { "vcpus": 1 },
        "memory": { "mib": 256 },
        "disks": { "data": { "source": "blank", "size": 1 } },
        "nics": { "lan": { "forwards": { "ssh": { "guestPort": 22 } } } },
        "cloudInit": { "hostname": "db" },
        "protected": false,
    });
    let file = spec_file(&node, "db", &spec);
    let vm: Vm = read(&node, &["vm", "create", "db", "--file", &file]).await;
    let [forward] = &vm.status.forwards[..] else {
        panic!("{:?}", vm.status.forwards);
    };
    assert_eq!(forward.guest_port, 22);
    assert!(forward.host.ip().is_loopback());

    // Otherwise the last line of this test would prove nothing.
    let found = node.leftovers().unwrap().join("\n");
    for place in ["/volumes/", "/vm/", "/systemd/user/"] {
        assert!(found.contains(place), "{place} is not in\n{found}");
    }

    let taken = fails(&node, &["vm", "create", "db"], 1).await;
    assert!(taken.contains("another VM has this name"), "{taken}");

    ok(&node, &["vm", "delete", "db", "--force"]).await;
    leaves_nothing(node).await;
}

#[tokio::test]
#[ignore = "e2e; refuses vm.autostart vm.create on fake-x86_64"]
async fn a_create_that_fails_says_why_and_leaves_nothing_behind() {
    let node = fake().await;
    // User units do not survive a reboot, which only the host finds out.
    let file = spec_file(&node, "web", &json!({ "autostart": { "enabled": true } }));
    let args = ["vm", "create", "web", "--file", &file];
    let error = fails(&node, &args, 1).await;
    assert!(error.contains("nothing can start with the host"), "{error}");
    let list: List<Vm> = read(&node, &["vm", "list"]).await;
    assert_eq!(list.items, []);
    leaves_nothing(node).await;
}

#[tokio::test]
#[ignore = "e2e; refuses vm.create cpu.models on fake-x86_64"]
async fn what_the_backend_cannot_do_is_refused_with_field_and_reason() {
    let node = fake().await;
    let spec = json!({ "cpu": { "model": "Abacus-v1" } });
    let file = spec_file(&node, "web", &spec);
    let error = fails(&node, &["vm", "create", "web", "--file", &file], 1).await;
    for part in ["cpu.model", "Abacus-v1", "name another model"] {
        assert!(error.contains(part), "{error}");
    }
    let list: List<Vm> = read(&node, &["vm", "list"]).await;
    assert_eq!(list.items, []);
    leaves_nothing(node).await;
}

#[tokio::test]
#[ignore = "e2e; shows vm.show on fake-x86_64"]
async fn vms_and_the_identity_of_the_node_outlive_a_crash() {
    let mut node = fake().await;
    let vm: Vm = read(&node, &["vm", "create", "web", "--memory", "256M"]).await;
    node.kill_daemon().await.unwrap();
    node.start_daemon().await.unwrap();

    // Fake units live in roostd, so they are gone with it, and roostd starts them again.
    let after = settled(&node, "web", VmPhase::Running).await;
    assert_eq!(after.metadata.id, vm.metadata.id);
    assert_eq!(after.metadata.generation, vm.metadata.generation);
    assert_eq!(after.status.node, vm.status.node);
}
