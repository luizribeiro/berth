use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use roost_privd_proto::ActiveState;
use roost_types::{MiB, VmId};

use crate::{HostError, Paths, error::Context, files};

/// The template units that make up one VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnitKind {
    Vmm,
    Proxy,
    Net,
    /// Reads the disks of a VM that is down.
    Backup,
    /// Writes them.
    Restore,
}

impl UnitKind {
    pub const ALL: [Self; 5] = [
        Self::Vmm,
        Self::Proxy,
        Self::Net,
        Self::Backup,
        Self::Restore,
    ];

    const fn stem(self) -> &'static str {
        match self {
            Self::Vmm => "vm",
            Self::Proxy => "vmm-proxy",
            Self::Net => "net",
            Self::Backup => "backup",
            Self::Restore => "restore",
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
}

/// `start` and `stop` return once the change is queued.
pub trait UnitManager: Send + Sync {
    fn uses_drop_ins(&self) -> bool {
        true
    }
    fn forget(&self, _vm: &VmId) -> Result<(), HostError> {
        Ok(())
    }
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
    fn has_controller(&self, name: &str) -> bool;
    fn enforces_memory_limit(&self, unit: &str, limit: MiB) -> Result<bool, HostError>;
    /// What all processes of a unit use and cannot give back.
    fn memory_in_use(&self, unit: &str) -> Result<MiB, HostError>;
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
        // `show` would tell all of it at once. But it asks for every property of each unit, and for
        // some of them systemd searches the disk, which takes it many milliseconds a unit.
        let list = |what: &[&str]| {
            let form = ["--plain", "--no-legend", "--full", "--", pattern];
            self.run(&[what, &form].concat())
        };
        // Not after the units: one that has started by then has no job any more.
        let jobs = list(&["list-jobs"])?;
        list(&["list-units", "--all"]).map(|units| parse_lists(&units, &jobs))
    }

    fn reload(&self) -> Result<(), HostError> {
        self.run(&["daemon-reload"]).map(|_| ())
    }

    /// The kernel can lack the controller, and the systemd of the system can keep it from that of a
    /// user. Both only show in what the control group of the manager has.
    fn has_controller(&self, name: &str) -> bool {
        let group = self.run(&["show", "--property=ControlGroup", "--value"]);
        let controllers = group.ok().and_then(|group| {
            std::fs::read_to_string(control_group(&group).join("cgroup.controllers")).ok()
        });
        controllers.is_some_and(|all| all.split_whitespace().any(|one| one == name))
    }

    fn enforces_memory_limit(&self, unit: &str, limit: MiB) -> Result<bool, HostError> {
        // An empty slice may not have a cgroup yet, and a parent may disable the controller.
        self.start_and_wait(unit)?;
        let group = self.run(&["show", "--property=ControlGroup", "--value", "--", unit])?;
        if group.trim().is_empty() {
            return Ok(false);
        }
        let path = control_group(&group).join("memory.max");
        let text = files::read_text(&path)?;
        Ok(limit_matches(text.as_deref(), limit))
    }

    fn memory_in_use(&self, unit: &str) -> Result<MiB, HostError> {
        let group = self.run(&["show", "--property=ControlGroup", "--value", "--", unit])?;
        if group.trim().is_empty() {
            return Ok(MiB(0));
        }
        let path = control_group(&group).join("memory.stat");
        let stat = files::read_text(&path)?;
        Ok(stat.as_deref().map_or(MiB(0), used))
    }
}

fn limit_matches(value: Option<&str>, limit: MiB) -> bool {
    let bytes = value.and_then(|text| text.trim().parse::<u64>().ok());
    bytes.is_some() && bytes == limit.checked_bytes()
}

fn control_group(name: &str) -> PathBuf {
    Path::new("/sys/fs/cgroup").join(name.trim().trim_start_matches('/'))
}

/// The kernel takes back what it only keeps of files, and some of its own, before it ends a process.
fn used(stat: &str) -> MiB {
    const STAYS: [&str; 9] = [
        "anon",
        "shmem",
        "kernel_stack",
        "pagetables",
        "sec_pagetables",
        "percpu",
        "sock",
        "vmalloc",
        "slab_unreclaimable",
    ];
    let fields = stat.lines().filter_map(|line| line.split_once(' '));
    let kept = fields.filter(|(name, _)| STAYS.contains(name));
    let bytes: u64 = kept
        .filter_map(|(_, bytes)| bytes.parse::<u64>().ok())
        .sum();
    MiB(bytes.div_ceil(1 << 20))
}

/// Of `list-units`, whose lines begin with the unit, whether its file was found, and its state, and
/// of `list-jobs`, where the unit comes after the number of the job.
fn parse_lists(units: &str, jobs: &str) -> Vec<RawUnit> {
    let waiting: BTreeSet<&str> = jobs
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .collect();
    let unit = |line: &str| {
        let mut words = line.split_whitespace();
        let (name, _, state) = (words.next()?, words.next()?, words.next()?);
        let active = match state {
            "active" | "reloading" | "refreshing" => ActiveState::Active,
            "activating" => ActiveState::Activating,
            // Maintenance runs while the unit is stopped and must finish first.
            "deactivating" | "maintenance" => ActiveState::Deactivating,
            // systemd calls it down until everything that it is ordered after has started.
            _ if waiting.contains(name) => ActiveState::Activating,
            "failed" => ActiveState::Failed,
            _ => ActiveState::Inactive,
        };
        let name = name.to_owned();
        Some(RawUnit { name, active })
    };
    units.lines().filter_map(unit).collect()
}

/// Remembers units instead of running them. For tests and for hosts that run no guests.
#[derive(Clone, Debug, Default)]
pub struct MemoryUnits {
    inner: Arc<Mutex<Memory>>,
}

#[derive(Debug, Default)]
struct Memory {
    units: BTreeMap<String, RawUnit>,
    calls: Vec<String>,
    used: u64,
    cannot_reload: bool,
    missing_controller: Option<&'static str>,
    ignores_limit: bool,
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

    #[cfg(test)]
    pub(crate) fn ignore_limit(&self) {
        self.lock().ignores_limit = true;
    }

    #[cfg(test)]
    pub(crate) fn lose_controller(&self, name: &'static str) {
        self.lock().missing_controller = Some(name);
    }

    /// How much memory every unit seems to use.
    pub fn use_memory(&self, used: MiB) {
        self.lock().used = used.0;
    }

    /// Whether systemd fails to read its files.
    pub fn fail_reloads(&self, fail: bool) {
        self.lock().cannot_reload = fail;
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
            memory.units.insert(
                unit.to_owned(),
                RawUnit {
                    name: unit.to_owned(),
                    active: ActiveState::Active,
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
        if self.call("reload", "").cannot_reload {
            return Err(HostError::Busy("systemd is busy".to_owned()));
        }
        Ok(())
    }

    fn has_controller(&self, name: &str) -> bool {
        self.lock().missing_controller != Some(name)
    }

    fn enforces_memory_limit(&self, _: &str, _: MiB) -> Result<bool, HostError> {
        Ok(!self.lock().ignores_limit)
    }

    fn memory_in_use(&self, _: &str) -> Result<MiB, HostError> {
        Ok(MiB(self.lock().used))
    }
}

#[cfg(test)]
mod tests {
    use roost_privd_proto::HostMode;
    use roost_types::UnixMillis;

    use super::*;
    use crate::ProcessEnv;

    #[test]
    fn only_the_requested_memory_limit_confirms_the_budget() {
        let limit = MiB(4096);
        assert!(limit_matches(Some("4294967296\n"), limit));
        for other in [None, Some("max"), Some("1073741824"), Some("8589934592")] {
            assert!(!limit_matches(other, limit));
        }
    }

    #[test]
    fn memory_that_only_holds_files_is_not_in_use() {
        let stat = "anon 1048577\nfile 9000000000\nshmem 2097152\nshmem_thp 2097152\n\
                    pagetables 2097152\nslab_reclaimable 9000000\nslab_unreclaimable 1048576\n";
        assert_eq!(used(stat), MiB(7));
    }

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
        for other in ["roost-vm@x.service", "roost-relay.service", "sshd.service"] {
            assert_eq!(UnitKind::parse(&plain, other), None);
        }
    }

    #[test]
    fn the_lists_of_systemctl_are_read() {
        let units = "roost-vm@a.service loaded active running VM a\n\
                     roost-net@a.service not-found failed failed roost-net@a.service\n";
        let unit = |name: &str, active| RawUnit {
            name: name.into(),
            active,
        };
        let expected = [
            unit("roost-vm@a.service", ActiveState::Active),
            unit("roost-net@a.service", ActiveState::Failed),
        ];
        assert_eq!(parse_lists(units, ""), expected);
        assert_eq!(parse_lists("\n", "\n"), []);
    }

    #[test]
    fn a_unit_that_waits_for_its_start_is_not_down() {
        let job = "  71 a.service start waiting\n 712 b.service start running\n";
        for (state, jobs, expected) in [
            ("inactive dead", "", ActiveState::Inactive),
            (
                "inactive dead",
                " 71 b.service start waiting",
                ActiveState::Inactive,
            ),
            ("inactive dead", job, ActiveState::Activating),
            ("failed failed", job, ActiveState::Activating),
            ("deactivating stop-sigterm", job, ActiveState::Deactivating),
            ("active running", job, ActiveState::Active),
        ] {
            let units = parse_lists(&format!("a.service loaded {state} A unit"), jobs);
            assert_eq!(units[0].active, expected, "{state} {jobs}");
        }
    }
}
