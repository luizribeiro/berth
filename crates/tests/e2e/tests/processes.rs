//! Process inspection on a booted Linux guest.
//!
//! fixtures: roost-guest-image
#![allow(clippy::unwrap_used)]

mod common;

use std::time::Duration;

use common::{agent, inside, leaves_nothing, listening, ok};
use roost_api::{NoBody, ProblemCode, ProjectQuery, VmPath, VmProcesses, ops};
use roost_e2e::{Instance, bin, fixture};
use roost_types::{GuestProcess, VmRef};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    process::Command,
    time::sleep,
};

const ARGUMENT: &str = "private-test-argument";

fn busy(sample: &VmProcesses) -> &GuestProcess {
    sample
        .processes
        .iter()
        .find(|p| p.name == "roost-loop")
        .expect("the busy process")
}

async fn first_sample(node: &Instance, path: &VmPath) -> anyhow::Result<VmProcesses> {
    // A typed decoder could discard an unexpected field containing command arguments.
    let url = ops::VM_PROCESSES.path(path);
    let request = format!("GET {url} HTTP/1.1\r\nHost: roost\r\nConnection: close\r\n\r\n");
    let mut socket = UnixStream::connect(node.api_socket()).await?;
    socket.write_all(request.as_bytes()).await?;
    let mut reply = String::new();
    socket.read_to_string(&mut reply).await?;
    assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
    assert!(!reply.contains(ARGUMENT));
    Ok(serde_json::from_str(
        reply.split_once("\r\n\r\n").unwrap().1,
    )?)
}

async fn dashboard(node: &Instance) -> anyhow::Result<()> {
    let output = Command::new(bin("roostop"))
        .env_clear()
        .env("HOME", node.state_dir())
        .env(
            "XDG_RUNTIME_DIR",
            std::env::var_os("XDG_RUNTIME_DIR").unwrap(),
        )
        .args([
            "--instance",
            node.name().as_str(),
            "--once",
            "--view",
            "processes",
        ])
        .kill_on_drop(true)
        .output()
        .await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let screen = String::from_utf8(output.stdout)?;
    assert!(screen.contains("roost-loop"), "{screen}");
    assert!(!screen.contains(ARGUMENT));
    Ok(())
}

#[tokio::test]
#[ignore = "e2e; shows vm.processes roostop.processes on kvm-x86_64 kvm-arm64; refuses vm.processes on kvm-x86_64 kvm-arm64"]
async fn only_an_authorized_observer_can_follow_a_busy_guest_process() -> anyhow::Result<()> {
    let node = listening("attic").await;
    node.add_user("vera", Some("viewer")).await?;
    let device = node.add_device("vera", "laptop", None).await?;
    let viewer = device.client(None).await?;
    let image = fixture("roost-guest-image").canonicalize()?;
    ok(
        &node,
        &[
            "image",
            "import",
            "guest",
            image.to_str().unwrap(),
            "--format",
            "qcow2",
        ],
    )
    .await;
    let create = [
        "vm",
        "create",
        "busy",
        "--image",
        "guest",
        "--memory",
        "1G",
        "--disk",
        "6G",
        "--network",
        "none",
        "--protected",
        "off",
    ];
    ok(&node, &create).await;
    let vm = agent(&node, "busy").await;
    let id = vm.metadata.id.parse()?;
    let path = || VmPath { vm: VmRef::Id(id) };
    let query = ProjectQuery::default;
    let visible = viewer.call(&ops::VM_GET, path(), query(), NoBody).await?;
    assert_eq!(visible.metadata.id, vm.metadata.id);

    let run = format!(
        "set -e; systemd-run --quiet --unit=busy --expand-environment=no --service-type=exec /bin/sh -c \
         'printf roost-loop >/proc/self/comm; echo $$ >/run/loop.pid; while :; do :; done' {ARGUMENT}; \
         timeout 10 /bin/sh -c 'until test -s /run/loop.pid; do sleep 0.05; done'; \
         pid=$(cat /run/loop.pid); grep -aq {ARGUMENT} /proc/$pid/cmdline; echo $pid"
    );
    let pid: u32 = inside(&node, "busy", &run).await.trim().parse()?;
    let first = first_sample(&node, &path()).await?;
    assert_eq!(Some(first.incarnation), vm.status.incarnation);
    assert_eq!(first.boot_id, node.boot_id(&id).await?);
    assert_eq!(busy(&first).pid, pid);

    let denied = viewer
        .call(&ops::VM_PROCESSES, path(), query(), NoBody)
        .await
        .unwrap_err();
    assert_eq!(denied.problem().unwrap().code, ProblemCode::Forbidden);

    sleep(Duration::from_secs(1)).await;
    let next = node
        .client()
        .await?
        .call(&ops::VM_PROCESSES, path(), query(), NoBody)
        .await?;
    assert_eq!(next.boot_id, first.boot_id);
    assert_eq!(next.incarnation, first.incarnation);
    assert!(next.uptime_ms > first.uptime_ms);
    assert_eq!(busy(&next).pid, pid);
    assert_eq!(busy(&next).start_ticks, busy(&first).start_ticks);
    assert!(busy(&next).cpu_usec > busy(&first).cpu_usec);

    sleep(Duration::from_secs(1)).await;
    dashboard(&node).await?;
    ok(&node, &["vm", "delete", "busy", "--force"]).await;
    leaves_nothing(node).await;
    Ok(())
}
