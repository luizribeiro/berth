//! The command line against a real roostd that runs no guests.
//!
//! `crates/bin/roost/tests/cli` has every command with every kind of reply, and a person at a terminal.
//! This is about the two programs agreeing.
//! fixtures: none
#![allow(clippy::unwrap_used)]

use std::{
    ffi::OsStr,
    fs,
    io::{Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    process::Output,
};

use roost_e2e::{Instance, InstanceOptions, Target, bin};
use serde_json::{Value, json};
use tempfile::TempDir;

async fn node() -> Instance {
    let options = InstanceOptions {
        target: Target::Fake,
        node_name: Some("attic".into()),
        ..InstanceOptions::default()
    };
    Instance::start(options).await.unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn parse(args: &[&str], output: &Output) -> Value {
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "{args:?}: {stderr}");
    serde_json::from_str(&stdout).unwrap_or_else(|error| panic!("{args:?}: {error}: {stdout}"))
}

async fn json(node: &Instance, args: &[&str]) -> Value {
    let args = [&["--output", "json"], args].concat();
    parse(&args, &node.roost(&args).await.unwrap())
}

async fn fails(node: &Instance, args: &[&str], code: i32) -> String {
    let output = node.roost(args).await.unwrap();
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(code), "{args:?}: {stderr}");
    assert!(output.stdout.is_empty(), "{args:?}");
    stderr
}

#[tokio::test]
#[ignore = "e2e; shows cli.json op.list op.wait vm.protection vm.set vm.delete on fake-x86_64; refuses vm.delete on fake-x86_64"]
async fn commands_print_json_that_parses() {
    let node = node().await;
    let create = ["vm", "create", "web", "--memory", "256M", "--persistent"];
    let vm = json(&node, &create).await;
    let id = vm["metadata"]["id"].as_str().unwrap();
    let operations = json(&node, &["op", "list"]).await;
    let operation = operations["items"][0]["id"].as_str().unwrap();
    for args in [
        &["version"][..],
        &["whoami"],
        &["audit", "--limit", "3"],
        &["access", "effective", "/"],
        &["context", "list"],
        &["fleet", "status"],
        &["fleet", "invite", "list"],
        &["fleet", "relay", "list"],
        &["node", "list"],
        &["node", "show", "attic"],
        &["node", "settings", "attic"],
        &["op", "show", operation],
        &["op", "wait", operation],
        &["vm", "list"],
        &["vm", "show", id],
        &["vm", "create", "db", "--dry-run"],
        &["vm", "set", "web", "--label", "tier=front"],
        &["vm", "restart", "web"],
        &["vm", "stop", "web"],
        // Only a stopped VM can be copied.
        &["vm", "clone", "web", "copy"],
        &["image", "list"],
        &["volume", "list"],
        &["storage", "list"],
        &["access", "project", "list"],
        &["access", "user", "list"],
        &["access", "group", "list"],
        &["access", "role", "list"],
        &["access", "acl", "list"],
        &["access", "token", "list"],
        &["access", "device", "list"],
        &["grant", "list"],
    ] {
        let value = json(&node, args).await;
        assert!(value.is_object(), "{args:?}: {value}");
    }
    let start = json(&node, &["vm", "start", "web", "--no-wait"]).await;
    let done = json(&node, &["op", "wait", start["id"].as_str().unwrap()]).await;
    assert_eq!(done["state"], "succeeded");
    let refused = fails(&node, &["vm", "delete", "web", "--force"], 1).await;
    assert!(refused.contains("protected"), "{refused}");
    json(&node, &["vm", "set", "web", "--protected", "off"]).await;
    json(&node, &["vm", "delete", "web", "--force"]).await;
}

#[tokio::test]
#[ignore = "e2e; shows cli.exit-codes on fake-x86_64; refuses vm.create vm.reset vm.exec on fake-x86_64"]
async fn exit_codes_tell_failures_apart() {
    let mut node = node().await;
    json(&node, &["vm", "create", "web", "--memory", "256M"]).await;
    fails(&node, &["vm", "create", "web"], 1).await;
    fails(&node, &["vm", "create", "web", "--memory", "2"], 2).await;
    fails(&node, &["vm"], 2).await;
    fails(&node, &["login"], 2).await;
    for args in [&["vm", "show", "db"][..], &["vm", "delete", "db"]] {
        fails(&node, args, 4).await;
    }
    let reset = fails(&node, &["vm", "reset", "web"], 1).await;
    assert!(reset.contains("the VMM cannot be reached"), "{reset}");
    // The fake backend has no proxy, so waiting would consume the whole boot grace period.
    let exec = fails(&node, &["vm", "exec", "web", "--no-wait", "true"], 1).await;
    assert!(exec.contains("its proxy does not answer yet"), "{exec}");
    fails(
        &node,
        &["op", "show", "018bcfe5-6800-7000-8000-000000000001"],
        4,
    )
    .await;
    node.stop_daemon().await.unwrap();
    fails(&node, &["vm", "list"], 1).await;
}

/// Passes requests on to roostd and changes the replies as a newer release might.
struct NewerNode {
    runtime: TempDir,
    name: String,
}

impl NewerNode {
    fn start(node: &Instance, change: fn(&mut Value) -> bool) -> Self {
        // Socket paths are limited, so the directory cannot be wherever TMPDIR points.
        let runtime = tempfile::Builder::new()
            .prefix("roost-test-")
            .tempdir_in("/tmp")
            .unwrap();
        let name = node.name().to_string();
        let socket: PathBuf = [runtime.path(), "roost".as_ref(), name.as_ref()]
            .iter()
            .collect();
        fs::create_dir_all(&socket).unwrap();
        let listener = UnixListener::bind(socket.join("api.sock")).unwrap();
        let roostd = node.api_socket();
        std::thread::spawn(move || {
            for client in listener.incoming().map_while(Result::ok) {
                pass_on(client, &roostd, change);
            }
        });
        Self { runtime, name }
    }

    async fn roost(&self, args: &[&str]) -> Output {
        let env = [
            ("ROOST_INSTANCE", OsStr::new(&self.name)),
            ("XDG_RUNTIME_DIR", self.runtime.path().as_os_str()),
        ];
        tokio::process::Command::new(bin("roost"))
            .args(args)
            .env_clear()
            .env("HOME", self.runtime.path())
            .envs(env)
            .output()
            .await
            .unwrap()
    }
}

/// The head of a message, and the body as far as it is known to be complete.
fn read_message(stream: &mut UnixStream) -> Option<(String, Vec<u8>)> {
    const END: &[u8] = b"\r\n\r\n";
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let head_end = bytes.windows(END.len()).position(|window| window == END);
        if let Some(at) = head_end {
            let head = text(&bytes[..at]);
            let length = head.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                let is_length = name.eq_ignore_ascii_case("content-length");
                is_length.then(|| value.trim().parse::<usize>().unwrap())
            });
            let body = &bytes[at + END.len()..];
            if body.len() >= length.unwrap_or(0) {
                return Some((head, body.to_vec()));
            }
        }
        match stream.read(&mut buffer).unwrap_or(0) {
            0 => return None,
            read => bytes.extend_from_slice(&buffer[..read]),
        }
    }
}

/// `None` when the client sent nothing more or the reply is to be lost.
fn pass_on(mut client: UnixStream, roostd: &Path, change: fn(&mut Value) -> bool) -> Option<()> {
    let (head, body) = read_message(&mut client)?;
    let mut server = UnixStream::connect(roostd).unwrap();
    write!(server, "{head}\r\n\r\n").unwrap();
    server.write_all(&body).unwrap();
    let (head, body) = read_message(&mut server)?;
    let mut value: Value = serde_json::from_slice(&body).unwrap();
    if !change(&mut value) {
        return None;
    }
    let body = value.to_string();
    let head: Vec<_> = head
        .lines()
        .filter(|line| !line.to_ascii_lowercase().starts_with("content-length"))
        .collect();
    let (head, length) = (head.join("\r\n"), body.len());
    write!(
        client,
        "{head}\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}"
    )
    .ok()
}

#[tokio::test]
#[ignore = "e2e; shows cli.compatibility cli.json vm.show on fake-x86_64"]
async fn a_newer_node_is_understood() {
    let node = node().await;
    let vm = json(&node, &["vm", "create", "web", "--memory", "256M"]).await;
    let newer = NewerNode::start(&node, |vm| {
        vm["status"]["phase"] = "teleporting".into();
        vm["status"]["mood"] = json!({ "colour": "blue" });
        vm["metadata"]["zodiac"] = "aries".into();
        vm["spec"]["hologram"] = json!([1, 2]);
        true
    });
    let args = ["--output", "json", "vm", "show", "web"];
    let shown = parse(&args, &newer.roost(&args).await);
    assert_eq!(shown["status"]["phase"], "unknown");
    assert_eq!(shown["metadata"]["id"], vm["metadata"]["id"]);
    let table = newer.roost(&["vm", "show", "web"]).await;
    assert!(table.status.success(), "{}", text(&table.stderr));
    assert!(text(&table.stdout).contains("unknown"));
}

#[tokio::test]
#[ignore = "e2e; shows cli.exit-codes op.list op.wait vm.stop on fake-x86_64"]
async fn a_lost_reply_leaves_the_outcome_open() {
    let node = node().await;
    json(&node, &["vm", "create", "web", "--memory", "256M"]).await;
    let forgetful = NewerNode::start(&node, |_| false);
    let output = forgetful.roost(&["vm", "stop", "web"]).await;
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(5), "{stderr}");
    assert!(stderr.contains("it may have worked"), "{stderr}");
    // And it had: roostd got the request.
    let operations = json(&node, &["op", "list"]).await;
    let operations = operations["items"].as_array().unwrap();
    let stop = operations
        .iter()
        .find(|operation| operation["kind"] == "stop");
    json(
        &node,
        &["op", "wait", stop.unwrap()["id"].as_str().unwrap()],
    )
    .await;
    let vm = json(&node, &["vm", "show", "web"]).await;
    assert_eq!(vm["status"]["phase"], "stopped");
}
