//! `roost local` and `roostd user` share one systemd user service.
//!
//! fixtures: debian-cloud-image
#![allow(clippy::unwrap_used)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

use roost_e2e::{bin, bundle, fixture};
use serde_json::Value;
use tempfile::TempDir;

/// For a guest that boots or shuts down.
const GUEST: Duration = Duration::from_secs(180);

struct Session {
    name: String,
    root: TempDir,
    runtime: PathBuf,
}

impl Session {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        // `scripts/e2e-gc` finds what a killed test left behind by this name and the file below.
        let name = format!("roost-test-{:x}u{next}", std::process::id());
        let root = tempfile::Builder::new()
            .prefix(&name)
            .rand_bytes(0)
            .tempdir_in("/tmp")
            .unwrap();
        fs::create_dir(root.path().join("state")).unwrap();
        let owner = root.path().join("state/owner.pid");
        fs::write(owner, std::process::id().to_string()).unwrap();
        Self {
            name,
            root,
            // The user's systemd only looks for units here.
            runtime: std::env::var_os("XDG_RUNTIME_DIR").unwrap().into(),
        }
    }

    fn command(&self, program: impl AsRef<Path>) -> Command {
        let mut command = Command::new(program.as_ref());
        // A developer may have a different release of roostd installed.
        let programs = bin("roostd").parent().unwrap().to_owned();
        let path = std::env::var_os("PATH").unwrap();
        let path = std::iter::once(programs).chain(std::env::split_paths(&path));
        command
            .env_clear()
            .env("PATH", std::env::join_paths(path).unwrap())
            .env("HOME", self.root.path())
            .env("XDG_STATE_HOME", self.root.path().join("state"))
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("ROOST_INSTANCE", &self.name)
            .env("ROOST_BUNDLE", bundle());
        command
    }

    fn run(&self, program: impl AsRef<Path>, args: &[&str]) -> Output {
        self.command(program).args(args).output().unwrap()
    }

    fn user(&self, args: &[&str]) -> String {
        ok(args, self.run(bin("roostd"), &[&["user"], args].concat()))
    }

    fn roost(&self, args: &[&str]) -> String {
        ok(args, self.run(bin("roost"), args))
    }

    fn json(&self, args: &[&str]) -> Value {
        let args = [&["--output", "json"], args].concat();
        serde_json::from_str(&self.roost(&args)).unwrap()
    }

    fn systemctl(&self, args: &[&str]) -> String {
        ok(args, self.run("systemctl", &[&["--user"], args].concat()))
    }

    /// Changes with every start of the unit. Empty before the first.
    fn invocation(&self, unit: &str) -> String {
        let shown = self.systemctl(&["show", "--property=InvocationID", "--value", unit]);
        shown.trim().to_owned()
    }

    fn is_active(&self, unit: &str) -> bool {
        let args = ["--user", "is-active", "--quiet", unit];
        self.run("systemctl", &args).status.success()
    }

    fn daemon(&self) -> String {
        format!("roostd-{}.service", self.name)
    }

    fn state(&self) -> PathBuf {
        self.root.path().join("state/roost").join(&self.name)
    }

    /// Everything of this instance outside its state, which is in a directory of the test.
    fn left_in_runtime(&self) -> Vec<PathBuf> {
        let mut left: Vec<_> = fs::read_dir(self.runtime.join("systemd/user"))
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().contains(&self.name))
            .collect();
        let own = self.runtime.join("roost").join(&self.name);
        left.extend(own.exists().then_some(own));
        left
    }

    fn units(&self) -> String {
        let pattern = format!("roost*{}*", self.name);
        self.systemctl(&["list-units", "--all", "--plain", "--no-legend", &pattern])
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let args = ["user", "down", "--stop-vms", "--purge"];
        let down = self.run(bin("roostd"), &args);
        if std::thread::panicking() {
            let journal = ["--user", "--no-pager", "--lines=200", "--unit"];
            let units = format!("roost*{}*", self.name);
            let journal = self.run("journalctl", &[&journal[..], &[&units]].concat());
            eprintln!("{}", String::from_utf8_lossy(&journal.stdout));
        } else {
            ok(&args, down);
        }
    }
}

fn ok(args: &[&str], output: Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{args:?}: {stderr}");
    String::from_utf8(output.stdout).unwrap()
}

fn wait(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < GUEST, "gave up waiting until {what}");
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The links that keep Nix from deleting `path`.
fn gc_roots(path: &Path) -> String {
    let args = ["--query", "--roots", path.to_str().unwrap()];
    let output = Command::new("nix-store").args(args).output().unwrap();
    ok(&args, output)
}

#[test]
#[ignore = "e2e; shows local.start local.status local.stop roostd.user.up roostd.user.down roostd.user.status on any when roost-bundle"]
fn an_instance_comes_up_once_and_goes_without_a_trace() {
    let session = Session::new();
    let said = session.user(&["up"]);
    assert!(said.contains(&format!("roost --instance {} vm list", session.name)));
    assert!(session.is_active(&session.daemon()));
    session.roost(&["vm", "list"]);

    let bundle = fs::canonicalize(bundle()).unwrap();
    let state = session.state();
    let state = state.to_str().unwrap();
    assert!(gc_roots(&bundle).contains(state));

    let running = session.invocation(&session.daemon());
    session.roost(&["local", "start", "--instance", &session.name]);
    assert_eq!(session.invocation(&session.daemon()), running);
    let status = session.user(&["status"]);
    assert!(status.starts_with(&format!("{}: running", session.daemon())));
    let reported = session.json(&["local", "status"]);
    assert_eq!(reported["instance"], session.name);
    assert_eq!(reported["running"], true);

    session.roost(&["local", "stop", "--instance", &session.name]);
    assert!(!session.is_active(&session.daemon()));
    assert!(session.state().exists());
    session.user(&["down", "--purge"]);
    assert_eq!(session.left_in_runtime(), Vec::<PathBuf>::new());
    assert_eq!(session.units(), "");
    assert!(!session.state().exists());
    assert!(!gc_roots(&bundle).contains(state));
}

#[test]
#[ignore = "e2e; shows roostd.user.up roostd.user.down lifecycle.readopt on kvm-x86_64; refuses roostd.user.down on kvm-x86_64"]
fn a_vm_runs_stops_and_starts_without_roostd() {
    let session = Session::new();
    session.user(&["up"]);
    let image = fixture("debian-cloud-image");
    let image = image.to_str().unwrap();
    session.roost(&["image", "import", "debian", image, "--format", "qcow2"]);
    let create = ["vm", "create", "web", "--image", "debian", "--memory", "1G"];
    session.roost(&create);
    let vm = session.json(&["vm", "show", "web"]);
    let id = vm["metadata"]["id"].as_str().unwrap();
    let unit = format!("roost-{}-vm@{id}.service", session.name);
    let first = session.invocation(&unit);
    assert!(session.is_active(&unit) && !first.is_empty());

    let refused = session.run(bin("roostd"), &["user", "down", "--purge"]);
    assert!(!refused.status.success());
    assert!(session.is_active(&session.daemon()));

    let said = session.user(&["down"]);
    assert!(said.contains("1 VMs keep running"), "{said}");
    assert!(!session.is_active(&session.daemon()));
    assert_eq!(session.invocation(&unit), first);
    assert!(session.is_active(&unit));

    session.systemctl(&["stop", &unit]);
    assert!(!session.is_active(&unit));
    session.systemctl(&["start", &unit]);
    let second = session.invocation(&unit);
    assert_ne!(second, first);

    // roostd takes over what it finds, and starts nothing twice.
    session.user(&["up"]);
    wait("roostd reports the VM", || {
        session.json(&["vm", "show", "web"])["status"]["phase"] == "running"
    });
    assert_eq!(session.invocation(&unit), second);

    session.user(&["down", "--stop-vms", "--purge"]);
    assert_eq!(session.left_in_runtime(), Vec::<PathBuf>::new());
    assert_eq!(session.units(), "");
}
