//! Fills in what nobody said about a VM, before anybody decides about it, and remembers who said
//! what.

use std::{
    collections::BTreeMap,
    ops::{ControlFlow, Deref},
};

use roost_caps::Offer;
use roost_types::{
    AgentDefaults, AgentInstall, AgentLimits, Autostart, CutBy, FieldOrigin, GiB, MiB, Millis,
    Name, NoHardEnd, Origins, PerNodeLimits, Reach, SettingLimits, SettingOrigin, StopDefaults,
    USUAL_CPU_WEIGHT, VmDefaults, VmLimits,
};
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use serde_json::Value;

use crate::{
    AgentSpec, AutostartSpec, CpuModel, CpuSpec, DiskSource, FieldError, Lifetime,
    MAX_EPHEMERAL_SECONDS, MemorySpec, NicSpec, PlacementSpec, RunStrategy, StopSpec, VmSize,
    VmSpec, code, grown_over_limit,
    lifetime::{WITH_DEFAULT, Words, check_hard_end, write_out},
    limits::{limits_of, who_forbids},
    merge, strictest, validate,
};

/// What a VM gets if nobody says anything.
pub mod built_in {
    use std::collections::BTreeMap;

    use roost_types::{AgentInstall, FieldOrigin, MiB, Name, Origins, Reach, SettingOrigin};

    use super::{Asker, path};
    use crate::{CpuModel, Lifetime, NicSpec, RunStrategy};

    pub const VCPUS: u16 = 2;
    pub const CPU_MODEL: CpuModel = CpuModel::Host;
    pub const NESTED: bool = false;
    pub const MEMORY: MiB = MiB(2048);
    pub const AGENT_INSTALL: AgentInstall = AgentInstall::On;
    pub const RUN_STRATEGY: RunStrategy = RunStrategy::RerunOnFailure;
    pub const GRACEFUL_TIMEOUT_SECONDS: u32 = 90;
    pub const AUTOSTART: bool = false;
    pub const PERSISTENT: bool = true;
    pub const IDLE_TIMEOUT_SECONDS: u64 = 60 * 60;
    pub const KEEP_STOPPED_SECONDS: u64 = 7 * 24 * 60 * 60;
    /// Only for whoever says `onExpire: delete` and not when.
    pub const DELETE_AFTER_SECONDS: u64 = 60 * 60;

    /// The interface that a VM gets if nobody says that it should have none.
    pub fn nics() -> BTreeMap<Name, NicSpec> {
        [(Name::default_nic(), NicSpec::default())].into()
    }

    /// A VM that somebody gives a short life runs what nobody trusts. One that a limit or a grant
    /// ends is a VM like any other.
    pub fn reach(lifetime: Lifetime, origins: &Origins) -> Reach {
        let is_filled_in = |origin: &FieldOrigin| origin.from == SettingOrigin::Limit;
        let is_chosen = !(origins.get(path::DELETE_AFTER)).is_some_and(is_filled_in);
        match lifetime {
            Lifetime::Ephemeral {
                delete_after: Some(_),
                ..
            } if is_chosen => Reach::Internet,
            Lifetime::Ephemeral {
                keep_stopped: Some(0),
                ..
            } => Reach::Internet,
            Lifetime::Ephemeral { .. } | Lifetime::Persistent { .. } => Reach::Lan,
        }
    }

    /// A guest could not take the protection away again.
    pub fn protected(asker: Asker, lifetime: Lifetime) -> bool {
        !matches!(asker, Asker::Guest { .. }) && !lifetime.is_ephemeral()
    }
}

/// A spec in which every field with a default has a value. Whoever decides about a VM takes this, so
/// nobody can decide about a spec that says less than it will mean.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct CompleteSpec(VmSpec);

impl Deref for CompleteSpec {
    type Target = VmSpec;

    fn deref(&self) -> &VmSpec {
        &self.0
    }
}

/// For what a node stored or sent, which was checked when it was made. A rule that a later version
/// adds must not make a VM that exists unreadable, so this fails only with the path of the first
/// field that is missing.
impl TryFrom<VmSpec> for CompleteSpec {
    type Error = FieldError;

    fn try_from(mut spec: VmSpec) -> Result<Self, FieldError> {
        let missing = match each_field(&mut Missing(&mut spec)) {
            ControlFlow::Break(path) => Some(path.to_owned()),
            ControlFlow::Continue(()) => {
                let mut nics = spec.nics.iter().flatten();
                let missing = nics.find(|(_, nic)| nic.reach.is_none());
                let missing = missing.map(|(name, _)| path::reach(name));
                missing.or_else(|| Words::of(&spec).missing().map(str::to_owned))
            }
        };
        missing.map_or(Ok(Self(spec)), |path| {
            Err(FieldError {
                path,
                code: code::REQUIRED.to_owned(),
                message: "is missing in a complete spec".to_owned(),
            })
        })
    }
}

impl<'de> Deserialize<'de> for CompleteSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let spec = VmSpec::deserialize(deserializer)?;
        Self::try_from(spec).map_err(D::Error::custom)
    }
}

impl CompleteSpec {
    /// Fills in only what roost itself would, and checks nothing. Whoever decides about a VM needs
    /// the settings of its fleet as well, so there is none of this outside of tests.
    #[cfg(any(test, feature = "testing"))]
    pub fn built_in(spec: VmSpec) -> Self {
        fill(spec, Origins::new(), None, Asker::Person, &[]).spec
    }

    /// Only what this spec has and `old` lacks: its new or changed disks and network interfaces, and
    /// another placement. When a VM boots from a disk says nothing about whose data that is. An
    /// interface that reaches less than before is not changed by that, and one that is changed
    /// otherwise reaches more here only if that is new. Everything else is as it is here, except for
    /// nesting: whether that is new is a question about the whole VM, for [`Self::newly_nested`]. So
    /// is [`Self::newly_persistent`].
    #[must_use]
    pub fn added_to(&self, old: &Self) -> Self {
        let unordered = |disk: &crate::DiskSpec| crate::DiskSpec {
            boot_order: None,
            ..disk.clone()
        };
        let mut added = self.0.clone();
        (added.disks)
            .retain(|name, disk| old.disks.get(name).map(unordered) != Some(unordered(disk)));
        if let Some(nics) = &mut added.nics {
            nics.retain(|name, nic| {
                let Some(had) = old.nics().get(name) else {
                    return true;
                };
                if nic.reach() > had.reach() {
                    return true;
                }
                nic.reach = had.reach;
                let is_changed = nic != had;
                nic.reach = Some(Reach::Internet);
                is_changed
            });
        }
        if added.placement == old.placement {
            added.placement = PlacementSpec::default();
        }
        added.cpu.nested = Some(false);
        Self(added)
    }

    /// Whether this lets the guest run VMs of its own, and `old` did not.
    pub fn newly_nested(&self, old: &Self) -> bool {
        self.nested() && !old.nested()
    }

    /// Whether this VM stays until somebody deletes it, and `old` did not.
    pub fn newly_persistent(&self, old: &Self) -> bool {
        !self.lifetime().is_ephemeral() && old.lifetime().is_ephemeral()
    }

    pub fn into_inner(self) -> VmSpec {
        self.0
    }

    /// The furthest that the guest gets over any of its interfaces.
    pub fn reach(&self) -> Option<Reach> {
        self.nics().values().map(NicSpec::reach).max()
    }

    pub fn vcpus(&self) -> u16 {
        self.0.cpu.vcpus.unwrap_or(built_in::VCPUS)
    }

    pub fn cpu_model(&self) -> &CpuModel {
        self.0.cpu.model.as_ref().unwrap_or(&built_in::CPU_MODEL)
    }

    /// Whether the guest may run VMs of its own.
    pub fn nested(&self) -> bool {
        self.0.cpu.nested.unwrap_or(built_in::NESTED)
    }

    /// Its part of the CPUs beside other VMs, while all of them are busy.
    pub fn cpu_weight(&self) -> u16 {
        self.0.cpu.weight.unwrap_or(USUAL_CPU_WEIGHT)
    }

    pub fn memory(&self) -> MiB {
        self.0.memory.mib.unwrap_or(built_in::MEMORY)
    }

    pub fn nics(&self) -> &BTreeMap<Name, NicSpec> {
        const NONE: &BTreeMap<Name, NicSpec> = &BTreeMap::new();
        self.0.nics.as_ref().unwrap_or(NONE)
    }

    /// Whether roost puts its agent into the guest, if the guest can take it.
    pub fn installs_agent(&self) -> bool {
        self.0.agent.install.unwrap_or(built_in::AGENT_INSTALL) == AgentInstall::On
    }

    pub fn run_strategy(&self) -> RunStrategy {
        self.0.run_strategy.unwrap_or(built_in::RUN_STRATEGY)
    }

    pub fn graceful_timeout_seconds(&self) -> u32 {
        let seconds = self.0.stop.graceful_timeout_seconds;
        seconds.unwrap_or(built_in::GRACEFUL_TIMEOUT_SECONDS)
    }

    /// For the host, if the VM starts with it.
    pub fn autostart(&self) -> Option<Autostart> {
        let AutostartSpec { enabled, order } = self.0.autostart;
        let enabled = enabled.unwrap_or(built_in::AUTOSTART);
        enabled.then_some(Autostart { order })
    }

    /// Also of a spec from before the timers, which says it with `onExpire`. Whoever decides by how
    /// long a VM lives has to ask this and not the fields.
    pub fn lifetime(&self) -> Lifetime {
        Words::of(&self.0).lifetime()
    }

    pub fn protected(&self) -> bool {
        let by_default = built_in::protected(Asker::Person, self.lifetime());
        self.0.protected.unwrap_or(by_default)
    }

    /// None of it has a default that comes from elsewhere, so changing it leaves a spec complete.
    pub fn placement_mut(&mut self) -> &mut PlacementSpec {
        &mut self.0.placement
    }

    /// A disk has no default that depends on the others, so changing them leaves a spec complete.
    pub fn disks_mut(&mut self) -> &mut BTreeMap<Name, crate::DiskSpec> {
        &mut self.0.disks
    }

    /// The size of a volume that the spec only names is the volume's own.
    pub fn grow_disk(&mut self, name: &Name, size: GiB) {
        let disk = self.0.disks.get_mut(name);
        if let Some(disk) = disk.filter(|disk| !matches!(disk.source, DiskSource::Volume(_))) {
            disk.size = disk.size.max(Some(size));
        }
    }

    /// Nothing in it has a default.
    pub fn cloud_init_mut(&mut self) -> Option<&mut crate::CloudInitSpec> {
        self.0.cloud_init.as_mut()
    }
}

/// Whose VM it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asker {
    Person,
    /// Whatever keeps its VMs as somebody has declared them. It would make a VM that ends by itself
    /// again, without its data. So a new VM that says nothing of its lifetime stays, whatever the
    /// defaults are, and is refused where none may.
    Manager,
    /// A guest that has a grant with these ceilings. What it does not say is at most that. What it
    /// says is not changed, and refused if it is more.
    Guest {
        /// Whether the VM may be there without a hard end.
        persistent: bool,
        max_ttl_seconds: u64,
        reach: Reach,
        cpu_weight: u16,
    },
}

/// Settings that fill in what a VM leaves open, and limits for what it gets.
#[derive(Clone, Copy, Debug)]
pub struct Level<'a> {
    pub origin: SettingOrigin,
    pub defaults: &'a VmDefaults,
    pub limits: &'a SettingLimits,
}

impl<'a> Level<'a> {
    const NO_LIMITS: &'static SettingLimits = &SettingLimits {
        agent: AgentLimits { install: None },
        vm: VmLimits {
            vcpus: None,
            cpu_weight: None,
            memory_mib: None,
            disk_gib: None,
            ttl_seconds: None,
            persistent: None,
            idle_timeout_seconds: None,
            keep_stopped_seconds: None,
            delete_after_seconds: None,
        },
        per_node: PerNodeLimits {
            vms: None,
            vcpus: None,
            memory_mib: None,
            disk_gib: None,
        },
    };
    const NO_DEFAULTS: &'static VmDefaults = &VmDefaults {
        agent: AgentDefaults { install: None },
        stop: StopDefaults {
            graceful_timeout_seconds: None,
        },
        persistent: None,
        idle_timeout_seconds: None,
        keep_stopped_seconds: None,
        delete_after_seconds: NoHardEnd,
    };

    pub fn new(
        origin: SettingOrigin,
        defaults: Option<&'a VmDefaults>,
        limits: Option<&'a SettingLimits>,
    ) -> Self {
        Self {
            origin,
            defaults: defaults.unwrap_or(Self::NO_DEFAULTS),
            limits: limits.unwrap_or(Self::NO_LIMITS),
        }
    }
}

/// A spec with where its values came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Completed {
    pub spec: CompleteSpec,
    pub origins: Origins,
}

impl Completed {
    // A backend that needs an independent disk may also lack isolation for the default
    // network or the ability to distinguish shutdown from failure. Never widen access.
    pub fn for_image_host<'a>(
        &self,
        offers: impl Iterator<Item = &'a Offer> + Clone,
        before: Option<&Self>,
    ) -> Option<Self> {
        if !self.spec.materialize_images(offers.clone()) {
            return None;
        }
        let implicit_nics = self.origins.contains_key(path::NICS)
            && before.is_none_or(|old| old.spec.nics() != self.spec.nics());
        let implicit_strategy = self.origins.contains_key(path::RUN_STRATEGY)
            && before.is_none_or(|old| old.spec.run_strategy() != self.spec.run_strategy());
        if before.is_some() && !implicit_nics && !implicit_strategy {
            return None;
        }
        let mut fitted = self.clone();
        for (offline, manual) in [(false, false), (false, true), (true, false), (true, true)] {
            if (offline && !implicit_nics) || (manual && !implicit_strategy) {
                continue;
            }
            if offline {
                fitted.spec.0.nics = Some(BTreeMap::new());
            }
            fitted.spec.0.run_strategy = if manual {
                Some(RunStrategy::Manual)
            } else {
                self.spec.run_strategy
            };
            let needs = fitted.spec.needs_on(offers.clone());
            if offers
                .clone()
                .any(|offer| offer.refuse(&needs).0.is_empty())
            {
                if offline {
                    for name in self.spec.nics().keys() {
                        fitted.origins.remove(&path::reach(name));
                    }
                }
                return Some(fitted);
            }
        }
        // Preserve the original choices so the refusal names what the caller asked for.
        Some(self.clone())
    }
}

/// A change of a VM that exists.
#[derive(Clone, Copy, Debug)]
pub enum SpecChange<'a> {
    /// A whole spec from somebody who may have read it before, so what it repeats is no choice.
    Put(&'a VmSpec),
    /// A whole spec that somebody wrote down, as in a manifest. All that it says is a choice.
    Declared(&'a VmSpec),
    /// For [`merge`].
    Patch(&'a Value),
}

/// Makes the spec of a new VM complete. The first of `levels` that has a value decides, and the
/// project comes before the node and the node before the fleet. The limits of all of them hold: what
/// nobody said is cut to them, and what the VM asks for is refused if it is more.
///
/// How large the images and volumes are that the VM uses is not known here, so whoever makes the VM
/// has to compare all of its disks once more.
pub fn resolve(
    asked: &VmSpec,
    asker: Asker,
    levels: &[Level<'_>],
) -> Result<Completed, Vec<FieldError>> {
    validate(asked)?;
    let completed = checked(fill(asked.clone(), Origins::new(), None, asker, levels))?;
    check_hard_end(None, completed.spec.lifetime().delete_after(), None)?;
    let sizes = completed.spec.disks.values().filter_map(|disk| disk.size);
    let named = sizes.fold(GiB(0), GiB::saturating_add);
    within_limits(None, &VmSize::of(&completed.spec, Some(named)), levels)?;
    Ok(completed)
}

fn within_limits(
    before: Option<&VmSize>,
    after: &VmSize,
    levels: &[Level<'_>],
) -> Result<(), Vec<FieldError>> {
    let errors = grown_over_limit(before, after, levels);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Makes the spec complete that a VM has after a change.
///
/// What the VM has from a default stays as it is until somebody chooses another value, even if the
/// default has changed: a change says nothing about what it leaves out or repeats. A choice that is
/// taken back, because the new spec lacks it or a patch has `null` for it, gives today's default. What
/// counts only when a VM is made stays as it is then as well.
///
/// Nothing may grow beyond a limit. What the VM has already is no reason to refuse a change. Its
/// disks are not compared here, because only its node knows how large they are.
///
/// How long the VM lives changes only if the change says something about it. A patch only has to say
/// what the VM shall be, and a whole spec that says something takes away what it leaves out. `age`
/// is how long ago the VM was made.
pub fn rewrite(
    stored: &Completed,
    change: SpecChange<'_>,
    asker: Asker,
    levels: &[Level<'_>],
    age: Millis,
) -> Result<Completed, Vec<FieldError>> {
    let before = stored.written_out();
    let mut asked = match change {
        SpecChange::Put(spec) | SpecChange::Declared(spec) => spec.clone(),
        SpecChange::Patch(patch) => patched(&before.spec, patch).map_err(|error| vec![error])?,
    };
    let had = Words::of(&before.spec);
    let words = had.after(change, Words::of(&asked));
    words.write_to(&mut asked);
    validate(&asked)?;
    let (words, origins) = words.settled(had, &before.origins, change);
    words.write_to(&mut asked);
    let lived = Some(before.spec.lifetime());
    let mut fill_first = Fill {
        levels,
        origins,
        lived,
    };
    fill_first.lifetime(&mut asked, asker);
    let mut keep = Keep {
        change,
        origins: &before.origins,
        stored: before.spec.0.clone(),
        asked,
        kept: fill_first.origins,
    };
    let silent = keep.silent_reaches();
    let ControlFlow::Continue(()) = each_field(&mut keep);
    keep.keep_reaches(&silent);
    let completed = checked(fill(keep.asked, keep.kept, lived, asker, levels))?;
    if let SpecChange::Put(asked) = change {
        check_repeated(asked, &completed.spec)?;
    }
    let hard_end = |vm: &Completed| vm.spec.lifetime().delete_after();
    check_hard_end(hard_end(&before), hard_end(&completed), Some(age))?;
    let size = |spec| VmSize::of(spec, None);
    within_limits(Some(&size(&before.spec)), &size(&completed.spec), levels)?;
    // Other words for the same are no change. They would go to the manager and to other nodes as one.
    if completed == before {
        return Ok(stored.clone());
    }
    Ok(completed)
}

/// Refuses a whole spec with another lifetime that repeats what the VM has only because of its former
/// one. Whether that is a wish or just what was read, nobody can tell. The same request sent again
/// would count as a wish, because it differs then from what the VM has.
fn check_repeated(asked: &VmSpec, got: &CompleteSpec) -> Result<(), Vec<FieldError>> {
    let is_unclear = asked.protected.is_some() && asked.protected != got.protected;
    let unclear = is_unclear.then(|| path::PROTECTED.to_owned()).into_iter();
    let nics = asked.nics.iter().flatten();
    let reaches = nics.filter(|(name, nic)| {
        let got = got.nics().get(*name).and_then(|got| got.reach);
        nic.reach.is_some() && nic.reach != got
    });
    let unclear = unclear.chain(reaches.map(|(name, _)| path::reach(name)));
    let errors: Vec<_> = unclear
        .map(|path| FieldError {
            path,
            code: code::CONFLICT.to_owned(),
            message:
                "the VM has this only because of its former lifetime; leave it out to get what \
                      goes with the new one, or choose it with a PATCH"
                    .to_owned(),
        })
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

impl Completed {
    /// The same with its lifetime in today's words, as everybody outside of its node sees it. Not
    /// for the spec that a node has stored: a move compares the digest of that.
    #[must_use]
    pub fn written_out(&self) -> Self {
        let mut vm = self.clone();
        write_out(&mut vm.spec.0, &mut vm.origins);
        vm
    }

    pub fn take_lifetime(&mut self, other: &Self) {
        Words::of(&other.spec).write_to(&mut self.spec.0);
        let paths = [path::ON_EXPIRE, path::TTL_SECONDS];
        self.take_origins(other, &paths);
        self.take_origins(other, &WITH_DEFAULT);
    }

    pub fn take_protection(&mut self, other: &Self) {
        self.spec.0.protected = other.spec.0.protected;
        self.take_origins(other, &[path::PROTECTED]);
    }

    /// They go with the values, or a later change would replace what somebody chose by a default.
    fn take_origins(&mut self, other: &Self, paths: &[&str]) {
        for path in paths {
            match other.origins.get(*path) {
                Some(origin) => self.origins.insert((*path).to_owned(), *origin),
                None => self.origins.remove(*path),
            };
        }
    }

    /// Whether this VM is persistent and nobody asked for that.
    pub fn stays_by_default(&self) -> bool {
        !self.spec.lifetime().is_ephemeral() && self.origins.contains_key(path::PERSISTENT)
    }

    /// Whether somebody asked for the protection of this VM.
    pub fn is_protected_by_choice(&self) -> bool {
        self.spec.protected() && !self.origins.contains_key(path::PROTECTED)
    }

    /// For a copy of the VM, without what only one VM can have. It goes on having what the original
    /// had from a default, except that the copy belongs to a person, also if a guest made the
    /// original.
    #[must_use]
    pub fn for_clone(&self) -> Self {
        let Self { spec, origins } = self.written_out();
        let mut spec = CompleteSpec(spec.for_clone());
        if origins.contains_key(path::PROTECTED) {
            let protected = built_in::protected(Asker::Person, spec.lifetime());
            spec.0.protected = Some(protected);
        }
        Self { spec, origins }
    }

    /// [`Self::for_clone`] in a project with these levels. With `persistent`, the copy has the lifetime
    /// of a new VM that says only that, and what comes with it. Otherwise it lives as long as the
    /// original, which nobody has to choose again, so only timers that it lacks come from a limit.
    ///
    /// Whether the copy is within the limits is still to be checked.
    #[must_use]
    pub fn copied(&self, persistent: Option<bool>, levels: &[Level<'_>]) -> Self {
        let Self { spec, mut origins } = self.for_clone();
        let mut spec = spec.0;
        if persistent.is_some() {
            let words = Words {
                persistent,
                ..Words::default()
            };
            words.write_to(&mut spec);
            origins.retain(|path, _| !WITH_DEFAULT.contains(&&**path));
        }
        let mut fill = Fill {
            levels,
            origins,
            lived: None,
        };
        fill.lifetime(&mut spec, Asker::Person);
        if persistent.is_some() {
            let lifetime = Words::of(&spec).lifetime();
            if lifetime.is_ephemeral() || fill.origins.contains_key(path::PROTECTED) {
                let by_default = built_in::protected(Asker::Person, lifetime);
                spec.protected = None;
                fill.field(path::PROTECTED, &mut spec.protected, |_| None, by_default);
            }
            // Never further than the original, because nobody said that the copy may.
            let most = built_in::reach(lifetime, &fill.origins);
            for (name, nic) in spec.nics.iter_mut().flatten() {
                if fill.origins.contains_key(&path::reach(name)) {
                    nic.reach = nic.reach.min(Some(most));
                }
            }
        }
        Self {
            spec: CompleteSpec(spec),
            origins: fill.origins,
        }
    }
}

/// Checks values that no VM has yet by the rules for those of a VM.
pub fn validate_defaults(defaults: &VmDefaults) -> Result<(), Vec<FieldError>> {
    let level = Level::new(SettingOrigin::Unknown, Some(defaults), None);
    // Only an ephemeral VM gets the timers, and it can be one whatever the defaults say about that.
    let ephemeral = VmSpec {
        persistent: Some(false),
        ..VmSpec::default()
    };
    resolve(&ephemeral, Asker::Person, &[level]).map(drop)
}

/// Takes out the defaults that no VM of this version may have, and names them. Otherwise whoever
/// creates a VM would be refused for something that he did not say.
pub fn drop_unusable(defaults: &mut VmDefaults) -> Vec<String> {
    let Err(errors) = validate_defaults(defaults) else {
        return Vec::new();
    };
    let paths: Vec<_> = errors.into_iter().map(|error| error.path).collect();
    let mut kept = serde_json::to_value(*defaults).unwrap_or_default();
    for path in &paths {
        let pointer = format!("/{}", path.replace('.', "/"));
        if let Some(value) = kept.pointer_mut(&pointer) {
            *value = Value::Null;
        }
    }
    let kept = serde_json::from_value(kept).ok();
    let kept = kept.filter(|kept| validate_defaults(kept).is_ok());
    *defaults = kept.unwrap_or_default();
    paths
}

fn patched(stored: &VmSpec, patch: &Value) -> Result<VmSpec, FieldError> {
    let invalid = |error: serde_json::Error| FieldError {
        path: String::new(),
        code: code::INVALID.to_owned(),
        message: error.to_string(),
    };
    // An array would do for a spec, and replace the whole one with an empty one.
    if !patch.is_object() {
        return Err(invalid(serde_json::Error::custom("a patch is an object")));
    }
    let mut spec = serde_json::to_value(stored).map_err(invalid)?;
    merge(&mut spec, patch.clone());
    serde_json::from_value(spec).map_err(invalid)
}

/// Defaults can contradict what somebody chose, so the whole is checked as well.
fn checked(completed: Completed) -> Result<Completed, Vec<FieldError>> {
    let Err(mut errors) = validate(&completed.spec) else {
        return Ok(completed);
    };
    // Whoever asked for the protection said nothing of an ephemeral VM.
    if let Some(origin) = completed.origins.get(path::PERSISTENT) {
        let of_protection = |error: &&mut FieldError| error.path == path::PROTECTED;
        for error in errors.iter_mut().filter(of_protection) {
            error.message = origin.cut_by.map_or_else(
                || {
                    "by default, a new VM is ephemeral here, and an ephemeral one cannot be protected; \
                     say `persistent: true` as well"
                        .to_owned()
                },
                |by| {
                    format!(
                        "{} allow no VM that stays until somebody deletes it, and an ephemeral one \
                         cannot be protected; leave this out",
                        limits_of(by)
                    )
                },
            );
        }
    }
    Err(errors)
}

pub(crate) type Pick<T> = fn(&mut VmSpec) -> &mut Option<T>;

/// Does something with every field that has a default.
pub(crate) trait EachField {
    type Break;

    fn field<T: Clone + PartialEq>(
        &mut self,
        path: &'static str,
        pick: Pick<T>,
    ) -> ControlFlow<Self::Break>;

    /// The same for a field whose default depends on whether the VM is persistent.
    fn depends_on_lifetime<T: Clone + PartialEq>(
        &mut self,
        path: &'static str,
        pick: Pick<T>,
    ) -> ControlFlow<Self::Break> {
        self.field(path, pick)
    }
}

/// The only list of the fields with a default. It has neither the reach of each interface, whose path
/// is not always the same, nor the [`Words`] about the lifetime, which only mean something together.
/// If another field is missing here although [`fill`] has a value for it, a test notices.
pub(crate) fn each_field<E: EachField>(each: &mut E) -> ControlFlow<E::Break> {
    each.field(path::VCPUS, |spec| &mut spec.cpu.vcpus)?;
    each.field(path::CPU_MODEL, |spec| &mut spec.cpu.model)?;
    each.field(path::NESTED, |spec| &mut spec.cpu.nested)?;
    each.field(path::CPU_WEIGHT, |spec| &mut spec.cpu.weight)?;
    each.field(path::MEMORY, |spec| &mut spec.memory.mib)?;
    each.field(path::NICS, |spec| &mut spec.nics)?;
    each.field(path::AGENT_INSTALL, |spec| &mut spec.agent.install)?;
    each.field(path::RUN_STRATEGY, |spec| &mut spec.run_strategy)?;
    each.field(path::GRACEFUL, |spec| {
        &mut spec.stop.graceful_timeout_seconds
    })?;
    each.field(path::AUTOSTART, |spec| &mut spec.autostart.enabled)?;
    each.depends_on_lifetime(path::PROTECTED, |spec| &mut spec.protected)
}

pub mod path {
    use roost_types::Name;

    pub fn reach(nic: &Name) -> String {
        format!("nics.{nic}.reach")
    }

    pub const VCPUS: &str = "cpu.vcpus";
    pub const CPU_MODEL: &str = "cpu.model";
    pub const NESTED: &str = "cpu.nested";
    pub const CPU_WEIGHT: &str = "cpu.weight";
    pub const MEMORY: &str = "memory.mib";
    pub const NICS: &str = "nics";
    pub const AGENT_INSTALL: &str = "agent.install";
    pub const RUN_STRATEGY: &str = "runStrategy";
    pub const GRACEFUL: &str = "stop.gracefulTimeoutSeconds";
    pub const AUTOSTART: &str = "autostart.enabled";
    pub const PERSISTENT: &str = "persistent";
    pub const IDLE_TIMEOUT: &str = "idleTimeoutSeconds";
    pub const KEEP_STOPPED: &str = "keepStoppedSeconds";
    pub const DELETE_AFTER: &str = "deleteAfterSeconds";
    pub const ON_EXPIRE: &str = "onExpire";
    pub const TTL_SECONDS: &str = "ttlSeconds";
    pub const PROTECTED: &str = "protected";
    /// Has no default. Its limit is about all disks together.
    pub const DISKS: &str = "disks";
}

struct Missing<'a>(&'a mut VmSpec);

impl EachField for Missing<'_> {
    type Break = &'static str;

    fn field<T: Clone + PartialEq>(
        &mut self,
        path: &'static str,
        pick: Pick<T>,
    ) -> ControlFlow<&'static str> {
        if pick(self.0).is_none() {
            return ControlFlow::Break(path);
        }
        ControlFlow::Continue(())
    }
}

/// Puts back what a change leaves as it was.
struct Keep<'a> {
    change: SpecChange<'a>,
    origins: &'a Origins,
    stored: VmSpec,
    asked: VmSpec,
    kept: Origins,
}

impl Keep<'_> {
    /// Puts back the value that the VM has, unless the change says another one.
    fn keep<T: Clone + PartialEq>(&mut self, path: &str, pick: Pick<T>) {
        if self.is_left_alone(path, pick) {
            self.put_back(path, pick);
        }
    }

    fn put_back<T: Clone>(&mut self, path: &str, pick: Pick<T>) {
        pick(&mut self.asked).clone_from(pick(&mut self.stored));
        let origin = self.origins.get(path);
        (self.kept).extend(origin.map(|origin| (path.to_owned(), *origin)));
    }

    /// Whether the change says nothing about the field.
    fn is_left_alone<T: PartialEq>(&mut self, path: &str, pick: Pick<T>) -> bool {
        let (had, now) = (pick(&mut self.stored), pick(&mut self.asked));
        match self.change {
            // Whoever reads a VM and writes it back does not choose what was in it.
            SpecChange::Put(_) => now.is_none() || now == had,
            SpecChange::Declared(_) => now.is_none(),
            SpecChange::Patch(_) => !self.change.names(path),
        }
    }

    /// The interfaces that reach what a default says, and of which the change does not say it.
    fn silent_reaches(&self) -> Vec<Name> {
        let nics = self.stored.nics.iter().flatten();
        let silent = nics.filter(|(name, had)| {
            let path = path::reach(name);
            let now = self.asked.nics.as_ref().and_then(|nics| nics.get(*name));
            let now = now.and_then(|nic| nic.reach);
            let is_silent = match self.change {
                SpecChange::Put(_) => now.is_none() || now == had.reach,
                SpecChange::Declared(_) => now.is_none(),
                SpecChange::Patch(_) => !self.change.names(&path),
            };
            is_silent && self.origins.contains_key(&path)
        });
        silent.map(|(name, _)| name.clone()).collect()
    }

    /// A VM that becomes ephemeral can come to reach less by itself. Whoever only moves the end of one
    /// has said nothing about the network, and no VM ever reaches more by itself: whoever keeps one that
    /// was only there to try something has not said that it may see the neighbours.
    fn keep_reaches(&mut self, silent: &[Name]) {
        let by_default = |spec, origins| built_in::reach(Words::of(spec).lifetime(), origins);
        let after = by_default(&self.asked, &self.kept);
        let is_ephemeral = |spec| Words::of(spec).lifetime().is_ephemeral();
        let is_no_longer_kept = is_ephemeral(&self.asked) && !is_ephemeral(&self.stored);
        let most = is_no_longer_kept.then_some(after);
        if self.asked.nics.is_none() && !matches!(self.change, SpecChange::Patch(_)) {
            let before = by_default(&self.stored, self.origins);
            return self.replace_nics(silent, before, after, most);
        }
        let (stored, asked) = (&self.stored.nics, &mut self.asked.nics);
        for name in silent {
            let had = stored.as_ref().and_then(|nics| nics.get(name));
            let nic = asked.as_mut().and_then(|nics| nics.get_mut(name));
            let path = path::reach(name);
            if let (Some(had), Some(nic), Some(origin)) = (had, nic, self.origins.get(&path)) {
                let had = had.reach();
                nic.reach = Some(most.map_or(had, |most| had.min(most)));
                self.kept.insert(path, *origin);
            }
        }
    }

    /// The default interface for a whole spec that names none. That says nothing about the network, so
    /// it reaches no further than the widest that the VM had, or than a VM like it does by default.
    fn replace_nics(&mut self, silent: &[Name], before: Reach, after: Reach, most: Option<Reach>) {
        let stored = || self.stored.nics.iter().flatten();
        let widest = stored().map(|(_, nic)| nic.reach()).max();
        let by_default = stored().filter(|(name, _)| silent.contains(name));
        let kept = by_default.max_by_key(|(_, nic)| nic.reach());
        let kept = kept.and_then(|(name, nic)| {
            let reach = most.map_or(nic.reach(), |most| nic.reach().min(most));
            Some((reach, *self.origins.get(&path::reach(name))?))
        });
        let built_in = FieldOrigin::from(SettingOrigin::BuiltIn);
        let had = (widest.unwrap_or(before), built_in);
        let kept = kept.filter(|(reach, _)| *reach >= after);
        // Without either, it gets today's default, which a grant can still cut.
        let Some((reach, origin)) = kept.or(Some(had).filter(|(reach, _)| *reach < after)) else {
            return;
        };
        let mut nics = built_in::nics();
        for (name, nic) in &mut nics {
            nic.reach = Some(reach);
            self.kept.insert(path::reach(name), origin);
        }
        self.asked.nics = Some(nics);
        self.kept.insert(path::NICS.to_owned(), built_in);
    }
}

impl EachField for Keep<'_> {
    type Break = std::convert::Infallible;

    fn field<T: Clone + PartialEq>(
        &mut self,
        path: &'static str,
        pick: Pick<T>,
    ) -> ControlFlow<std::convert::Infallible> {
        // Counts only when a VM is made, so today's default says nothing about this one.
        if path == path::AGENT_INSTALL && pick(&mut self.asked).is_none() {
            self.put_back(path, pick);
        } else if self.origins.contains_key(path) {
            self.keep(path, pick);
        }
        ControlFlow::Continue(())
    }

    fn depends_on_lifetime<T: Clone + PartialEq>(
        &mut self,
        path: &'static str,
        pick: Pick<T>,
    ) -> ControlFlow<std::convert::Infallible> {
        let is_ephemeral = |spec| Words::of(spec).lifetime().is_ephemeral();
        let (before, after) = (is_ephemeral(&self.stored), is_ephemeral(&self.asked));
        if before == after {
            return self.field(path, pick);
        }
        // Otherwise a timer would delete what nobody may delete. This also holds for what somebody
        // chose, which a whole spec takes back by not repeating it.
        if path == path::PROTECTED && after && self.stored.protected == Some(true) {
            self.keep(path, pick);
            return ControlFlow::Continue(());
        }
        // It was the default for the other kind of VM.
        if self.origins.contains_key(path) && self.is_left_alone(path, pick) {
            *pick(&mut self.asked) = None;
        }
        ControlFlow::Continue(())
    }
}

impl SpecChange<'_> {
    /// Whether this is a patch that says anything about the field.
    pub(crate) fn names(self, path: &str) -> bool {
        let Self::Patch(mut at) = self else {
            return false;
        };
        for name in path.split('.') {
            let Value::Object(fields) = at else {
                return true;
            };
            let Some(field) = fields.get(name) else {
                return false;
            };
            at = field;
        }
        true
    }
}

/// The latest that a new VM is deleted which has a hard end.
fn hard_end(most: &VmLimits) -> Option<u64> {
    let ends = [most.ttl_seconds, most.delete_after_seconds];
    ends.into_iter().flatten().min()
}

struct Fill<'a> {
    levels: &'a [Level<'a>],
    origins: Origins,
    /// How long the VM lived until now, if it is there already.
    lived: Option<Lifetime>,
}

impl Fill<'_> {
    /// Cuts the default if a level allows no more than that.
    fn limited<T: Ord + Copy>(
        &mut self,
        path: &str,
        field: &mut Option<T>,
        of: impl Fn(&VmDefaults) -> Option<T>,
        built_in: T,
        limit: impl Fn(&VmLimits) -> Option<T>,
    ) {
        if field.is_some() {
            return;
        }
        self.field(path, field, of, built_in);
        self.cut_to(path, field, limit);
    }

    fn cut_to<T: Ord + Copy>(
        &mut self,
        path: &str,
        field: &mut Option<T>,
        limit: impl Fn(&VmLimits) -> Option<T>,
    ) {
        if let Some((by, most)) = strictest(self.levels, limit) {
            self.cut(path, field, by.into(), most);
        }
    }

    fn field<T>(
        &mut self,
        path: &str,
        field: &mut Option<T>,
        of: impl Fn(&VmDefaults) -> Option<T>,
        built_in: T,
    ) {
        self.set(path, field, of);
        if field.is_none() {
            *field = Some(built_in);
            let origin = SettingOrigin::BuiltIn.into();
            self.origins.insert(path.to_owned(), origin);
        }
    }

    /// Only what somebody has set as a default.
    fn set<T>(&mut self, path: &str, field: &mut Option<T>, of: impl Fn(&VmDefaults) -> Option<T>) {
        if field.is_some() {
            return;
        }
        let mut levels = self.levels.iter();
        let set = levels.find_map(|level| Some((level.origin, of(level.defaults)?)));
        if let Some((from, value)) = set {
            *field = Some(value);
            self.origins.insert(path.to_owned(), from.into());
        }
    }

    /// Before everything else, because other defaults depend on it.
    fn lifetime(&mut self, spec: &mut VmSpec, asker: Asker) {
        let mut words = Words::of(spec).translated();
        // Only for whoever may not have more, the longest that its grant allows.
        let must_end = match asker {
            Asker::Guest {
                persistent: false,
                max_ttl_seconds,
                ..
            } => Some(max_ttl_seconds),
            Asker::Guest { .. } | Asker::Person | Asker::Manager => None,
        };
        if asker == Asker::Manager && self.lived.is_none() {
            words.persistent.get_or_insert(true);
        }
        if words.persistent.is_none() {
            let (path, persistent) = (path::PERSISTENT, &mut words.persistent);
            let of = |defaults: &VmDefaults| defaults.persistent;
            self.field(path, persistent, of, built_in::PERSISTENT);
            if self.lived.is_none_or(Lifetime::is_ephemeral) {
                if let Some((by, may)) = strictest(self.levels, |most| most.persistent) {
                    self.cut(path, persistent, by.into(), may);
                }
            } else if *persistent == Some(false) {
                // A default is for new VMs. Whoever takes back that this one stays has not said that
                // it may be deleted, so that remains a choice.
                *persistent = Some(true);
                self.origins.remove(path);
            }
            if must_end.is_some() {
                self.cut(path, persistent, CutBy::Grant, false);
            }
        }
        if words.persistent == Some(false) {
            if words.on_expire.take().is_some() {
                let (path, hour) = (path::DELETE_AFTER, built_in::DELETE_AFTER_SECONDS);
                let end = &mut words.delete_after;
                self.limited(path, end, |_| None, hour, hard_end);
                if let Asker::Guest {
                    max_ttl_seconds, ..
                } = asker
                {
                    self.cut(path, end, CutBy::Grant, max_ttl_seconds);
                }
            }
            // A hard end counts from when the VM was made, so for one that is there it could be over.
            let is_new = self.lived.is_none();
            // Whoever names a hard end has said how the VM ends. One that a limit fills in only makes
            // sure that it does, and the VM may be one that nobody uses long before that.
            let is_end_chosen = words.delete_after.is_some();
            // A guest gives its VMs work that may not look like use. So beside a hard end they get only
            // timers that somebody has set, whoever fills that end in.
            let is_for_guest = matches!(asker, Asker::Guest { .. });
            if is_new {
                let of_limits = strictest(self.levels, |most| most.delete_after_seconds);
                let of_limits = of_limits.map(|(by, most)| (by.into(), most));
                let of_grant = must_end.map(|most| (CutBy::Grant, most));
                // Another node knows of a grant only the time that the home node decided on, and that can
                // come from a limit. So the limit goes first where both are the same.
                let most = of_limits.into_iter().chain(of_grant);
                let (path, end) = (path::DELETE_AFTER, &mut words.delete_after);
                // A grant that allows no time at all refuses the VM, and says why.
                let most = most.min_by_key(|(_, most)| *most);
                self.most(path, end, most.map(|(by, most)| (by, most.max(1))));
                if let Some((by, most)) = strictest(self.levels, |most| most.ttl_seconds) {
                    self.cut(path, end, by.into(), most);
                }
            }
            let is_open = words.delete_after.is_none();
            let mut timer = |path,
                             timer: &mut _,
                             of: fn(&VmDefaults) -> Option<u64>,
                             usual,
                             limit: fn(&VmLimits) -> Option<u64>| {
                if is_open || is_new && !is_end_chosen && !is_for_guest {
                    // Without a hard end, nothing else would ever delete it.
                    self.limited(path, timer, of, usual, limit);
                } else if is_new {
                    if timer.is_none() && !is_end_chosen {
                        self.set(path, timer, of);
                        self.cut_to(path, timer, limit);
                    }
                    let most = strictest(self.levels, limit);
                    self.most(path, timer, most.map(|(by, most)| (by.into(), most)));
                }
            };
            timer(
                path::IDLE_TIMEOUT,
                &mut words.idle,
                |defaults| defaults.idle_timeout_seconds,
                built_in::IDLE_TIMEOUT_SECONDS,
                |most| most.idle_timeout_seconds,
            );
            timer(
                path::KEEP_STOPPED,
                &mut words.keep_stopped,
                |defaults| defaults.keep_stopped_seconds,
                built_in::KEEP_STOPPED_SECONDS,
                |most| most.keep_stopped_seconds,
            );
        }
        words.write_to(spec);
    }

    /// For a timer that has a limit and that nobody has set.
    fn most(&mut self, path: &str, timer: &mut Option<u64>, most: Option<(CutBy, u64)>) {
        if timer.is_none()
            && let Some((by, most)) = most
        {
            *timer = Some(most.min(MAX_EPHEMERAL_SECONDS));
            let origin = FieldOrigin {
                from: SettingOrigin::Limit,
                cut_by: Some(by),
            };
            self.origins.insert(path.to_owned(), origin);
        }
    }

    /// Whoever said nothing is not refused for a default. Levels that allow nothing together leave
    /// it, so that the limits refuse the VM.
    fn agent(&mut self, install: &mut Option<AgentInstall>) {
        if install.is_some() {
            return;
        }
        let path = path::AGENT_INSTALL;
        self.field(
            path,
            install,
            |defaults| defaults.agent.install,
            built_in::AGENT_INSTALL,
        );
        let is_allowed = |other: &&AgentInstall| who_forbids(**other, self.levels).is_none();
        let other = AgentInstall::ALL.iter().find(is_allowed);
        if let Some(value) = install
            && let Some(by) = who_forbids(*value, self.levels)
            && let (Some(other), Some(origin)) = (other, self.origins.get_mut(path))
        {
            (*value, origin.cut_by) = (*other, Some(by.into()));
        }
    }

    fn cut<T: PartialOrd>(&mut self, path: &str, field: &mut Option<T>, by: CutBy, most: T) {
        if let (Some(value), Some(origin)) = (field, self.origins.get_mut(path))
            && *value > most
        {
            *value = most;
            origin.cut_by = Some(by);
        }
    }
}

/// The pattern names every field, so that a new one does not compile before somebody has decided
/// whether it has a default. One that has is in [`each_field`] too.
pub(crate) fn fill(
    mut spec: VmSpec,
    origins: Origins,
    lived: Option<Lifetime>,
    asker: Asker,
    levels: &[Level<'_>],
) -> Completed {
    let mut fill = Fill {
        levels,
        origins,
        lived,
    };
    fill.lifetime(&mut spec, asker);
    let lifetime = Words::of(&spec).lifetime();
    let VmSpec {
        cpu:
            CpuSpec {
                vcpus,
                model,
                nested,
                weight,
            },
        memory: MemorySpec { mib },
        nics,
        agent: AgentSpec { install },
        run_strategy,
        stop: StopSpec {
            graceful_timeout_seconds: graceful,
        },
        // The order means something only if the VM starts with its host.
        autostart: AutostartSpec {
            enabled: autostart,
            order: _,
        },
        // Has its values already.
        persistent: _,
        idle_timeout_seconds: _,
        keep_stopped_seconds: _,
        delete_after_seconds: _,
        ttl_seconds: _,
        on_expire: _,
        protected,
        // Absent means something else than a value.
        arch: _,
        cloud_init: _,
        delegate: _,
        // Always there.
        firmware: _,
        disks: _,
        placement: _,
    } = &mut spec;
    fill.limited(
        path::VCPUS,
        vcpus,
        |_| None,
        built_in::VCPUS,
        |most| most.vcpus,
    );
    fill.field(path::CPU_MODEL, model, |_| None, built_in::CPU_MODEL);
    fill.field(path::NESTED, nested, |_| None, built_in::NESTED);
    let is_kept = weight.is_some();
    fill.limited(
        path::CPU_WEIGHT,
        weight,
        |_| None,
        USUAL_CPU_WEIGHT,
        |most| most.cpu_weight,
    );
    if let Asker::Guest { cpu_weight, .. } = asker
        && !is_kept
    {
        fill.cut(path::CPU_WEIGHT, weight, CutBy::Grant, cpu_weight);
    }
    fill.limited(
        path::MEMORY,
        mib,
        |_| None,
        built_in::MEMORY,
        |most| most.memory_mib,
    );
    fill.field(path::NICS, nics, |_| None, built_in::nics());
    fill.agent(install);
    fill.field(
        path::RUN_STRATEGY,
        run_strategy,
        |_| None,
        built_in::RUN_STRATEGY,
    );
    fill.field(
        path::GRACEFUL,
        graceful,
        |defaults| defaults.stop.graceful_timeout_seconds,
        built_in::GRACEFUL_TIMEOUT_SECONDS,
    );
    fill.field(path::AUTOSTART, autostart, |_| None, built_in::AUTOSTART);
    let by_default = built_in::protected(asker, lifetime);
    fill.field(path::PROTECTED, protected, |_| None, by_default);
    for (name, nic) in nics.iter_mut().flatten() {
        let NicSpec {
            reach,
            // Always there.
            network: _,
            forwards: _,
            // Chosen by the node.
            mac: _,
        } = nic;
        let path = path::reach(name);
        let is_kept = reach.is_some();
        let by_default = built_in::reach(lifetime, &fill.origins);
        fill.field(&path, reach, |_| None, by_default);
        // What a VM has by default, its grant allowed when it came.
        if let Asker::Guest { reach: most, .. } = asker
            && !is_kept
        {
            fill.cut(&path, reach, CutBy::Grant, most);
        }
    }
    Completed {
        spec: CompleteSpec(spec),
        origins: fill.origins,
    }
}
