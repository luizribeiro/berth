//! The CLI against an instance.
// Every test file uses a part of this.
#![allow(dead_code)]

use std::{process::Output, time::Duration};

use berth_api::{AgentState, Grant, Vm};
use berth_e2e::{Instance, InstanceOptions};
use berth_spec::VmPhase;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::time::{Instant, sleep};

pub async fn fake() -> Instance {
    start(true).await
}

pub async fn start(fake: bool) -> Instance {
    let options = InstanceOptions {
        fake,
        node_name: Some("attic".into()),
        ..InstanceOptions::default()
    };
    Instance::start(options).await.unwrap()
}

/// A node that others can join.
pub async fn listening(name: &str) -> Instance {
    let options = InstanceOptions {
        listen: true,
        node_name: Some(name.into()),
        ..InstanceOptions::default()
    };
    Instance::start(options).await.unwrap()
}

pub async fn ok(node: &Instance, args: &[&str]) -> String {
    let output = node.berth(args).await.unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{args:?}: {stderr}");
    String::from_utf8(output.stdout).unwrap()
}

pub async fn read<T: DeserializeOwned>(node: &Instance, args: &[&str]) -> T {
    let args = [&["--output", "json"], args].concat();
    serde_json::from_str(&ok(node, &args).await).unwrap()
}

pub async fn fails(node: &Instance, args: &[&str], code: i32) -> String {
    let Output { status, stderr, .. } = node.berth(args).await.unwrap();
    let stderr = String::from_utf8(stderr).unwrap();
    assert_eq!(status.code(), Some(code), "{args:?}: {stderr}");
    stderr
}

/// Writes a spec to a file that `berth vm create --file` reads.
pub fn spec_file(node: &Instance, name: &str, spec: &Value) -> String {
    let file = node.state_dir().join(format!("{name}.json"));
    std::fs::write(&file, spec.to_string()).unwrap();
    file.to_str().unwrap().to_owned()
}

/// Waits until the VM is in the phase, and nothing works on it.
pub async fn settled(node: &Instance, vm: &str, phase: VmPhase) -> Vm {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let now: Vm = read(node, &["vm", "show", vm]).await;
        if now.status.phase == phase && now.status.lock.is_none() {
            return now;
        }
        assert!(Instant::now() < deadline, "not {phase}: {now:?}");
        sleep(Duration::from_millis(50)).await;
    }
}

/// Waits until the agent in the VM answers.
pub async fn agent(node: &Instance, vm: &str) -> Vm {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let shown: Vm = read(node, &["vm", "show", vm]).await;
        if shown.status.agent.state == AgentState::Ready {
            return shown;
        }
        assert!(Instant::now() < deadline, "{vm}: {:?}", shown.status);
        sleep(Duration::from_millis(500)).await;
    }
}

/// Waits until nothing counts against the grant, which is a moment after the last VM is gone. Only
/// the home node knows.
pub async fn unused(home: &Instance, grant: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let shown: Grant = read(home, &["grant", "show", grant]).await;
        let usage = shown.status.usage.unwrap();
        if usage.vms == 0 {
            return;
        }
        assert!(Instant::now() < deadline, "{grant}: {usage:?}");
        sleep(Duration::from_millis(100)).await;
    }
}

/// Runs a script as root in a VM.
pub async fn try_inside(node: &Instance, vm: &str, script: &str) -> Output {
    let args = ["vm", "exec", vm, "--no-stdin", "--", "bash", "-c", script];
    node.berth(&args).await.unwrap()
}

pub async fn inside(node: &Instance, vm: &str, script: &str) -> String {
    let output = try_inside(node, vm, script).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{script}: {stderr}");
    String::from_utf8(output.stdout).unwrap()
}

/// What still exists of VMs while the daemon runs.
pub fn left_of_vms(node: &Instance) -> Vec<String> {
    let mut left = node.leftovers().unwrap();
    let socket = node.api_socket().display().to_string();
    left.retain(|item| *item != socket && !item.starts_with("process "));
    left
}

/// Ends the daemon and proves that nothing is left of its VMs.
pub async fn leaves_nothing(mut node: Instance) {
    node.stop_daemon().await.unwrap();
    assert_eq!(node.leftovers().unwrap(), Vec::<String>::new());
}
