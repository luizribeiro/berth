//! The life of a VM, through the real programs.
#![allow(clippy::unwrap_used)]

use std::process::Output;

use berth_api::{DesiredPower, List, StopReason, Vm};
use berth_e2e::{Instance, InstanceOptions};
use berth_spec::VmPhase;
use serde::de::DeserializeOwned;
use serde_json::json;

async fn fake() -> Instance {
    let options = InstanceOptions {
        fake: true,
        node_name: Some("attic".into()),
        ..InstanceOptions::default()
    };
    Instance::start(options).await.unwrap()
}

async fn ok(node: &Instance, args: &[&str]) -> String {
    let output = node.berth(args).await.unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{args:?}: {stderr}");
    String::from_utf8(output.stdout).unwrap()
}

async fn read<T: DeserializeOwned>(node: &Instance, args: &[&str]) -> T {
    let args = [&["--output", "json"], args].concat();
    serde_json::from_str(&ok(node, &args).await).unwrap()
}

async fn fails(node: &Instance, args: &[&str], code: i32) -> String {
    let Output { status, stderr, .. } = node.berth(args).await.unwrap();
    let stderr = String::from_utf8(stderr).unwrap();
    assert_eq!(status.code(), Some(code), "{args:?}: {stderr}");
    stderr
}

#[tokio::test]
#[ignore = "e2e"]
async fn a_vm_is_created_stopped_started_and_deleted() {
    let mut node = fake().await;
    assert!(ok(&node, &["vm", "list"]).await.starts_with("NAME"));

    let vm: Vm = read(
        &node,
        &["vm", "create", "web", "--cpus", "1", "--memory", "512M"],
    )
    .await;
    assert_eq!(vm.metadata.name.as_str(), "web");
    assert_eq!((vm.spec.cpu.vcpus, vm.spec.memory.mib.0), (1, 512));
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

    ok(&node, &["vm", "delete", "web"]).await;
    fails(&node, &["vm", "show", "web"], 4).await;
    let list: List<Vm> = read(&node, &["vm", "list"]).await;
    assert_eq!(list.items, []);

    node.stop_daemon().await.unwrap();
    assert_eq!(node.leftovers().unwrap(), Vec::<String>::new());
}

#[tokio::test]
#[ignore = "e2e"]
async fn a_vm_with_disks_and_ports_leaves_nothing_behind() {
    let mut node = fake().await;
    let spec = json!({
        "cpu": { "vcpus": 1 },
        "memory": { "mib": 256 },
        "disks": { "data": { "source": "blank", "size": 1 } },
        "nics": { "lan": { "forwards": { "ssh": { "guestPort": 22 } } } },
    });
    let file = node.state_dir().join("spec.json");
    std::fs::write(&file, spec.to_string()).unwrap();
    let file = file.to_str().unwrap();

    let vm: Vm = read(&node, &["vm", "create", "db", "--file", file]).await;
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
    node.stop_daemon().await.unwrap();
    assert_eq!(node.leftovers().unwrap(), Vec::<String>::new());
}

#[tokio::test]
#[ignore = "e2e"]
async fn what_is_missing_is_refused_and_not_ignored() {
    let node = fake().await;
    for (name, spec) in [
        (
            "image",
            json!({ "disks": { "root": { "source": { "image": "debian-13" } } } }),
        ),
        ("sandbox", json!({ "class": "sandbox", "ttlSeconds": 60 })),
        ("cloud-init", json!({ "cloudInit": { "hostname": "web" } })),
    ] {
        let file = node.state_dir().join(format!("{name}.json"));
        std::fs::write(&file, spec.to_string()).unwrap();
        let args = ["vm", "create", name, "--file", file.to_str().unwrap()];
        let error = fails(&node, &args, 1).await;
        assert!(error.contains("not implemented yet"), "{name}: {error}");
    }
    let list: List<Vm> = read(&node, &["vm", "list"]).await;
    assert_eq!(list.items, []);
}

#[tokio::test]
#[ignore = "e2e"]
async fn a_create_that_fails_says_why_and_leaves_nothing_behind() {
    let mut node = fake().await;
    // User units do not survive a reboot, which only the host finds out.
    let file = node.state_dir().join("spec.json");
    std::fs::write(&file, json!({ "autostart": { "order": 1 } }).to_string()).unwrap();
    let args = ["vm", "create", "web", "--file", file.to_str().unwrap()];
    let error = fails(&node, &args, 1).await;
    assert!(error.contains("nothing can start with the host"), "{error}");
    let list: List<Vm> = read(&node, &["vm", "list"]).await;
    assert_eq!(list.items, []);
    node.stop_daemon().await.unwrap();
    assert_eq!(node.leftovers().unwrap(), Vec::<String>::new());
}

#[tokio::test]
#[ignore = "e2e"]
async fn vms_and_the_identity_of_the_node_outlive_a_crash() {
    let mut node = fake().await;
    let vm: Vm = read(&node, &["vm", "create", "web", "--memory", "256M"]).await;
    node.kill_daemon().await.unwrap();
    node.start_daemon().await.unwrap();

    let after: Vm = read(&node, &["vm", "show", "web"]).await;
    assert_eq!(after.metadata, vm.metadata);
    assert_eq!(after.status.node, vm.status.node);
    // Fake units live in berthd, so they are gone with it.
    let started: Vm = read(&node, &["vm", "start", "web"]).await;
    assert_eq!(started.status.phase, VmPhase::Running);
}
