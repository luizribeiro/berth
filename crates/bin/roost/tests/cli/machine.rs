//! What a test of this machine's own node needs: a `roostd` that only says what it was asked, and
//! commands without a selector of their own.

use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::Path,
    process::{Output, Stdio},
    time::{Duration, Instant},
};

use serde_json::Value;
use tokio::{io::AsyncWriteExt as _, process::Command};

use crate::server::{Node, isolated};

/// Whether commands that nothing leads elsewhere would reach a daemon of whoever runs the tests.
pub fn has_system_service() -> bool {
    let has = roost_client::has_system_service();
    if has {
        eprintln!("skipped: this machine has a system service");
    }
    has
}

/// The socket of a guest goes before the saved context, and is not the test's own.
pub fn in_a_guest() -> bool {
    let is_guest = Path::new("/run/roost-guest/api.sock").exists();
    if is_guest {
        eprintln!("skipped: this machine is a guest");
    }
    is_guest
}

/// Puts a `roostd` on the PATH of this test, which notes its arguments and then runs `then`.
pub fn fake_roostd(node: &Node, then: &str) {
    fs::create_dir_all(node.path("bin")).unwrap();
    let log = node.path("roostd.log");
    let script = format!("#!/bin/sh\necho \"$*\" >> '{}'\n{then}\n", log.display());
    let program = node.path("bin/roostd");
    fs::write(&program, script).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Lines for [`fake_roostd`] that end once the default instance has its socket, or fail after ten
/// seconds.
pub fn waits_for_node(node: &Node) -> String {
    // The PATH of the script leads to nothing.
    let path = std::env::var_os("PATH").unwrap();
    let sleep = std::env::split_paths(&path)
        .map(|directory| directory.join("sleep"))
        .find(|file| file.is_file())
        .unwrap();
    let socket = node.path("run/roost/default/api.sock");
    format!(
        "n=0\nwhile [ ! -S '{}' ]; do\n  n=$((n+1)); [ $n -le 200 ] || exit 9\n  '{}' 0.05\ndone",
        socket.display(),
        sleep.display()
    )
}

/// The arguments of every run of the fake `roostd`.
pub fn runs(node: &Node) -> Vec<String> {
    let log = fs::read_to_string(node.path("roostd.log")).unwrap_or_default();
    log.lines().map(str::to_owned).collect()
}

pub fn await_run(node: &Node) {
    let start = Instant::now();
    while runs(node).is_empty() {
        assert!(start.elapsed() < Duration::from_secs(10), "no roostd ran");
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn save_current(node: &Node, text: &str) {
    fs::create_dir_all(node.path("config/roost")).unwrap();
    node.write("config/roost/current-context", text);
}

pub fn current(node: &Node) -> Option<String> {
    let text = fs::read_to_string(node.path("config/roost/current-context")).ok()?;
    Some(text.trim().to_owned())
}

/// The program with only these variables to say where it goes.
pub async fn run(node: &Node, args: &[&str], variables: &[(&str, &str)], stdin: &str) -> Output {
    let mut child = Command::from(isolated(node.dir()))
        .args(args)
        .envs(variables.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    // A program that ends early does not read it.
    let _ = child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .await;
    let done = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output());
    done.await.expect("the program does not end").unwrap()
}

/// Returns what it printed and what it said.
pub async fn ok(node: &Node, args: &[&str]) -> (String, String) {
    let output = run(node, args, &[], "").await;
    let [stdout, stderr] =
        [output.stdout, output.stderr].map(|text| String::from_utf8(text).unwrap());
    assert!(output.status.success(), "{args:?}: {stderr}");
    (stdout, stderr)
}

pub async fn fails(node: &Node, args: &[&str], code: i32) -> String {
    let output = run(node, args, &[], "").await;
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(code), "{args:?}: {stderr}");
    stderr
}

pub async fn json(node: &Node, args: &[&str], variables: &[(&str, &str)]) -> Value {
    let args = [&["--output", "json"], args].concat();
    let output = run(node, &args, variables, "").await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{args:?}: {stderr}");
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| panic!("{args:?}: {error}"))
}
