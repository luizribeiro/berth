//! What a new guest of an ordinary image has after its first boot, without a word about it.
//! fixtures: alpine-cloud-image debian-cloud-image fedora-cloud-image
#![allow(clippy::unwrap_used)]

mod common;

use std::{
    process::Command,
    time::{Duration, Instant},
};

use roost_api::{AgentState, Vm};
use roost_e2e::{Instance, Target, fixture};
use roost_types::{Mac, VmId};
use tokio::time::sleep;

use common::{fails, leaves_nothing, ok, read, start};

async fn with_image(image: &str) -> Instance {
    let node = start(Target::Qemu).await;
    let file = fixture(&format!("{image}-cloud-image"));
    let file = file.to_str().unwrap();
    let import = ["image", "import", image, file, "--format", "qcow2"];
    ok(&node, &import).await;
    node
}

/// Waits as whoever types these commands one after the other would.
async fn gets_the_agent(image: &str, network: &str) {
    let node = with_image(image).await;
    let key = node.state_dir().join("key");
    let key = key.to_str().unwrap();
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f", key])
        .status();
    assert!(made.unwrap().success());
    let public = format!("{key}.pub");
    let create = [
        "vm",
        "create",
        "web",
        "--image",
        image,
        "--ssh-key",
        &public,
        "--network",
        network,
        "--memory",
        "1G",
        "--protected",
        "off",
    ];
    let web: Vm = read(&node, &create).await;
    let web: VmId = web.metadata.id.parse().unwrap();
    let new = shown(&node).await;
    assert_eq!(new.status.agent.state, AgentState::Starting);

    let id = ["vm", "exec", "web", "id", "-un"];
    assert_eq!(ok(&node, &id).await, "root\n");
    let missing = fails(&node, &["vm", "exec", "web", "no-such-program"], 127).await;
    assert!(missing.contains("cannot run no-such-program"), "{missing}");
    roost_e2e::check_guest_copy("web", async |args| node.roost(args).await)
        .await
        .unwrap();
    copies_files(&node).await;
    let identity = format!("--ssh-arg=-i{key}");
    let ssh = [
        "vm",
        "ssh",
        "web",
        &identity,
        "--ssh-arg=-Fnone",
        "--ssh-arg=-oBatchMode=yes",
        "id",
        "-un",
    ];
    // The image has a user of the same name.
    assert_eq!(ok(&node, &ssh).await, format!("{image}\n"));

    // From now on the guest is known to have one.
    let first = node.boot_id(&web).await.unwrap();
    ok(&node, &["vm", "restart", "web"]).await;
    let again = shown(&node).await.status.agent;
    assert_eq!((again.state, again.reason), (AgentState::Starting, None));
    assert_eq!(ok(&node, &id).await, "root\n");
    assert_ne!(node.boot_id(&web).await.unwrap(), first);

    ok(&node, &["vm", "delete", "web", "--force"]).await;
    leaves_nothing(node).await;
}

/// The `tar` of each guest is another one, and does other things to what is there already.
async fn copies_files(node: &Instance) {
    let sh = async |script: &str| ok(node, &["vm", "exec", "web", "sh", "-c", script]).await;
    let here = node.state_dir().join("copies");
    let path = |name: &str| here.join(name).to_str().unwrap().to_owned();
    std::fs::create_dir_all(here.join("tools/empty")).unwrap();
    std::fs::write(here.join("tools/hello"), "hello\n").unwrap();

    // As /bin leads to /usr/bin in many systems.
    sh("mkdir -p /srv/usr/tools && chmod 1777 /srv/usr/tools && ln -s usr/tools /srv/tools").await;
    ok(node, &["vm", "cp", &path("tools"), "web:/srv"]).await;
    let there = sh("cd /srv && readlink tools && stat -c %a usr/tools && cat usr/tools/hello");
    assert_eq!(there.await, "usr/tools\n1777\nhello\n");
    sh("rm /srv/tools && echo a file >/srv/tools").await;
    let refused = fails(node, &["vm", "cp", &path("tools"), "web:/srv"], 1).await;
    assert!(refused.contains("is no directory"), "{refused}");

    ok(node, &["vm", "cp", "web:/srv/usr/tools", &path("back")]).await;
    assert!(here.join("back/empty").is_dir());
    let hello = std::fs::read_to_string(here.join("back/hello"));
    assert_eq!(hello.unwrap(), "hello\n");
    // A link in most systems, and a file here.
    ok(node, &["vm", "cp", "web:/etc/os-release", &path("")]).await;
    let release = std::fs::read_to_string(here.join("os-release")).unwrap();
    assert!(release.contains("PRETTY_NAME"), "{release}");
    let missing = fails(node, &["vm", "cp", "web:/srv/nothing", &path("")], 4).await;
    assert!(missing.contains("there is no /srv/nothing"), "{missing}");
    let system = fails(node, &["vm", "cp", "web:/proc/version", &path("")], 2).await;
    assert!(system.contains("vm exec web -- cat"), "{system}");
}

async fn shown(node: &Instance) -> Vm {
    show(node, "web").await
}

async fn show(node: &Instance, vm: &str) -> Vm {
    read(node, &["vm", "show", vm]).await
}

/// The settings of the network that cloud-init leaves in this image name the MAC address of the card,
/// and it runs only once for each machine.
#[tokio::test]
#[ignore = "e2e; shows abi.mac vm.clone vm.delete volume.delete on kvm-x86_64"]
async fn guest_debian_has_a_network_in_every_vm_with_its_disk() {
    let node = with_image("debian").await;
    let small = ["--memory", "1G", "--protected", "off"];
    let create = async |vm: &str, disk: [&str; 2]| {
        ok(&node, &[&["vm", "create", vm][..], &disk, &small].concat()).await;
    };
    create("web", ["--image", "debian"]).await;
    let first = has_network(&node, "web").await;
    ok(&node, &["vm", "delete", "web", "--keep-volumes"]).await;

    create("next", ["--disk", "root=volume:web-root"]).await;
    let next = has_network(&node, "next").await;
    assert_eq!(next, first, "the system is the same machine");

    ok(&node, &["vm", "stop", "next"]).await;
    ok(&node, &["vm", "clone", "next", "copy"]).await;
    ok(&node, &["vm", "start", "next"]).await;
    ok(&node, &["vm", "start", "copy"]).await;
    let (mac, key) = has_network(&node, "copy").await;
    assert_ne!(mac, first.0);
    assert_ne!(key, first.1);
    assert_eq!(has_network(&node, "next").await, first);

    for vm in ["next", "copy"] {
        ok(&node, &["vm", "delete", vm, "--force"]).await;
    }
    ok(&node, &["volume", "delete", "web-root"]).await;
    leaves_nothing(node).await;
}

/// The MAC address and the host key of the guest, once its network works.
async fn has_network(node: &Instance, vm: &str) -> (Mac, String) {
    let key = "/etc/ssh/ssh_host_ed25519_key.pub";
    let key = ok(node, &["vm", "exec", vm, "cat", key]).await;
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let shown = show(node, vm).await;
        let [card] = &shown.status.nics[..] else {
            panic!("{shown:?}");
        };
        let mut addresses = card.addresses.iter().flatten();
        if addresses.any(|address| address.starts_with("10.0.2.")) {
            return (card.mac, key);
        }
        assert!(Instant::now() < deadline, "{vm} has none: {card:?}");
        sleep(Duration::from_secs(1)).await;
    }
}

#[tokio::test]
#[ignore = "e2e; shows agent.install vm.exec vm.cp vm.ssh vm.restart guest-channel.vsock on kvm-x86_64; refuses vm.cp on kvm-x86_64"]
async fn guest_debian_gets_the_agent() {
    gets_the_agent("debian", "user").await;
}

/// It has no systemd, and here nothing to download the agent from.
#[tokio::test]
#[ignore = "e2e; shows agent.install vm.exec vm.cp vm.ssh vm.restart guest-channel.vsock on kvm-x86_64; refuses vm.cp on kvm-x86_64"]
async fn guest_alpine_gets_the_agent() {
    gets_the_agent("alpine", "none").await;
}

/// On Fedora the agent is installed long before cloud-init has written the files of the user data.
#[tokio::test]
#[ignore = "e2e; shows agent.install boot.cloud-init on kvm-x86_64; refuses vm.exec on kvm-x86_64"]
async fn guest_fedora_runs_nothing_before_its_rules_are_there() {
    let node = with_image("fedora").await;
    let data = node.state_dir().join("rules.yaml");
    let rules = "#cloud-config\nwrite_files:\n\
        - {path: /etc/roost/agent.toml, content: \"[exec]\\nenable = false\\n\"}\n";
    std::fs::write(&data, rules).unwrap();
    let create = [
        "vm",
        "create",
        "web",
        "--image",
        "fedora",
        "--user-data",
        data.to_str().unwrap(),
        "--memory",
        "1G",
        "--protected",
        "off",
    ];
    ok(&node, &create).await;
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        let run = ["vm", "exec", "web", "--no-wait", "id"];
        let output = node.roost(&run).await.unwrap();
        assert!(!output.status.success(), "it ran: {output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        if stderr.contains("/etc/roost/agent.toml") {
            break;
        }
        assert!(stderr.contains("still starting"), "{stderr}");
        assert!(Instant::now() < deadline, "{stderr}");
        sleep(Duration::from_millis(50)).await;
    }
    ok(&node, &["vm", "delete", "web", "--force"]).await;
    leaves_nothing(node).await;
}
