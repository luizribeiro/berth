//! Fills in what nobody said about a VM, before anybody decides about it, and remembers who said
//! what.

use std::{
    collections::BTreeMap,
    ops::{ControlFlow, Deref},
};

use roost_caps::Offer;
use roost_types::{
    AgentDefaults, AgentInstall, AgentLimits, Autostart, CutBy, FieldOrigin, GiB, MiB, Name,
    OnExpire, Origins, PerNodeLimits, Reach, SettingLimits, SettingOrigin, StopDefaults,
    USUAL_CPU_WEIGHT, VmDefaults, VmLimits,
};
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use serde_json::Value;

use crate::{
    AgentSpec, AutostartSpec, CpuModel, CpuSpec, DiskSource, FieldError, MemorySpec, NicSpec,
    PlacementSpec, RunStrategy, StopSpec, VmSize, VmSpec, code, grown_over_limit,
    limits::who_forbids, merge, strictest, validate,
};

/// What a VM gets if nobody says anything.
pub mod built_in {
    use std::collections::BTreeMap;

    use roost_types::{AgentInstall, MiB, Name, OnExpire, Reach};

    use super::Asker;
    use crate::{CpuModel, NicSpec, RunStrategy};

    pub const VCPUS: u16 = 2;
    pub const CPU_MODEL: CpuModel = CpuModel::Host;
    pub const NESTED: bool = false;
    pub const MEMORY: MiB = MiB(2048);
    pub const AGENT_INSTALL: AgentInstall = AgentInstall::On;
    pub const RUN_STRATEGY: RunStrategy = RunStrategy::RerunOnFailure;
    pub const GRACEFUL_TIMEOUT_SECONDS: u32 = 90;
    pub const AUTOSTART: bool = false;
    pub const ON_EXPIRE: OnExpire = OnExpire::Stop;
    /// The interface that a VM gets if nobody says that it should have none.
    pub fn nics() -> BTreeMap<Name, NicSpec> {
        [(Name::default_nic(), NicSpec::default())].into()
    }

    /// Only for a VM that is deleted then. One that stays has no end.
    pub const TTL_SECONDS: u64 = 3600;

    /// What does not stay is there to try something, which may be hostile to the rest of the network.
    pub fn reach(on_expire: OnExpire) -> Reach {
        match on_expire {
            OnExpire::Delete => Reach::Internet,
            OnExpire::Stop => Reach::Lan,
        }
    }

    /// A guest could not take the protection away again.
    pub fn protected(asker: Asker, on_expire: OnExpire) -> bool {
        asker == Asker::Person && on_expire == OnExpire::Stop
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
                missing.map(|(name, _)| path::reach(name))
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
        fill(spec, Origins::new(), Asker::Person, &[]).spec
    }

    /// Only what this spec has and `old` lacks: its new or changed disks and network interfaces, and
    /// another placement. When a VM boots from a disk says nothing about whose data that is. An
    /// interface that reaches less than before is not changed by that, and one that is changed
    /// otherwise reaches more here only if that is new. Everything else is as it is here, except for
    /// nesting: whether that is new is a question about the whole VM, for [`Self::newly_nested`].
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

    pub fn on_expire(&self) -> OnExpire {
        self.0.on_expire.unwrap_or(built_in::ON_EXPIRE)
    }

    /// How long after its creation the VM is deleted, if it is not to stay.
    pub fn deleted_after(&self) -> Option<u64> {
        let is_deleted = self.on_expire() == OnExpire::Delete;
        self.0.ttl_seconds.filter(|_| is_deleted)
    }

    pub fn protected(&self) -> bool {
        let by_default = built_in::protected(Asker::Person, self.on_expire());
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
    /// A guest that has a grant with these ceilings. What it does not say is at most that. What it
    /// says is not changed, and refused if it is more.
    Guest {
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
        if self.spec.portable_arm64() || !self.spec.materialize_images(offers.clone()) {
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
    let completed = checked(fill(asked.clone(), Origins::new(), asker, levels))?;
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
pub fn rewrite(
    stored: &Completed,
    change: SpecChange<'_>,
    asker: Asker,
    levels: &[Level<'_>],
) -> Result<Completed, Vec<FieldError>> {
    let asked = match change {
        SpecChange::Put(spec) | SpecChange::Declared(spec) => spec.clone(),
        SpecChange::Patch(patch) => patched(&stored.spec, patch).map_err(|error| vec![error])?,
    };
    validate(&asked)?;
    let mut keep = Keep {
        change,
        origins: &stored.origins,
        stored: stored.spec.0.clone(),
        asked,
        kept: Origins::new(),
    };
    let silent = keep.silent_reaches();
    let ControlFlow::Continue(()) = each_field(&mut keep);
    keep.keep_reaches(&silent);
    let completed = checked(fill(keep.asked, keep.kept, asker, levels))?;
    if let SpecChange::Put(asked) = change {
        check_repeated(asked, &completed.spec)?;
    }
    let size = |spec| VmSize::of(spec, None);
    within_limits(Some(&size(&stored.spec)), &size(&completed.spec), levels)?;
    Ok(completed)
}

/// Refuses a whole spec with another end that repeats what the VM has only because of its former
/// end. Whether that is a wish or just what was read, nobody can tell. The same request sent again
/// would count as a wish, because it differs then from what the VM has.
fn check_repeated(asked: &VmSpec, got: &CompleteSpec) -> Result<(), Vec<FieldError>> {
    let repeated = [
        (
            path::TTL_SECONDS,
            asked.ttl_seconds.is_none() || asked.ttl_seconds == got.ttl_seconds,
        ),
        (
            path::PROTECTED,
            asked.protected.is_none() || asked.protected == got.protected,
        ),
    ];
    let unclear = repeated.into_iter().filter(|(_, same)| !same);
    let unclear = unclear.map(|(path, _)| path.to_owned());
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
                "the VM has this only because of its former end; leave it out to get what goes \
                      with the new one, or choose it with a PATCH"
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
    pub fn take_end(&mut self, other: &Self) {
        self.spec.0.on_expire = other.spec.0.on_expire;
        self.spec.0.ttl_seconds = other.spec.0.ttl_seconds;
        self.take_origins(other, &[path::ON_EXPIRE, path::TTL_SECONDS]);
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

    /// Whether somebody asked for the protection of this VM.
    pub fn is_protected_by_choice(&self) -> bool {
        self.spec.protected() && !self.origins.contains_key(path::PROTECTED)
    }

    /// For a copy of the VM, without what only one VM can have. It goes on having what the original
    /// had from a default, except that the copy belongs to a person, also if a guest made the
    /// original.
    #[must_use]
    pub fn for_clone(&self) -> Self {
        let mut spec = CompleteSpec(self.spec.for_clone());
        if self.origins.contains_key(path::PROTECTED) {
            let protected = built_in::protected(Asker::Person, spec.on_expire());
            spec.0.protected = Some(protected);
        }
        Self {
            spec,
            origins: self.origins.clone(),
        }
    }
}

/// Checks values that no VM has yet by the rules for those of a VM.
pub fn validate_defaults(defaults: &VmDefaults) -> Result<(), Vec<FieldError>> {
    let level = Level::new(SettingOrigin::Unknown, Some(defaults), None);
    resolve(&VmSpec::default(), Asker::Person, &[level]).map(drop)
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
    validate(&completed.spec)?;
    Ok(completed)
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

    /// The same for a field whose default depends on what happens to the VM at its end.
    fn depends_on_end<T: Clone + PartialEq>(
        &mut self,
        path: &'static str,
        pick: Pick<T>,
    ) -> ControlFlow<Self::Break> {
        self.field(path, pick)
    }
}

/// The only list of these fields, besides the reach of each interface, which has no path that is always
/// the same. One that is missing here is noticed when [`fill`] has a value for it, by a test.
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
    each.field(path::ON_EXPIRE, |spec| &mut spec.on_expire)?;
    each.depends_on_end(path::TTL_SECONDS, |spec| &mut spec.ttl_seconds)?;
    each.depends_on_end(path::PROTECTED, |spec| &mut spec.protected)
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

    fn depends_on_end<T: Clone + PartialEq>(
        &mut self,
        path: &'static str,
        pick: Pick<T>,
    ) -> ControlFlow<&'static str> {
        let may_be_absent = path == path::TTL_SECONDS && self.0.on_expire != Some(OnExpire::Delete);
        if may_be_absent {
            return ControlFlow::Continue(());
        }
        self.field(path, pick)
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
            SpecChange::Patch(patch) => !names(patch, path),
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
                SpecChange::Patch(patch) => !names(patch, &path),
            };
            is_silent && self.origins.contains_key(&path)
        });
        silent.map(|(name, _)| name.clone()).collect()
    }

    /// With another end, a VM can come to reach less by itself, and never more: whoever keeps one that
    /// was only there to try something has not said that it may see the neighbours.
    fn keep_reaches(&mut self, silent: &[Name]) {
        let end = |spec: &VmSpec| spec.on_expire.unwrap_or(built_in::ON_EXPIRE);
        let after = end(&self.asked);
        let most = (end(&self.stored) != after).then(|| built_in::reach(after));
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

    fn depends_on_end<T: Clone + PartialEq>(
        &mut self,
        path: &'static str,
        pick: Pick<T>,
    ) -> ControlFlow<std::convert::Infallible> {
        let end = |spec: &VmSpec| spec.on_expire.unwrap_or(built_in::ON_EXPIRE);
        let (before, after) = (end(&self.stored), end(&self.asked));
        if before == after {
            return self.field(path, pick);
        }
        // Otherwise a new end would delete what nobody may delete. This also holds for what
        // somebody chose, which a whole spec takes back by not repeating it.
        if path == path::PROTECTED
            && after == OnExpire::Delete
            && self.stored.protected == Some(true)
        {
            self.keep(path, pick);
            return ControlFlow::Continue(());
        }
        // It was the default for another end.
        if self.origins.contains_key(path) && self.is_left_alone(path, pick) {
            *pick(&mut self.asked) = None;
        }
        ControlFlow::Continue(())
    }
}

/// Whether a patch says anything about a field.
fn names(patch: &Value, path: &str) -> bool {
    let mut at = patch;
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

struct Fill<'a> {
    levels: &'a [Level<'a>],
    origins: Origins,
}

impl Fill<'_> {
    /// Cuts the default if a level allows no more than that.
    fn limited<T: Ord + Copy>(
        &mut self,
        path: &str,
        field: &mut Option<T>,
        built_in: T,
        limit: impl Fn(&VmLimits) -> Option<T>,
    ) {
        if field.is_some() {
            return;
        }
        self.field(path, field, |_| None, built_in);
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
        if field.is_some() {
            return;
        }
        let mut levels = self.levels.iter();
        let set = levels.find_map(|level| Some((level.origin, of(level.defaults)?)));
        let (from, value) = set.unwrap_or((SettingOrigin::BuiltIn, built_in));
        *field = Some(value);
        let origin = FieldOrigin { from, cut_by: None };
        self.origins.insert(path.to_owned(), origin);
    }

    /// Whoever said nothing is not refused for a default. Levels that allow nothing together leave
    /// it, so that the limits refuse the VM.
    fn agent(&mut self, install: &mut Option<AgentInstall>, built_in: AgentInstall) {
        if install.is_some() {
            return;
        }
        let path = path::AGENT_INSTALL;
        self.field(path, install, |defaults| defaults.agent.install, built_in);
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
    asker: Asker,
    levels: &[Level<'_>],
) -> Completed {
    let portable = spec.portable_arm64();
    if portable {
        spec.arch.get_or_insert(roost_types::Arch::Aarch64);
    }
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
        ttl_seconds,
        on_expire,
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
    let mut fill = Fill { levels, origins };
    fill.limited(path::VCPUS, vcpus, built_in::VCPUS, |most| most.vcpus);
    fill.field(path::CPU_MODEL, model, |_| None, built_in::CPU_MODEL);
    fill.field(path::NESTED, nested, |_| None, built_in::NESTED);
    let is_kept = weight.is_some();
    fill.limited(path::CPU_WEIGHT, weight, USUAL_CPU_WEIGHT, |most| {
        most.cpu_weight
    });
    if let Asker::Guest { cpu_weight, .. } = asker
        && !is_kept
    {
        fill.cut(path::CPU_WEIGHT, weight, CutBy::Grant, cpu_weight);
    }
    fill.limited(path::MEMORY, mib, built_in::MEMORY, |most| most.memory_mib);
    let interfaces = if portable {
        BTreeMap::new()
    } else {
        built_in::nics()
    };
    fill.field(path::NICS, nics, |_| None, interfaces);
    fill.agent(
        install,
        if portable {
            AgentInstall::Off
        } else {
            built_in::AGENT_INSTALL
        },
    );
    let strategy = if portable {
        RunStrategy::Manual
    } else {
        built_in::RUN_STRATEGY
    };
    fill.field(path::RUN_STRATEGY, run_strategy, |_| None, strategy);
    fill.field(
        path::GRACEFUL,
        graceful,
        |defaults| defaults.stop.graceful_timeout_seconds,
        built_in::GRACEFUL_TIMEOUT_SECONDS,
    );
    fill.field(path::AUTOSTART, autostart, |_| None, built_in::AUTOSTART);
    fill.field(path::ON_EXPIRE, on_expire, |_| None, built_in::ON_EXPIRE);
    if *on_expire == Some(OnExpire::Delete) && ttl_seconds.is_none() {
        let ttl = built_in::TTL_SECONDS;
        fill.limited(path::TTL_SECONDS, ttl_seconds, ttl, |most| most.ttl_seconds);
        if let Asker::Guest {
            max_ttl_seconds, ..
        } = asker
        {
            fill.cut(
                path::TTL_SECONDS,
                ttl_seconds,
                CutBy::Grant,
                max_ttl_seconds,
            );
        }
    }
    let end = on_expire.unwrap_or(built_in::ON_EXPIRE);
    let by_default = built_in::protected(asker, end);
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
        fill.field(&path, reach, |_| None, built_in::reach(end));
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
