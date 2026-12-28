//! Whether a VM really gets the part of busy CPUs that its weight gives it.
//! fixtures: debian-cloud-image
#![allow(clippy::unwrap_used)]

mod common;

use std::{path::PathBuf, process::Command, time::Duration};

use roost_api::{NoBody, NoPath, ProjectQuery, Vm, ops};
use roost_e2e::{Instance, Target, fixture};
use roost_types::VmId;
use serde_json::json;

use common::{leaves_nothing, ok, read, spec_file, start};

/// At every boot the guest begins to use all of its CPU, and never ends.
const BUSY: &str = "#cloud-config\nbootcmd:\n- |\n  \
    (while :; do :; done) &\n  \
    echo 'the guest is busy.' > /dev/ttyS0\n";

struct Guest {
    /// The control group of its VMM.
    group: PathBuf,
}

impl Guest {
    async fn start(node: &Instance, name: &str, options: &[&str]) -> Self {
        let spec = json!({
            "protected": false,
            "cpu": { "vcpus": 1 },
            // The guest needs its only CPU for what is measured.
            "agent": { "install": "off" },
            "cloudInit": { "hostname": name, "userData": BUSY },
        });
        let file = spec_file(node, name, &spec);
        let create = [
            "vm", "create", "--image", "debian", "--memory", "512M", "--file", &file,
        ];
        let vm: Vm = read(node, &[&create[..], options, &[name]].concat()).await;
        let id = vm.metadata.id.parse().unwrap();
        node.wait_console(&id, "the guest is busy.").await.unwrap();
        let unit = format!("roost-{}-vm@{id}.service", node.name());
        let show = ["--user", "show", "--property=ControlGroup", "--value"];
        let group = Command::new("systemctl").args(show).arg(&unit).output();
        let group = String::from_utf8(group.unwrap().stdout).unwrap();
        let group = group.trim().strip_prefix('/').unwrap();
        Self {
            group: PathBuf::from("/sys/fs/cgroup").join(group),
        }
    }

    /// Lets it use only this CPU, so that it has to share it.
    fn keep_on(&self, cpu: &str) {
        let programs = std::fs::read_to_string(self.group.join("cgroup.procs")).unwrap();
        for program in programs.lines() {
            let set = ["--all-tasks", "--cpu-list", "--pid", cpu, program];
            let done = Command::new("taskset").args(set).output().unwrap();
            let complaint = String::from_utf8_lossy(&done.stderr);
            assert!(done.status.success(), "{complaint}");
        }
    }

    /// The time that it has had on CPUs so far, in microseconds.
    fn used(&self) -> f64 {
        let text = std::fs::read_to_string(self.group.join("cpu.stat")).unwrap();
        let used = text
            .lines()
            .find_map(|line| line.strip_prefix("usage_usec "));
        used.unwrap().parse().unwrap()
    }

    async fn check_telemetry(&self, node: &Instance, vm: &Vm) {
        let id: VmId = vm.metadata.id.parse().unwrap();
        let client = node.client().await.unwrap();
        let before = self.used();
        let sample = client
            .call(
                &ops::TELEMETRY_LIST,
                NoPath {},
                ProjectQuery::default(),
                NoBody,
            )
            .await
            .unwrap();
        let after = self.used();
        assert_eq!(Some(sample.runs[&id]), vm.status.incarnation);
        let usage = &sample.vms[&id];
        let cpu = usage.cpu_usec.unwrap() as f64;
        assert!(
            (before..=after).contains(&cpu),
            "{before} <= {cpu} <= {after}"
        );
        if self.group.join("memory.current").exists() {
            assert!(usage.memory_bytes.is_some_and(|n| n > 0));
        }
        if !self.group.join("io.stat").exists() {
            assert_eq!((usage.read_bytes, usage.write_bytes), (None, None));
        }
    }
}

/// How much more the first one gets than the second.
async fn ratio(one: &Guest, other: &Guest) -> f64 {
    let before = (one.used(), other.used());
    tokio::time::sleep(Duration::from_secs(8)).await;
    (one.used() - before.0) / (other.used() - before.1)
}

#[tokio::test]
#[ignore = "e2e; shows cpu.weight telemetry.list vm.set on kvm-x86_64"]
async fn guest_debian_gets_more_of_a_busy_cpu_with_a_higher_weight() {
    let node = start(Target::Qemu).await;
    let image = fixture("debian-cloud-image");
    let image = image.to_str().unwrap();
    let import = ["image", "import", "debian", image, "--format", "qcow2"];
    ok(&node, &import).await;
    let first = Guest::start(&node, "first", &[]).await;
    let second = Guest::start(&node, "second", &["--cpu-weight", "300"]).await;
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let mut lines = status.lines();
    let mine = lines.find_map(|line| line.strip_prefix("Cpus_allowed_list:"));
    let last = mine.unwrap().trim().rsplit([',', '-']).next();
    for guest in [&first, &second] {
        guest.keep_on(last.unwrap());
    }
    let more = ratio(&second, &first).await;
    assert!((2.0..4.5).contains(&more), "{more} instead of 3");

    // Neither of them restarts.
    ok(&node, &["vm", "set", "first", "--cpu-weight", "900"]).await;
    let changed: Vm = read(&node, &["vm", "show", "first"]).await;
    assert_eq!(changed.status.pending_restart, Vec::<String>::new());
    assert_eq!(changed.status.conditions, []);
    first.check_telemetry(&node, &changed).await;
    let more = ratio(&first, &second).await;
    assert!((2.0..4.5).contains(&more), "{more} instead of 3");
    ok(&node, &["vm", "set", "first", "--cpu-weight", "100"]).await;
    let more = ratio(&second, &first).await;
    assert!((2.0..4.5).contains(&more), "{more} instead of 3");

    for name in ["first", "second"] {
        ok(&node, &["vm", "delete", name, "--force"]).await;
    }
    leaves_nothing(node).await;
}
