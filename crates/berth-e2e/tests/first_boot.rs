//! What a new guest of an ordinary image has after its first boot, without a word about it.
//! fixtures: alpine-cloud-image debian-cloud-image fedora-cloud-image
#![allow(clippy::unwrap_used)]

mod common;

use std::{
    process::Command,
    time::{Duration, Instant},
};

use berth_api::{AgentState, Vm};
use berth_e2e::{Instance, fixture};
use berth_types::VmId;
use tokio::time::sleep;

use common::{fails, leaves_nothing, ok, read, start};

async fn with_image(image: &str) -> Instance {
    let node = start(false).await;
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

async fn shown(node: &Instance) -> Vm {
    read(node, &["vm", "show", "web"]).await
}

#[tokio::test]
#[ignore = "e2e"]
async fn guest_debian_gets_the_agent() {
    gets_the_agent("debian", "user").await;
}

/// It has no systemd, and here nothing to download the agent from.
#[tokio::test]
#[ignore = "e2e"]
async fn guest_alpine_gets_the_agent() {
    gets_the_agent("alpine", "none").await;
}

/// On Fedora the agent is installed long before cloud-init has written the files of the user data.
#[tokio::test]
#[ignore = "e2e"]
async fn guest_fedora_runs_nothing_before_its_rules_are_there() {
    let node = with_image("fedora").await;
    let data = node.state_dir().join("rules.yaml");
    let rules = "#cloud-config\nwrite_files:\n\
        - {path: /etc/berth/agent.toml, content: \"[exec]\\nenable = false\\n\"}\n";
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
        let output = node.berth(&run).await.unwrap();
        assert!(!output.status.success(), "it ran: {output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        if stderr.contains("/etc/berth/agent.toml") {
            break;
        }
        assert!(stderr.contains("still starting"), "{stderr}");
        assert!(Instant::now() < deadline, "{stderr}");
        sleep(Duration::from_millis(50)).await;
    }
    ok(&node, &["vm", "delete", "web", "--force"]).await;
    leaves_nothing(node).await;
}
