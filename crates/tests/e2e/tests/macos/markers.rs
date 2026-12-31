use super::*;
use roost_api::{Vm, VmLog};
use roost_spec::{RunStrategy, VmPhase};
use roost_types::Incarnation;

pub(super) fn marker() -> String {
    format!("{:032x}", rand::random::<u128>())
}

pub(super) fn id(resource: &Value) -> &str {
    let text = resource["metadata"]["id"].as_str().unwrap();
    assert_eq!(uuid::Uuid::parse_str(text).unwrap().to_string(), text);
    text
}

pub(super) fn refused(lab: &Lab, args: &[&str], reason: &str) {
    let mut command = lab.command(bin("roost"));
    let output = run(command.args(["--timeout", "30s"]).args(args), None);
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{args:?}: {error}");
    assert!(error.contains(reason), "{args:?}: {error}");
}

pub(super) fn log(lab: &Lab, uid: &str) -> Option<VmLog> {
    let output = lab.output(&["vm", "log", uid], None);
    output
        .status
        .success()
        .then(|| serde_json::from_slice(&output.stdout).unwrap())
}

fn ready_log(log: &VmLog, incarnation: Incarnation, ready: &str) -> bool {
    log.incarnation == incarnation && log.text.contains(ready)
}

#[test]
fn a_ready_message_from_a_previous_boot_is_stale() {
    use roost_types::UnixMillis;

    let current = Incarnation::new(UnixMillis(2), [2; 10]);
    let mut log = VmLog {
        incarnation: Incarnation::new(UnixMillis(1), [1; 10]),
        text: "ROOST READY".into(),
    };
    assert!(!ready_log(&log, current, "ROOST READY"));
    log.incarnation = current;
    assert!(ready_log(&log, current, "ROOST READY"));
}

pub(super) struct Guest<'a> {
    pub lab: &'a Lab,
    pub uid: String,
    pub serial: String,
    pub backend: &'a str,
}

impl<'a> Guest<'a> {
    pub(super) fn blank(lab: &'a Lab, backend: &'a str, direct: bool) -> Self {
        let (name, firmware) = if direct {
            ("direct", "linux")
        } else {
            ("arm", "uefi")
        };
        let spec = json!({
            "arch": "aarch64",
            "memory": {"mib": 1024},
            "firmware": {"kind": firmware},
            "disks": {"root": {"source": "blank", "size": 1}},
            "nics": {},
            "agent": {"install": "off"},
            "runStrategy": "manual",
        });
        let created = lab.input(
            &[
                "vm",
                "create",
                name,
                "--persistent",
                "--protected",
                "off",
                "-f",
                "-",
            ],
            &spec.to_string(),
        );
        Self::fresh(lab, backend, &created)
    }

    pub(super) fn created(lab: &'a Lab, backend: &'a str, created: &Value) -> Self {
        let guest = Self {
            lab,
            uid: id(created).to_owned(),
            serial: created["status"]["disks"][0]["serial"]
                .as_str()
                .unwrap()
                .to_owned(),
            backend,
        };
        assert!(!guest.serial.is_empty());
        guest
    }

    pub(super) fn fresh(lab: &'a Lab, backend: &'a str, created: &Value) -> Self {
        let guest = Self::created(lab, backend, created);
        let machine = guest.stopped();
        assert!(machine.status.incarnation.is_none());
        assert!(machine.status.last_stop.is_none());
        guest
    }

    fn check(&self, report: Value, phase: VmPhase) -> Vm {
        let vm: Vm = serde_json::from_value(report).unwrap();
        assert_eq!(vm.metadata.id, self.uid);
        assert_eq!(vm.spec.run_strategy, Some(RunStrategy::Manual));
        assert!(vm.spec.nics.as_ref().is_none_or(|nics| nics.is_empty()));
        assert!(vm.status.nics.is_empty());
        assert!(vm.status.lock.is_none());
        assert!(vm.status.pending_restart.is_empty());
        assert_eq!(vm.status.abi.as_ref().unwrap().backend, self.backend);
        assert_eq!(vm.status.phase, phase);
        assert_eq!(vm.status.disks.len(), 1);
        assert_eq!(vm.status.disks[0].serial, self.serial);
        vm
    }

    pub(super) fn stopped(&self) -> Vm {
        self.check(self.lab.cli(&["vm", "show", &self.uid]), VmPhase::Stopped)
    }

    pub(super) fn boot_shell(&self) -> Incarnation {
        let started = self.lab.cli(&["vm", "start", &self.uid]);
        let current = self.lab.wait_running(&self.uid, &started, None);
        let incarnation = self
            .check(current, VmPhase::Running)
            .status
            .incarnation
            .unwrap();
        let ready = format!(
            "ROOST READY arch=aarch64 serial={} mac=none ip=none",
            self.serial
        );
        wait_for(|| {
            let log = log(self.lab, &self.uid)?;
            ready_log(&log, incarnation, &ready).then_some(())
        });
        incarnation
    }

    pub(super) fn verify_running(&self, incarnation: Incarnation) {
        let vm = self.check(self.lab.cli(&["vm", "show", &self.uid]), VmPhase::Running);
        assert_eq!(vm.status.incarnation, Some(incarnation));
    }

    pub(super) fn identity(&self) -> Vec<u8> {
        match self.backend {
            "vz" => {
                let identity = read_owned(&self.directory().join("vz-machine-id"), 4096);
                assert!(!identity.is_empty());
                identity
            }
            "qemu" => self.uid.as_bytes().to_vec(),
            _ => panic!("unexpected backend"),
        }
    }

    pub(super) fn stop(&self) {
        self.lab.cli(&["vm", "stop", &self.uid, "--grace", "10s"]);
        self.stopped();
    }

    pub(super) fn directory(&self) -> PathBuf {
        self.lab.state.join("vm").join(&self.uid)
    }

    pub(super) fn delete(self, force: bool) {
        let directory = self.directory();
        let runner = directory.join("runner.plist");
        let job = runner.try_exists().unwrap().then(|| self.lab.job(&runner));
        let mut args = vec!["vm", "delete", self.uid.as_str()];
        if force {
            args.push("--force");
        }
        self.lab.cli(&args);
        if let Some(job) = job {
            self.lab.wait_unloaded(&job);
        }
        assert!(!directory.try_exists().unwrap());
        assert!(volume_records(&self.lab.state, &self.uid).is_empty());
    }

    pub(super) fn markers(&self, prior: Option<&str>, save: Option<&str>) {
        // The EFI system partition and partition table occupy the first 97 MiB.
        let mut commands = vec![
            "mount -t efivarfs efivarfs /sys/firmware/efi/efivars".to_owned(),
            "cd /sys/firmware/efi/efivars".into(),
            "v=Roost-910a1156-49d4-42e7-b02b-75229bc19b13".into(),
            "later=Later-910a1156-49d4-42e7-b02b-75229bc19b13".into(),
            "disk() { dd if=/dev/vda bs=1M skip=128 count=1 2>/dev/null | head -c 32; }".into(),
            r#"efi() { dd if="$1" bs=1 skip=4 2>/dev/null; }"#.into(),
            "test ! -e $later".into(),
        ];
        if let Some(before) = prior {
            commands.push(format!(r#"test "$(disk)" = {before}"#));
            commands.push(format!(r#"test "$(efi $v)" = {before}"#));
        } else {
            commands.push("test ! -e $v".into());
        }
        if let Some(value) = save {
            let variable = if prior.is_some() { "$later" } else { "$v" };
            commands.push(format!(r"printf '\007\000\000\000{value}' >{variable}"));
            commands.push(format!(
                "echo {value} | dd of=/dev/vda bs=1M seek=128 conv=notrunc"
            ));
            commands.push("sync".into());
            commands.push(format!(r#"test "$(disk)" = {value}"#));
            commands.push(format!(r#"test "$(efi {variable})" = {value}"#));
        }
        commands.push("echo CHECKED-$(disk)".into());
        let expected = format!("CHECKED-{}", save.or(prior).unwrap());
        self.lab
            .console(&self.uid)
            .send(&commands.join(" && "), &expected);
    }
}
