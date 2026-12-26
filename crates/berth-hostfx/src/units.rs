use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
    sync::{Mutex, MutexGuard, PoisonError},
};

use berth_privd_proto::ActiveState;
use berth_types::VmId;

use crate::{HostError, Paths, error::Context};

/// The template units that make up one VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnitKind {
    Vmm,
    Proxy,
    Net,
}

impl UnitKind {
    pub const ALL: [Self; 3] = [Self::Vmm, Self::Proxy, Self::Net];

    const fn stem(self) -> &'static str {
        match self {
            Self::Vmm => "vm",
            Self::Proxy => "vmm-proxy",
            Self::Net => "net",
        }
    }

    pub fn name(self, paths: &Paths, vm: &VmId) -> String {
        format!("{}-{}@{vm}.service", paths.unit_prefix(), self.stem())
    }

    /// The unit file that every VM shares. `%i` in its text is the VM's id.
    pub fn template(self, paths: &Paths) -> String {
        format!("{}-{}@.service", paths.unit_prefix(), self.stem())
    }

    /// `None` for units of something else, or of another instance.
    pub fn parse(paths: &Paths, unit: &str) -> Option<(Self, VmId)> {
        let rest = unit
            .strip_prefix(&paths.unit_prefix())?
            .strip_prefix('-')?
            .strip_suffix(".service")?;
        let (stem, vm) = rest.split_once('@')?;
        let kind = Self::ALL.into_iter().find(|kind| kind.stem() == stem)?;
        Some((kind, vm.parse().ok()?))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawUnit {
    pub name: String,
    pub active: ActiveState,
    pub invocation: String,
}

/// `start` and `stop` return once the change is queued.
pub trait UnitManager: Send + Sync {
    fn start(&self, unit: &str) -> Result<(), HostError>;
    /// Returns once the unit is up, and fails if it cannot come up.
    fn start_and_wait(&self, unit: &str) -> Result<(), HostError>;
    /// The same for a unit that may be running from an older file.
    fn restart_and_wait(&self, unit: &str) -> Result<(), HostError>;
    fn stop(&self, unit: &str) -> Result<(), HostError>;
    /// SIGKILL to every process of the unit.
    fn kill(&self, unit: &str) -> Result<(), HostError>;
    fn reset_failed(&self, unit: &str) -> Result<(), HostError>;
    /// The loaded units that match a glob. A unit that never ran, or that is long gone, is absent.
    fn states(&self, pattern: &str) -> Result<Vec<RawUnit>, HostError>;
    /// Makes changed unit files known.
    fn reload(&self) -> Result<(), HostError>;
    /// Whether `CPUWeight=` has an effect.
    fn weighs_cpus(&self) -> bool;
}

/// Runs `systemctl` with fixed arguments and never through a shell.
#[derive(Clone, Debug)]
pub struct Systemctl {
    pub user: bool,
    pub bin: PathBuf,
}

impl Systemctl {
    fn run(&self, args: &[&str]) -> Result<String, HostError> {
        let output = Command::new(&self.bin)
            .args(self.user.then_some("--user"))
            .args(["--no-ask-password", "--no-pager"])
            .args(args)
            .output()
            .context("running", self.bin.display())?;
        if !output.status.success() {
            return Err(HostError::Program {
                program: format!("systemctl {}", args.join(" ")),
                detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

impl UnitManager for Systemctl {
    fn start(&self, unit: &str) -> Result<(), HostError> {
        self.run(&["start", "--no-block", "--", unit]).map(|_| ())
    }

    fn start_and_wait(&self, unit: &str) -> Result<(), HostError> {
        self.run(&["start", "--", unit]).map(|_| ())
    }

    fn restart_and_wait(&self, unit: &str) -> Result<(), HostError> {
        self.run(&["restart", "--", unit]).map(|_| ())
    }

    fn stop(&self, unit: &str) -> Result<(), HostError> {
        self.run(&["stop", "--no-block", "--", unit]).map(|_| ())
    }

    fn kill(&self, unit: &str) -> Result<(), HostError> {
        self.run(&["kill", "--signal=SIGKILL", "--", unit])
            .map(|_| ())
    }

    fn reset_failed(&self, unit: &str) -> Result<(), HostError> {
        self.run(&["reset-failed", "--", unit]).map(|_| ())
    }

    fn states(&self, pattern: &str) -> Result<Vec<RawUnit>, HostError> {
        let properties = "--property=Id,ActiveState,Job,InvocationID";
        self.run(&["show", properties, "--", pattern])
            .map(|output| parse_show(&output))
    }

    fn reload(&self) -> Result<(), HostError> {
        self.run(&["daemon-reload"]).map(|_| ())
    }

    /// The kernel can lack the controller, and the systemd of the system can keep it from that of a
    /// user. Both only show in what the control group of the manager has.
    fn weighs_cpus(&self) -> bool {
        let group = self.run(&["show", "--property=ControlGroup", "--value"]);
        let controllers = group.ok().and_then(|group| {
            let group = Path::new("/sys/fs/cgroup").join(group.trim().trim_start_matches('/'));
            std::fs::read_to_string(group.join("cgroup.controllers")).ok()
        });
        controllers.is_some_and(|all| all.split_whitespace().any(|one| one == "cpu"))
    }
}

/// `systemctl show` prints one block of `Key=value` lines for each unit.
fn parse_show(output: &str) -> Vec<RawUnit> {
    output
        .split("\n\n")
        .filter_map(|block| {
            let fields: BTreeMap<&str, &str> = block
                .lines()
                .filter_map(|line| line.split_once('='))
                .collect();
            let waits = fields
                .get("Job")
                .is_some_and(|job| !matches!(*job, "" | "0"));
            let active = match *fields.get("ActiveState")? {
                "active" | "reloading" | "refreshing" => ActiveState::Active,
                "activating" => ActiveState::Activating,
                // Maintenance runs while the unit is stopped and must finish first.
                "deactivating" | "maintenance" => ActiveState::Deactivating,
                // systemd calls it down until everything that it is ordered after has started.
                _ if waits => ActiveState::Activating,
                "failed" => ActiveState::Failed,
                _ => ActiveState::Inactive,
            };
            Some(RawUnit {
                name: (*fields.get("Id")?).to_owned(),
                active,
                invocation: (*fields.get("InvocationID").unwrap_or(&"")).to_owned(),
            })
        })
        .collect()
}

/// Remembers units instead of running them. For tests and for hosts that run no guests.
#[derive(Debug, Default)]
pub struct MemoryUnits {
    inner: Mutex<Memory>,
}

#[derive(Debug, Default)]
struct Memory {
    units: BTreeMap<String, RawUnit>,
    calls: Vec<String>,
    started: u64,
}

impl MemoryUnits {
    fn lock(&self) -> MutexGuard<'_, Memory> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Every call so far, as `verb unit`.
    pub fn calls(&self) -> Vec<String> {
        self.lock().calls.clone()
    }

    /// What systemd would report after the unit changed by itself.
    pub fn set(&self, unit: &str, active: ActiveState) {
        if let Some(unit) = self.lock().units.get_mut(unit) {
            unit.active = active;
        }
    }

    fn call(&self, verb: &str, unit: &str) -> MutexGuard<'_, Memory> {
        let mut memory = self.lock();
        memory
            .calls
            .push(format!("{verb} {unit}").trim_end().to_owned());
        memory
    }
}

impl UnitManager for MemoryUnits {
    fn start(&self, unit: &str) -> Result<(), HostError> {
        let mut memory = self.call("start", unit);
        let running = memory
            .units
            .get(unit)
            .is_some_and(|unit| !unit.active.is_down());
        if !running {
            memory.started += 1;
            let invocation = format!("{:032x}", memory.started);
            memory.units.insert(
                unit.to_owned(),
                RawUnit {
                    name: unit.to_owned(),
                    active: ActiveState::Active,
                    invocation,
                },
            );
        }
        Ok(())
    }

    fn start_and_wait(&self, unit: &str) -> Result<(), HostError> {
        self.start(unit)
    }

    fn restart_and_wait(&self, unit: &str) -> Result<(), HostError> {
        self.stop(unit)?;
        self.start(unit)
    }

    fn stop(&self, unit: &str) -> Result<(), HostError> {
        self.call("stop", unit).units.remove(unit);
        Ok(())
    }

    fn kill(&self, unit: &str) -> Result<(), HostError> {
        self.call("kill", unit).units.remove(unit);
        Ok(())
    }

    fn reset_failed(&self, unit: &str) -> Result<(), HostError> {
        self.call("reset-failed", unit).units.remove(unit);
        Ok(())
    }

    fn states(&self, pattern: &str) -> Result<Vec<RawUnit>, HostError> {
        let memory = self.lock();
        let matches = |name: &str| match pattern.split_once('*') {
            None => name == pattern,
            Some((start, _)) => name.starts_with(start),
        };
        Ok(memory
            .units
            .values()
            .filter(|unit| matches(&unit.name))
            .cloned()
            .collect())
    }

    fn reload(&self) -> Result<(), HostError> {
        drop(self.call("reload", ""));
        Ok(())
    }

    fn weighs_cpus(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use berth_privd_proto::HostMode;
    use berth_types::UnixMillis;

    use super::*;
    use crate::ProcessEnv;

    #[test]
    fn unit_names_lead_back_to_their_vm() {
        let vm = VmId::new(UnixMillis(1), [1; 10]);
        let instance = "test".parse().unwrap();
        let plain = Paths::new(HostMode::System, None, &ProcessEnv).unwrap();
        let named = Paths::new(HostMode::System, Some(&instance), &ProcessEnv).unwrap();
        for kind in UnitKind::ALL {
            for paths in [&plain, &named] {
                let name = kind.name(paths, &vm);
                assert_eq!(UnitKind::parse(paths, &name), Some((kind, vm)));
            }
            assert_eq!(UnitKind::parse(&plain, &kind.name(&named, &vm)), None);
            assert_eq!(UnitKind::parse(&named, &kind.name(&plain, &vm)), None);
        }
        for other in ["berth-vm@x.service", "berth-relay.service", "sshd.service"] {
            assert_eq!(UnitKind::parse(&plain, other), None);
        }
    }

    #[test]
    fn systemctl_output_is_read_by_block() {
        let output = "Id=berth-vm@a.service\nActiveState=active\nJob=\nInvocationID=0123\n\n\
                      InvocationID=\nJob=\nActiveState=failed\nId=berth-net@a.service\n";
        assert_eq!(
            parse_show(output),
            [
                RawUnit {
                    name: "berth-vm@a.service".into(),
                    active: ActiveState::Active,
                    invocation: "0123".into(),
                },
                RawUnit {
                    name: "berth-net@a.service".into(),
                    active: ActiveState::Failed,
                    invocation: String::new(),
                },
            ]
        );
        assert_eq!(parse_show("\n"), []);
    }

    #[test]
    fn a_unit_that_waits_for_its_start_is_not_down() {
        for (state, job, expected) in [
            ("inactive", "", ActiveState::Inactive),
            ("inactive", "0", ActiveState::Inactive),
            ("inactive", "71", ActiveState::Activating),
            ("failed", "71", ActiveState::Activating),
            ("deactivating", "71", ActiveState::Deactivating),
            ("active", "71", ActiveState::Active),
        ] {
            let units = parse_show(&format!("Id=a.service\nActiveState={state}\nJob={job}\n"));
            assert_eq!(units[0].active, expected, "{state} {job}");
        }
    }
}
