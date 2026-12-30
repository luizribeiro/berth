use std::{fs, path::Path, process::Stdio, time::Duration};

use serde_json::json;
use tokio::{
    net::UnixStream,
    process::{Child, Command},
    time::{sleep, timeout},
};

use crate::{
    replies::{everything, vm},
    server::{Node, ok},
};

const AUTHORIZE: &str = "--authorize-agent-keys";

fn ssh_tool(dir: &Path, name: &str) -> Command {
    let mut tool = Command::new(name);
    tool.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", dir)
        .env("SSH_AUTH_SOCK", dir.join("agent.sock"))
        .current_dir(dir)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    tool
}

async fn agent(dir: &Path) -> Child {
    let socket = dir.join("agent.sock");
    let mut child = ssh_tool(dir, "ssh-agent")
        .args(["-D", "-a"])
        .arg(&socket)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    timeout(Duration::from_secs(5), async {
        while UnixStream::connect(&socket).await.is_err() {
            assert_eq!(child.try_wait().unwrap(), None, "ssh-agent exited");
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("ssh-agent did not start");
    child
}

async fn key(dir: &Path, name: &str) -> String {
    let run = async |tool, args: &[&str]| {
        let output = ssh_tool(dir, tool).args(args).output().await.unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let args = [
        "-q",
        "-t",
        "ed25519",
        "-N",
        "",
        "-C",
        "local-only",
        "-f",
        name,
    ];
    run("ssh-keygen", &args).await;
    run("ssh-add", &["-q", name]).await;
    let file = format!("{name}.pub");
    let public = fs::read_to_string(dir.join(&file)).unwrap();
    let printed = run("ssh-keygen", &["-E", "sha256", "-lf", &file]).await;
    let fingerprint = printed.split_whitespace().nth(1).unwrap();
    public.trim().replace("local-only", fingerprint)
}

/// shows net.ssh on any
#[tokio::test]
async fn only_requested_agent_keys_reach_the_guest_and_existing_restrictions_stay() {
    let dir = tempfile::tempdir().unwrap();
    let mut agent = agent(dir.path()).await;
    let first = key(dir.path(), "first").await;
    let second = key(dir.path(), "second").await;
    let original = fs::read_to_string(dir.path().join("first.pub")).unwrap();
    let restricted = format!(r#"restrict,command="echo AAAA test" {}"#, original.trim());
    let other = "ssh-ed25519 AAAA ana@home";
    let existing = json!([other, restricted]);
    let node = Node::start(move |seen| {
        if seen.op.id == "vm.get" {
            let mut current = vm();
            current["spec"]["cloudInit"]["sshAuthorizedKeys"] = existing.clone();
            return ok(&current);
        }
        everything(seen)
    });
    let run = async |args: &[&str], op| {
        let output = node
            .command(args)
            .env("SSH_AUTH_SOCK", dir.path().join("agent.sock"))
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        node.last(op).json()["spec"]["cloudInit"]["sshAuthorizedKeys"].take()
    };
    let create = ["vm", "create", "web", "--image", "debian-13", "--no-wait"];
    assert!(
        run(&create, "vm.create")
            .await
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    let args = [&create[..], &[AUTHORIZE]].concat();
    let keys = run(&args, "vm.create").await;
    let keys = keys.as_array().unwrap();
    assert_eq!(keys.len(), 2);
    assert!(keys.contains(&json!(first)) && keys.contains(&json!(second)));

    let file = node.write("restricted.pub", &restricted);
    let args = [&args[..], &["--ssh-key", &file]].concat();
    assert_eq!(run(&args, "vm.create").await, json!([restricted, second]));
    let resize = ["vm", "set", "web", "--cpus", "4"];
    assert!(run(&resize, "vm.patch").await.is_null());
    let set = ["vm", "set", "web", AUTHORIZE];
    assert_eq!(
        run(&set, "vm.patch").await,
        json!([other, restricted, second])
    );
    agent.kill().await.unwrap();
}

/// refuses net.ssh on any
#[tokio::test]
async fn asking_for_keys_without_an_agent_or_with_an_empty_one_changes_nothing() {
    let node = Node::start(everything);
    let args = ["vm", "create", "web", AUTHORIZE];
    let missing = node.roost(&args).await;
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("SSH_AUTH_SOCK"));
    let fails = async |reason: &str| {
        let output = node
            .command(&["vm", "set", "web", AUTHORIZE])
            .env("SSH_AUTH_SOCK", node.path("agent.sock"))
            .output()
            .await
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(reason),
            "{output:?}"
        );
    };
    fails("SSH_AUTH_SOCK").await;
    let mut agent = agent(node.dir()).await;
    fails("no public keys").await;
    assert!(node.seen().is_empty());
    agent.kill().await.unwrap();
}

#[tokio::test]
async fn authorizing_every_key_conflicts_with_replacing_or_removing_keys() {
    let node = Node::start(everything);
    let patch = node.write("patch.json", r#"{"cloudInit":{"sshAuthorizedKeys":[]}}"#);
    for (command, option, value) in [
        ("create", "--user-data", "init.yaml"),
        ("set", "--remove-ssh-key", "work"),
        ("set", "--file", &patch),
    ] {
        let args = ["vm", command, "web", AUTHORIZE, option, value];
        let message = node.fails(&args, 2).await;
        assert!(message.contains(AUTHORIZE), "{message}");
    }
    assert!(node.seen().is_empty());
}
