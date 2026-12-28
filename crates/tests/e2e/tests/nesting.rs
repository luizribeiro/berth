//! Whether a guest can run VMs of its own, as a real one sees it.
//! fixtures: debian-cloud-image
#![allow(clippy::unwrap_used)]

mod common;

use roost_api::Vm;
use roost_e2e::{Target, fixture};
use serde_json::json;

use common::{fails, leaves_nothing, ok, read, spec_file, start};

/// At every boot the guest counts its CPUs with virtualization, tries to load KVM, and says whether that
/// gave it the device that VMs need.
const LOOK: &str = "#cloud-config\nbootcmd:\n- |\n  \
    flags=$(grep -cE '^flags.* (svm|vmx)( |$)' /proc/cpuinfo)\n  \
    modprobe kvm_amd; modprobe kvm_intel\n  \
    udevadm settle; device=none; test -c /dev/kvm && device=kvm\n  \
    echo \"virtualization: cpus=$flags modules=$(modinfo -n kvm >/dev/null && echo there) device=$device.\" \
    > /dev/ttyS0\n";

const NO: &str = "virtualization: cpus=0 modules=there device=none.";
const YES: &str = "virtualization: cpus=2 modules=there device=kvm.";

/// Asked without roost, or a mistake of roost about it would make the test skip what shows it.
fn host_allows_it() -> bool {
    let modules = ["kvm_amd", "kvm_intel"].into_iter();
    let files = modules.map(|module| format!("/sys/module/{module}/parameters/nested"));
    let mut values = files.filter_map(|file| std::fs::read_to_string(file).ok());
    values.any(|value| matches!(value.trim(), "1" | "Y"))
}

/// What `vm show` says about it.
async fn shown(node: &roost_e2e::Instance) -> String {
    let text = ok(node, &["vm", "show", "web"]).await;
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("VMs inside"));
    line.unwrap_or_else(|| panic!("{text}")).trim().to_owned()
}

#[tokio::test]
#[ignore = "e2e; shows cpu.nested-off on kvm-x86_64; shows cpu.nested on kvm-x86_64 when conditional; refuses cpu.nested on kvm-x86_64 when conditional"]
async fn guest_debian_runs_vms_only_if_somebody_said_so() {
    let node = start(Target::Qemu).await;
    let image = fixture("debian-cloud-image");
    let image = image.to_str().unwrap();
    ok(
        &node,
        &["image", "import", "debian", image, "--format", "qcow2"],
    )
    .await;
    let spec = json!({
        "protected": false,
        "cloudInit": { "hostname": "web", "userData": LOOK },
    });
    let file = spec_file(&node, "web", &spec);
    let create = [
        "vm", "create", "--image", "debian", "--memory", "1G", "--file", &file,
    ];
    let web: Vm = read(&node, &[&create[..], &["web"]].concat()).await;
    let id = web.metadata.id.parse().unwrap();
    node.wait_console(&id, NO).await.unwrap();
    assert_eq!(shown(&node).await, "impossible (default of Roost)");

    if host_allows_it() {
        ok(&node, &["vm", "set", "web", "--nested"]).await;
        assert_eq!(
            shown(&node).await,
            "impossible until it restarts, possible then"
        );
        ok(&node, &["vm", "restart", "web"]).await;
        node.wait_console(&id, YES).await.unwrap();
        assert_eq!(shown(&node).await, "possible");
        ok(&node, &["vm", "set", "web", "--nested", "off"]).await;
        assert_eq!(
            shown(&node).await,
            "possible until it restarts, impossible then"
        );
        ok(&node, &["vm", "restart", "web"]).await;
        node.wait_console(&id, NO).await.unwrap();
    } else {
        let refused = fails(&node, &["vm", "set", "web", "--nested"], 1).await;
        assert!(
            refused.contains("cannot let a guest run VMs of its own"),
            "{refused}"
        );
    }
    ok(&node, &["vm", "delete", "web", "--force"]).await;
    leaves_nothing(node).await;
}
