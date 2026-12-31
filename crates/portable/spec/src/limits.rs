//! What nobody may go beyond, whoever asks. All levels hold at once, so the strictest one counts.

use std::collections::{BTreeMap, BTreeSet};

use roost_types::{
    AgentInstall, AgentLimits, CutBy, GiB, MIN_IDLE_TIMEOUT_SECONDS, MIN_MEMORY, MiB, Name,
    Origins, PerNodeLimits, SettingLimits, SettingOrigin, VmLimits, time_text,
};
use serde_json::{Value, json};

use crate::{CompleteSpec, FieldError, Issues, Level, Lifetime, code, path};

/// How much a VM has of what can have a limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VmSize {
    pub vcpus: u16,
    pub cpu_weight: u16,
    pub memory: MiB,
    /// All disks together. `None` if nobody knows it yet, and then no limit is compared with it.
    pub disk: Option<GiB>,
    pub lifetime: Lifetime,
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
            lifetime: spec.lifetime(),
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
        let mut lifetime = self.lifetime;
        if let Lifetime::Ephemeral {
            idle,
            keep_stopped,
            delete_after,
        } = &mut lifetime
        {
            for (path, timer) in [
                (path::IDLE_TIMEOUT, idle),
                (path::KEEP_STOPPED, keep_stopped),
                (path::DELETE_AFTER, delete_after),
            ] {
                *timer = timer.map(|after| if is_default(path) { 0 } else { after });
            }
        }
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
            lifetime,
            agent: (self.agent)
                .filter(|install| !is_default(path::AGENT_INSTALL) || !is_open(*install)),
        }
    }
}

/// How long a VM lives that nobody asked to stay, on a node where it may not. For the levels that hold
/// on every node, and as in [`VmSize::chosen`]: what is filled in counts as nothing.
pub fn if_not_persistent(levels: &[Level<'_>]) -> Lifetime {
    let end = strictest(levels, |limits| limits.delete_after_seconds);
    Lifetime::Ephemeral {
        idle: Some(0),
        keep_stopped: Some(0),
        delete_after: end.map(|_| 0),
    }
}

/// How long a new VM with the `chosen` lifetime lives on a node with these limits, which are filled in
/// where nobody chose a value. If nobody asked for a persistent one, `otherwise` is what it is there.
pub fn lifetime_within(
    chosen: Lifetime,
    otherwise: Option<Lifetime>,
    limits: &VmLimits,
) -> Lifetime {
    let otherwise = otherwise.filter(|_| limits.persistent == Some(false));
    match otherwise.unwrap_or(chosen) {
        stays @ Lifetime::Persistent { .. } => stays,
        Lifetime::Ephemeral {
            idle,
            keep_stopped,
            delete_after,
        } => Lifetime::Ephemeral {
            idle: idle.or(limits.idle_timeout_seconds.map(|_| 0)),
            keep_stopped: keep_stopped.or(limits.keep_stopped_seconds.map(|_| 0)),
            delete_after: delete_after.or(limits.delete_after_seconds.map(|_| 0)),
        },
    }
}

/// What a level limits for a VM that comes from another node. It exists already, so whether it stays
/// is no longer up to the fleet. The owner of the node that it comes to may want no such VM there, and
/// a create on another node must not be a way around that.
pub fn limits_of_move(level: &Level<'_>) -> SettingLimits {
    let mut limits = level.limits.clone();
    if level.origin != SettingOrigin::Node {
        limits.vm.persistent = None;
    }
    limits
}

/// The smallest of what the levels allow, and who says it.
pub fn strictest<T: Ord + Copy>(
    levels: &[Level<'_>],
    of: impl Fn(&VmLimits) -> Option<T>,
) -> Option<(SettingOrigin, T)> {
    strictest_of(levels, |limits| of(&limits.vm))
}

fn strictest_of<T: Ord + Copy>(
    levels: &[Level<'_>],
    of: impl Fn(&SettingLimits) -> Option<T>,
) -> Option<(SettingOrigin, T)> {
    let set = levels.iter();
    let set = set.filter_map(|level| Some((level.origin, of(level.limits)?)));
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

/// What some VMs of a project have together on one node.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Share {
    pub vms: u64,
    pub vcpus: u64,
    pub memory: MiB,
    /// All disks. One that nobody knows the size of counts as nothing.
    pub disk: GiB,
}

impl Share {
    #[must_use]
    pub fn plus(self, other: Self) -> Self {
        Self {
            vms: self.vms.saturating_add(other.vms),
            vcpus: self.vcpus.saturating_add(other.vcpus),
            memory: self.memory.saturating_add(other.memory),
            disk: self.disk.saturating_add(other.disk),
        }
    }

    /// For one VM that is to be something else soon, and has to have room as both.
    #[must_use]
    pub fn or_larger(self, other: Self) -> Self {
        Self {
            vms: self.vms.max(other.vms),
            vcpus: self.vcpus.max(other.vcpus),
            memory: self.memory.max(other.memory),
            disk: self.disk.max(other.disk),
        }
    }
}

impl From<&VmSize> for Share {
    fn from(size: &VmSize) -> Self {
        Self {
            vms: 1,
            vcpus: size.vcpus.into(),
            memory: size.memory,
            disk: size.disk.unwrap_or_default(),
        }
    }
}

type Most = Option<(SettingOrigin, u64)>;

/// The strictest of what the levels allow for all VMs of a project on one node. By default it allows
/// everything.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShareLimit {
    vms: Most,
    vcpus: Most,
    memory: Most,
    disk: Most,
}

impl ShareLimit {
    pub fn of(levels: &[Level<'_>]) -> Self {
        let of = |of: fn(&PerNodeLimits) -> Option<u64>| {
            strictest_of(levels, |limits| of(&limits.per_node))
        };
        Self {
            vms: of(|limits| limits.vms.map(u64::from)),
            vcpus: of(|limits| limits.vcpus.map(u64::from)),
            memory: of(|limits| limits.memory_mib.map(|most| most.0)),
            disk: of(|limits| limits.disk_gib.map(|most| most.0)),
        }
    }

    /// Who limits the disks, and how much they may have.
    pub fn disk(&self) -> Option<(SettingOrigin, GiB)> {
        self.disk.map(|(by, most)| (by, GiB(most)))
    }

    /// Everything that is too much if a VM of the project gets this, next to what the `others` have.
    /// As with the limits for one VM, only what grows is.
    pub fn over(
        &self,
        project: &Name,
        others: Share,
        before: Option<Share>,
        after: Share,
    ) -> Vec<FieldError> {
        let (sum, before) = (others.plus(after), before.unwrap_or_default());
        let compared = [
            ("project", self.vms, "VMs", (before.vms, after.vms), sum.vms),
            (
                path::VCPUS,
                self.vcpus,
                "vCPUs for all VMs",
                (before.vcpus, after.vcpus),
                sum.vcpus,
            ),
            (
                path::MEMORY,
                self.memory,
                "MiB of memory for all VMs",
                (before.memory.0, after.memory.0),
                sum.memory.0,
            ),
            (
                path::DISKS,
                self.disk,
                "GiB of disks for all VMs",
                (before.disk.0, after.disk.0),
                sum.disk.0,
            ),
        ];
        let over = compared
            .into_iter()
            .filter_map(|(path, limit, what, vm, sum)| {
                let (by, most) = limit?;
                let (before, after) = vm;
                (after > before && sum > most).then(|| FieldError {
                    path: path.to_owned(),
                    code: code::OVER_LIMIT.to_owned(),
                    message: format!(
                        "{} allow at most {most} {what} of the project {project} on one node, and \
                         here it would have {sum}",
                        limits_of(by)
                    ),
                })
            });
        over.collect()
    }
}

/// Every limit, by the path of what it is about in a VM, or by its own if it is about several VMs.
pub(crate) fn strictest_all(
    levels: &[Level<'_>],
) -> BTreeMap<&'static str, (Value, SettingOrigin)> {
    let share = ShareLimit::of(levels);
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
        (
            path::IDLE_TIMEOUT,
            strictest(levels, |limits| limits.idle_timeout_seconds),
        ),
        (
            path::KEEP_STOPPED,
            strictest(levels, |limits| limits.keep_stopped_seconds),
        ),
        (
            path::DELETE_AFTER,
            strictest(levels, |limits| limits.delete_after_seconds),
        ),
        ("perNode.vms", share.vms),
        ("perNode.vcpus", share.vcpus),
        ("perNode.memoryMib", share.memory),
        ("perNode.diskGib", share.disk),
    ];
    let set = limits.into_iter();
    let set = set.filter_map(|(path, limit)| limit.map(|(by, most)| (path, (json!(most), by))));
    let agent = allowed_installs(levels);
    let agent = agent.map(|(by, allowed)| (path::AGENT_INSTALL, (json!(allowed), by)));
    let persistent = strictest(levels, |limits| limits.persistent);
    let persistent = persistent.map(|(by, may)| (path::PERSISTENT, (json!(may), by)));
    set.chain(agent).chain(persistent).collect()
}

/// Whose limits they are, in the words for whoever is refused. The fleet sets those of a project, so
/// whoever looks for them in the project finds nothing.
pub fn limits_of(by: impl Into<CutBy>) -> String {
    match by.into() {
        CutBy::Project => "the limits that the fleet has for the project".to_owned(),
        by => format!("the limits of the {by}"),
    }
}

/// By their paths. A persistent VM has none.
struct Timers([(&'static str, Option<u64>); 3]);

impl Timers {
    fn of(lifetime: Lifetime) -> Self {
        let (idle, keep_stopped, delete_after) = match lifetime {
            Lifetime::Persistent { .. } => (None, None, None),
            Lifetime::Ephemeral {
                idle,
                keep_stopped,
                delete_after,
            } => (idle, keep_stopped, delete_after),
        };
        Self([
            (path::IDLE_TIMEOUT, idle),
            (path::KEEP_STOPPED, keep_stopped),
            (path::DELETE_AFTER, delete_after),
        ])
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
        lifetime,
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
    let end = |lifetime: Lifetime| lifetime.end().map_or(u64::MAX, |(after, _)| after);
    if let Some((by, most)) = strictest(levels, |limits| limits.ttl_seconds)
        && end(lifetime) > most
        && before.is_none_or(|before| end(lifetime) > end(before.lifetime))
    {
        let most = format!("at most {} for one VM", time_text(most));
        let allow = if lifetime.end().is_some() {
            most
        } else {
            format!("no VM without an end, and {most}")
        };
        add(lifetime.path_of_end(), by, allow);
    }
    let was_ephemeral = before.is_none_or(|before| before.lifetime.is_ephemeral());
    if let Some((by, false)) = strictest(levels, |limits| limits.persistent)
        && !lifetime.is_ephemeral()
        && was_ephemeral
    {
        let allow = "no VM that stays until somebody deletes it".to_owned();
        add(path::PERSISTENT, by, allow);
    }
    if lifetime.is_ephemeral() {
        let had = before.map(|before| Timers::of(before.lifetime).0);
        let limits: [fn(&VmLimits) -> Option<u64>; 3] = [
            |limits| limits.idle_timeout_seconds,
            |limits| limits.keep_stopped_seconds,
            |limits| limits.delete_after_seconds,
        ];
        let timers = Timers::of(lifetime).0.into_iter().zip(limits);
        for (n, ((path, timer), limit)) in timers.enumerate() {
            // One that the VM lacks never ends it.
            let after = timer.unwrap_or(u64::MAX);
            let had = had.map(|had| had[n].1.unwrap_or(u64::MAX));
            if let Some((by, most)) = strictest(levels, limit)
                && after > most
                && had.is_none_or(|had| after > had)
            {
                let most = format!("at most {} for one VM", time_text(most));
                let allow = if timer.is_some() {
                    most
                } else {
                    format!("no ephemeral VM without this, and {most}")
                };
                add(path, by, allow);
            }
        }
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
                persistent,
                idle_timeout_seconds,
                // Even 0 leaves a VM until somebody stops it.
                keep_stopped_seconds: _,
                delete_after_seconds,
            },
        per_node,
    } = limits;
    let PerNodeLimits {
        vms: node_vms,
        vcpus: node_vcpus,
        memory_mib: node_memory,
        disk_gib: node_disk,
    } = per_node;
    let mut issues = Issues::default();
    for (path, most, least) in [
        ("vm.vcpus", vcpus.map(u64::from), 1),
        ("vm.cpuWeight", cpu_weight.map(u64::from), 1),
        ("vm.memoryMib", memory_mib.map(|most| most.0), MIN_MEMORY.0),
        ("vm.diskGib", disk_gib.map(|most| most.0), 1),
        ("vm.ttlSeconds", *ttl_seconds, 1),
        (
            "vm.idleTimeoutSeconds",
            *idle_timeout_seconds,
            MIN_IDLE_TIMEOUT_SECONDS,
        ),
        ("vm.deleteAfterSeconds", *delete_after_seconds, 1),
        ("perNode.vms", node_vms.map(u64::from), 1),
        ("perNode.vcpus", node_vcpus.map(u64::from), 1),
        (
            "perNode.memoryMib",
            node_memory.map(|most| most.0),
            MIN_MEMORY.0,
        ),
        ("perNode.diskGib", node_disk.map(|most| most.0), 1),
    ] {
        if most.is_some_and(|most| most < least) {
            let message = format!("must be at least {least}");
            issues.add(path, code::OUT_OF_RANGE, message);
        }
    }
    if *persistent == Some(true) {
        let message = "can only be false; leave it out to let VMs stay";
        issues.add("vm.persistent", code::INVALID, message);
    }
    if install.as_ref().is_some_and(BTreeSet::is_empty) {
        let message = "must allow at least one value";
        issues.add("agent.install", code::OUT_OF_RANGE, message);
    }
    issues.finish()
}
