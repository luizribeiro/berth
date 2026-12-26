//! What nobody may go beyond, whoever asks. All levels hold at once, so the strictest one counts.

use std::collections::{BTreeMap, BTreeSet};

use berth_types::{
    AgentInstall, AgentLimits, CutBy, GiB, MiB, Origins, SettingLimits, SettingOrigin, VmLimits,
    time_text,
};
use serde_json::{Value, json};

use crate::{CompleteSpec, FieldError, Issues, Level, MIN_MEMORY, code, path};

/// How much a VM has of what can have a limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VmSize {
    pub vcpus: u16,
    pub cpu_weight: u16,
    pub memory: MiB,
    /// All disks together. `None` if nobody knows it yet, and then no limit is compared with it.
    pub disk: Option<GiB>,
    /// `None` for a VM without an end.
    pub ttl_seconds: Option<u64>,
    /// `None` if no limit is to be compared with it: that counts only for a new VM.
    pub agent: Option<AgentInstall>,
}

impl VmSize {
    pub fn of(spec: &CompleteSpec, disk: Option<GiB>) -> Self {
        Self {
            vcpus: spec.vcpus(),
            cpu_weight: spec.cpu_weight(),
            memory: spec.memory(),
            disk,
            ttl_seconds: spec.ttl_seconds,
            agent: spec.agent.install,
        }
    }

    /// Without what the VM has from a default, except for its disks, which have none, and for what
    /// the levels leave no choice about.
    #[must_use]
    pub fn chosen(self, origins: &Origins, levels: &[Level<'_>]) -> Self {
        let is_open =
            |install| allowed_installs(levels).is_none_or(|(_, allowed)| allowed != [install]);
        let is_default = |path: &str| origins.contains_key(path);
        Self {
            vcpus: if is_default(path::VCPUS) {
                0
            } else {
                self.vcpus
            },
            cpu_weight: if is_default(path::CPU_WEIGHT) {
                0
            } else {
                self.cpu_weight
            },
            memory: if is_default(path::MEMORY) {
                MiB(0)
            } else {
                self.memory
            },
            disk: self.disk,
            ttl_seconds: if is_default(path::TTL_SECONDS) {
                Some(0)
            } else {
                self.ttl_seconds
            },
            agent: (self.agent)
                .filter(|install| !is_default(path::AGENT_INSTALL) || !is_open(*install)),
        }
    }
}

/// The smallest of what the levels allow, and who says it.
pub fn strictest<T: Ord + Copy>(
    levels: &[Level<'_>],
    of: impl Fn(&VmLimits) -> Option<T>,
) -> Option<(SettingOrigin, T)> {
    let set = levels.iter();
    let set = set.filter_map(|level| Some((level.origin, of(&level.limits.vm)?)));
    set.min_by_key(|(_, most)| *most)
}

pub(crate) fn who_forbids(install: AgentInstall, levels: &[Level<'_>]) -> Option<SettingOrigin> {
    let forbids = |level: &&Level<'_>| {
        let allowed = level.limits.agent.install.as_ref();
        allowed.is_some_and(|allowed| !allowed.contains(&install))
    };
    levels.iter().find(forbids).map(|level| level.origin)
}

/// With the level that allows least, to name one of them.
fn allowed_installs(levels: &[Level<'_>]) -> Option<(SettingOrigin, Vec<AgentInstall>)> {
    let set = levels.iter();
    let set = set.filter_map(|level| Some((level.origin, level.limits.agent.install.as_ref()?)));
    let (by, _) = set.min_by_key(|(_, allowed)| allowed.len())?;
    let allowed = AgentInstall::ALL.iter().copied();
    let allowed = allowed.filter(|install| who_forbids(*install, levels).is_none());
    Some((by, allowed.collect()))
}

/// Every limit, by the path of what it is about.
pub(crate) fn strictest_all(
    levels: &[Level<'_>],
) -> BTreeMap<&'static str, (Value, SettingOrigin)> {
    let limits = [
        (
            path::VCPUS,
            strictest(levels, |limits| limits.vcpus.map(u64::from)),
        ),
        (
            path::CPU_WEIGHT,
            strictest(levels, |limits| limits.cpu_weight.map(u64::from)),
        ),
        (
            path::MEMORY,
            strictest(levels, |limits| limits.memory_mib.map(|most| most.0)),
        ),
        (
            path::DISKS,
            strictest(levels, |limits| limits.disk_gib.map(|most| most.0)),
        ),
        (
            path::TTL_SECONDS,
            strictest(levels, |limits| limits.ttl_seconds),
        ),
    ];
    let set = limits.into_iter();
    let set = set.filter_map(|(path, limit)| limit.map(|(by, most)| (path, (json!(most), by))));
    let agent = allowed_installs(levels);
    let agent = agent.map(|(by, allowed)| (path::AGENT_INSTALL, (json!(allowed), by)));
    set.chain(agent).collect()
}

/// Whose limits they are, in the words for whoever is refused. The fleet sets those of a project, so
/// whoever looks for them in the project finds nothing.
pub fn limits_of(by: impl Into<CutBy>) -> String {
    match by.into() {
        CutBy::Project => "the limits that the fleet has for the project".to_owned(),
        by => format!("the limits of the {by}"),
    }
}

/// Everything of the VM that is more than a limit allows.
pub fn over_limit(size: &VmSize, levels: &[Level<'_>]) -> Vec<FieldError> {
    grown_over_limit(None, size, levels)
}

/// The same without what was there `before`. A limit that came after the VM takes nothing from it,
/// and only keeps it from getting more.
pub fn grown_over_limit(
    before: Option<&VmSize>,
    after: &VmSize,
    levels: &[Level<'_>],
) -> Vec<FieldError> {
    let VmSize {
        vcpus,
        cpu_weight,
        memory,
        disk,
        ttl_seconds,
        agent,
    } = *after;
    let mut errors = Vec::new();
    let mut add = |path: &str, by: SettingOrigin, allow: String| {
        errors.push(FieldError {
            path: path.to_owned(),
            code: code::OVER_LIMIT.to_owned(),
            message: format!("{} allow {allow}", limits_of(by)),
        });
    };
    if let Some((by, most)) = strictest(levels, |limits| limits.vcpus)
        && vcpus > most
        && before.is_none_or(|before| vcpus > before.vcpus)
    {
        add(path::VCPUS, by, format!("at most {most} for one VM"));
    }
    if let Some((by, most)) = strictest(levels, |limits| limits.cpu_weight)
        && cpu_weight > most
        && before.is_none_or(|before| cpu_weight > before.cpu_weight)
    {
        add(path::CPU_WEIGHT, by, format!("at most {most} for one VM"));
    }
    if let Some((by, most)) = strictest(levels, |limits| limits.memory_mib)
        && memory > most
        && before.is_none_or(|before| memory > before.memory)
    {
        add(path::MEMORY, by, format!("at most {most} MiB for one VM"));
    }
    if let Some((by, most)) = strictest(levels, |limits| limits.disk_gib)
        && let Some(disk) = disk
        && disk > most
        && (before.and_then(|before| before.disk)).is_none_or(|before| disk > before)
    {
        let allow = format!("at most {most} GiB for the disks of one VM together, and not {disk}");
        add(path::DISKS, by, allow);
    }
    let lifetime = |ttl: Option<u64>| ttl.unwrap_or(u64::MAX);
    if let Some((by, most)) = strictest(levels, |limits| limits.ttl_seconds)
        && lifetime(ttl_seconds) > most
        && before.is_none_or(|before| lifetime(ttl_seconds) > lifetime(before.ttl_seconds))
    {
        let most = format!("at most {} for one VM", time_text(most));
        let allow = if ttl_seconds.is_some() {
            most
        } else {
            format!("no VM without an end, and {most}")
        };
        add(path::TTL_SECONDS, by, allow);
    }
    if let Some(install) = agent
        && let Some(by) = who_forbids(install, levels)
        && before.is_none_or(|before| agent != before.agent)
    {
        add(
            path::AGENT_INSTALL,
            by,
            format!("no new VM with `{install}`"),
        );
    }
    errors
}

/// Refuses limits under which there could be no VM at all. Whoever wants that takes away the right
/// to create VMs.
pub fn validate_limits(limits: &SettingLimits) -> Result<(), Vec<FieldError>> {
    let SettingLimits {
        agent: AgentLimits { install },
        vm:
            VmLimits {
                vcpus,
                cpu_weight,
                memory_mib,
                disk_gib,
                ttl_seconds,
            },
    } = limits;
    let mut issues = Issues::default();
    for (path, most, least) in [
        ("vm.vcpus", vcpus.map(u64::from), 1),
        ("vm.cpuWeight", cpu_weight.map(u64::from), 1),
        ("vm.memoryMib", memory_mib.map(|most| most.0), MIN_MEMORY.0),
        ("vm.diskGib", disk_gib.map(|most| most.0), 1),
        ("vm.ttlSeconds", *ttl_seconds, 1),
    ] {
        if most.is_some_and(|most| most < least) {
            let message = format!("must be at least {least}");
            issues.add(path, code::OUT_OF_RANGE, message);
        }
    }
    if install.as_ref().is_some_and(BTreeSet::is_empty) {
        let message = "must allow at least one value";
        issues.add("agent.install", code::OUT_OF_RANGE, message);
    }
    issues.finish()
}
