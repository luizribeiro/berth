use super::*;
use rustix::process::{Pid, Signal, kill_process};
use std::{collections::BTreeMap, process::Child, thread};

pub(super) struct Fleet<'a> {
    pub(super) home: &'a Lab,
    context: String,
    via: &'a str,
    peer: &'a str,
    joined: Value,
}

impl<'a> Fleet<'a> {
    pub(super) fn join(home: &'a Lab, away: &Lab, via: &'a str, peer: &'a str) -> Self {
        let claim = home.cli(&["fleet", "init", "--user", "test", "--device", "laptop"]);
        let invite = home.cli(&["fleet", "invite", "node"]);
        let joined = away.input(
            &["fleet", "join", "-", "--name", peer],
            invite["token"].as_str().unwrap(),
        );
        assert_eq!(joined["id"], claim["fleet"]);
        Self {
            home,
            context: claim["context"].as_str().unwrap().to_owned(),
            via,
            peer,
            joined: joined["node"].clone(),
        }
    }

    pub(super) fn prefix(&self) -> [&str; 4] {
        ["--context", &self.context, "--via", self.via]
    }

    pub(super) fn cli(&self, args: &[&str]) -> Value {
        self.home.cli(&[&self.prefix()[..], args].concat())
    }

    pub(super) fn input(&self, args: &[&str], data: &Value) -> Value {
        self.home
            .input(&[&self.prefix()[..], args].concat(), &data.to_string())
    }

    pub(super) fn output(&self, args: &[&str], data: Option<&str>) -> Output {
        self.home.output(&[&self.prefix()[..], args].concat(), data)
    }

    pub(super) fn blocked(&self, args: &[&str], data: Option<&str>) -> Value {
        let out = self.output(args, data);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    pub(super) fn refusal(&self, args: &[&str]) -> String {
        let out = self.output(args, None);
        assert!(
            out.status.code().is_some_and(|code| code > 0),
            "{args:?}: {out:?}"
        );
        String::from_utf8(out.stderr).unwrap()
    }

    pub(super) fn online(&self) -> BTreeMap<String, Value> {
        // Membership and the signed live offers can arrive separately.
        wait_for(|| {
            let out = self.output(&["node", "list"], None);
            if !out.status.success() {
                return None;
            }
            let report: Value = serde_json::from_slice(&out.stdout).unwrap();
            let nodes: BTreeMap<_, _> = report["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|node| {
                    (
                        node["metadata"]["name"].as_str().unwrap().to_owned(),
                        node["status"].clone(),
                    )
                })
                .collect();
            for name in [self.via, self.peer] {
                let node = nodes.get(name)?;
                if node["online"] != true || node["offers"].as_array()?.is_empty() {
                    return None;
                }
            }
            assert_eq!(nodes.len(), 2);
            assert_eq!(nodes[self.peer]["id"], self.joined);
            Some(nodes)
        })
    }

    fn plan(&self, spec: &Value, blocked: bool) -> Value {
        let args = ["vm", "create", "--file", "-", "--dry-run"];
        let mut plan = if blocked {
            self.blocked(&args, Some(&spec.to_string()))
        } else {
            self.input(&args, spec)
        };
        plan["decision"].take()
    }
}

// The simulated home node needs a private foreground daemon.
struct Foreground {
    lab: Lab,
    child: Child,
}

impl Foreground {
    fn start(name: &str, backend: &str) -> Self {
        let mut lab = Lab::new(name);
        lab.loopback(name);
        if backend == "fake" {
            lab.env.remove("ROOST_BUNDLE");
        }
        let child = lab
            .command(bin("roostd"))
            .args(["--backend", backend])
            .spawn()
            .unwrap();
        let mut node = Self { lab, child };
        wait_for(|| {
            assert!(
                node.child.try_wait().unwrap().is_none(),
                "failed starting {name}"
            );
            node.lab
                .output(&["node", "list"], None)
                .status
                .success()
                .then_some(())
        });
        node
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let pid = Pid::from_raw(self.child.id().try_into().unwrap()).unwrap();
            let _ = kill_process(pid, Signal::TERM);
            let end = Instant::now() + Duration::from_secs(10);
            while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < end {
                thread::sleep(Duration::from_millis(100));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
fn foreground_cleanup_preserves_the_original_failure() {
    let lab = Lab::with_bundle("test", "/unused".into());
    let home = lab.home.clone();
    let invalid = lab.state.join("vm/invalid/runner.plist");
    fs::create_dir_all(invalid.parent().unwrap()).unwrap();
    fs::write(&invalid, "invalid").unwrap();
    let mut child = lab
        .command(std::env::current_exe().unwrap())
        .arg("--list")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    assert!(child.wait().unwrap().success());
    let failure = std::panic::catch_unwind(move || {
        let _node = Foreground { lab, child };
        std::panic::resume_unwind(Box::new("fleet assertion"));
    });
    let retained = invalid.is_file();
    if retained {
        fs::remove_dir_all(home).unwrap();
    }
    assert!(retained);
    assert_eq!(
        *failure.unwrap_err().downcast::<&str>().unwrap(),
        "fleet assertion"
    );
}

fn signed_lifecycle(fleet: &Fleet<'_>, node_id: &Value) {
    let started = fleet.cli(&["vm", "start", "direct"]);
    let uid = started["metadata"]["id"].as_str().unwrap();
    let running = super::client::started_vm(uid, &started, None, || {
        fleet.cli(&["vm", "show", "direct"])
    })["status"]
        .take();
    assert_eq!(&running["node"]["id"], node_id);
    let serial = running["disks"][0]["serial"].as_str().unwrap();
    let marker = format!("ROOST READY arch=aarch64 serial={serial} mac=none ip=none");
    wait_for(|| {
        let log = fleet.output(&["vm", "log", "direct"], None);
        if log.status.code() == Some(1) {
            assert!(
                String::from_utf8_lossy(&log.stderr)
                    .contains("the VM has shown nothing on its console since the node booted"),
                "{log:?}"
            );
            return None;
        }
        let log: Value = serde_json::from_str(&ok(log)).unwrap();
        (log["incarnation"] == running["incarnation"]
            && log["text"].as_str().unwrap().contains(&marker))
        .then_some(())
    });
    for (action, phase) in [("pause", "paused"), ("resume", "running")] {
        let op = fleet.cli(&["vm", action, "direct"]);
        assert_eq!(op["vm"], uid);
        assert_eq!(&op["node"], node_id);
        assert_eq!(op["kind"], action);
        assert_eq!(op["state"], "succeeded");
        assert!(op["error"].is_null());
        let observed = &fleet.cli(&["vm", "show", "direct"])["status"];
        assert_eq!(observed["phase"], phase);
        assert_eq!(observed["desiredPower"], "running");
        assert!(observed["lock"].is_null());
        for key in ["incarnation", "node", "abi", "disks"] {
            assert_eq!(observed[key], running[key]);
        }
    }
    fleet.cli(&["vm", "stop", "direct", "--grace", "10s"]);
    let stopped = &fleet.cli(&["vm", "show", "direct"])["status"];
    assert_eq!(stopped["phase"], "stopped");
    assert_eq!(stopped["lastStop"]["reason"], "requested");
    assert!(
        fleet.cli(&["vm", "log", "direct"])["text"]
            .as_str()
            .unwrap()
            .contains("ROOST POWER BUTTON")
    );
}

fn check_refusal(fleet: &Fleet<'_>, name: &str, destination: &str, reasons: &[&str]) {
    let before = fleet.cli(&["vm", "show", name]);
    let preview = fleet.blocked(
        &["vm", "move", name, "--to", destination, "--dry-run"],
        None,
    );
    assert_eq!(preview["complete"], false);
    let blockers = preview["blockers"].as_array().unwrap();
    let blocker = blockers
        .iter()
        .filter_map(Value::as_str)
        .find(|b| b.contains("incompatible backends"))
        .unwrap();
    assert!(
        blocker.contains("vz") && blocker.contains("fake"),
        "{blocker}"
    );
    let reason = reasons
        .iter()
        .find(|&&r| blockers.iter().any(|b| b.as_str().unwrap().contains(r)))
        .unwrap();
    let error = fleet.refusal(&["vm", "move", name, "--to", destination]);
    assert!(
        error.contains(blocker) && error.contains(*reason),
        "{error}"
    );
    let after = fleet.cli(&["vm", "show", name]);
    assert_eq!(after["metadata"]["id"], before["metadata"]["id"]);
    for key in ["node", "abi", "disks"] {
        assert_eq!(after["status"][key], before["status"][key]);
    }
    assert_eq!(after["status"]["phase"], "stopped");
    assert!(after["status"]["lock"].is_null());
}

fn rejected(plan: &Value, name: &str) -> String {
    plan["rejected"]
        .as_array()
        .unwrap()
        .iter()
        .find(|candidate| candidate["name"] == name)
        .unwrap()["reasons"]
        .to_string()
}

fn restrictions(fleet: &Fleet<'_>, linux: &Value, nested: bool) {
    let mut spec = linux.clone();
    spec["cpu"] = json!({"nested":true,"vcpus":2});
    let plan = fleet.plan(&spec, !nested);
    let chosen = plan["chosen"].as_array().unwrap();
    if nested {
        assert_eq!(chosen.len(), 1);
        assert_eq!(chosen[0]["name"], "arm");
    } else {
        assert!(chosen.is_empty());
        assert!(rejected(&plan, "arm").contains("cpu.nested"));
    }
    let mut spec = linux.clone();
    spec["arch"] = json!("x86_64");
    let plan = fleet.plan(&spec, true);
    assert!(plan["chosen"].as_array().unwrap().is_empty());
    assert_eq!(plan["rejected"].as_array().unwrap().len(), 2);
    for name in ["home", "arm"] {
        let reason = rejected(&plan, name);
        assert!(
            reason.contains("x86_64") && reason.contains("aarch64"),
            "{reason}"
        );
    }
    let mut spec = linux.clone();
    spec["nics"] = json!({"lan":{"reach":"lan"}});
    assert!(rejected(&fleet.plan(&spec, true), "arm").contains("nics.lan.reach"));
}

#[test]
#[ignore = "e2e; shows fleet.join placement.plan vm.create vm.start vm.pause vm.resume vm.stop stop.acpi on vz-arm64; refuses boot.order on vz-arm64; refuses vm.move vm.move.preflight on vz-arm64>fake-arm64 fake-arm64>vz-arm64"]
fn signed_placement_and_power_across_mixed_nodes() {
    let home = Foreground::start("home", "fake");
    let arm = Foreground::start("arm", "vz");
    let fleet = Fleet::join(&home.lab, &arm.lab, "home", "arm");
    let nodes = fleet.online();
    let vz = &nodes["arm"];
    assert_eq!(vz["hostOs"], "macos");
    assert_eq!(vz["arch"], "aarch64");
    assert_eq!(vz["guestReach"], json!(["all"]));
    let offers = vz["offers"].as_array().unwrap();
    assert_eq!(offers.len(), 1);
    assert_eq!(offers[0]["backend"], "vz");
    assert_eq!(offers[0]["arch"], "aarch64");
    let caps = offers[0]["caps"].as_array().unwrap();
    let has = |key: &str| caps.iter().any(|cap| cap == key);
    for key in [
        "boot.direct-kernel",
        "boot.uefi",
        "nvram.persistent",
        "console.serial",
        "abi.disk-serial",
        "guest-channel.vsock",
        "cpu.nested-off",
    ] {
        assert!(has(key), "missing {key}");
    }
    assert!(!has("boot.order"));
    let mut ordered = json!({"arch":"aarch64","memory":{"mib":512},"disks":{"data":{"source":"blank","size":1}},"nics":{},"runStrategy":"halted","persistent":true,"protected":false});
    let mut linux = ordered.clone();
    linux["firmware"] = json!({"kind":"linux"});
    linux["runStrategy"] = json!("manual");
    ordered["disks"]["data"]["bootOrder"] = json!(1);
    for (spec, name, target, backend, reject, field) in [
        (&linux, "direct", "arm", "vz", "home", "firmware.kind"),
        (
            &ordered,
            "firmware",
            "home",
            "fake",
            "arm",
            "disks.data.bootOrder",
        ),
    ] {
        let decision = fleet.plan(spec, false);
        assert_eq!(decision["chosen"].as_array().unwrap().len(), 1);
        assert_eq!(decision["chosen"][0]["name"], target);
        assert_eq!(decision["rejected"].as_array().unwrap().len(), 1);
        assert!(rejected(&decision, reject).contains(field), "{decision}");
        let created = fleet.input(&["vm", "create", name, "--file", "-"], spec);
        let status = &created["status"];
        assert_eq!(status["node"]["name"], target);
        assert_eq!(status["abi"]["backend"], backend);
        assert_eq!(status["phase"], "stopped");
        assert!(status["incarnation"].is_null());
    }
    signed_lifecycle(&fleet, &vz["id"]);
    restrictions(&fleet, &linux, has("cpu.nested"));
    check_refusal(&fleet, "direct", "home", &["machine identifier"]);
    check_refusal(
        &fleet,
        "firmware",
        "arm",
        &[
            "moving a VM to a VZ node",
            "macOS transfers require an explicit backend and fresh EFI",
            "the macOS archive helper is unavailable",
        ],
    );
    for (lab, name) in [(&arm.lab, "direct"), (&home.lab, "firmware")] {
        let vm = fleet.cli(&["vm", "show", name]);
        let uid = vm["metadata"]["id"].as_str().unwrap();
        let directory = lab.state.join("vm").join(uid);
        let plist = directory.join("runner.plist");
        let job = plist.exists().then(|| lab.job(&plist));
        fleet.cli(&["vm", "delete", uid, "--force"]);
        assert!(!directory.exists());
        if let Some(target) = job {
            lab.wait_unloaded(&target);
        }
    }
}
