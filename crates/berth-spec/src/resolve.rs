//! Fills in what nobody said about a VM, before anybody decides about it, and remembers who said
//! what.

use std::{
    collections::BTreeMap,
    ops::{ControlFlow, Deref},
};

use berth_types::{Autostart, FieldOrigin, MiB, Name, Origins, SettingOrigin, VmDefaults};
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use serde_json::Value;

use crate::{
    AutostartSpec, CpuModel, CpuSpec, FieldError, MemorySpec, NicSpec, PlacementSpec, RunStrategy,
    StopSpec, VmSpec, code, merge, validate,
};

/// What a VM gets if nobody says anything.
pub mod built_in {
    use berth_types::MiB;

    use crate::{CpuModel, RunStrategy};

    pub const VCPUS: u16 = 2;
    pub const CPU_MODEL: CpuModel = CpuModel::Host;
    pub const MEMORY: MiB = MiB(2048);
    pub const RUN_STRATEGY: RunStrategy = RunStrategy::Always;
    pub const GRACEFUL_TIMEOUT_SECONDS: u32 = 90;
    pub const AUTOSTART: bool = false;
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
        match each_field(&mut Missing(&mut spec)) {
            ControlFlow::Break(path) => Err(FieldError {
                path: path.to_owned(),
                code: code::REQUIRED.to_owned(),
                message: "is missing in a complete spec".to_owned(),
            }),
            ControlFlow::Continue(()) => Ok(Self(spec)),
        }
    }
}

impl<'de> Deserialize<'de> for CompleteSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let spec = VmSpec::deserialize(deserializer)?;
        Self::try_from(spec).map_err(D::Error::custom)
    }
}

impl CompleteSpec {
    /// Fills in only what berth itself would, and checks nothing. Whoever decides about a VM needs
    /// the settings of its fleet as well, so there is none of this outside of tests.
    #[cfg(any(test, feature = "testing"))]
    pub fn built_in(spec: VmSpec) -> Self {
        fill(spec, Origins::new(), &[]).spec
    }

    /// Only what this spec has and `old` lacks: its new or changed disks and network interfaces, and
    /// another placement. Everything else is as it is here.
    #[must_use]
    pub fn added_to(&self, old: &Self) -> Self {
        let mut added = self.0.clone();
        (added.disks).retain(|name, disk| old.disks.get(name) != Some(disk));
        if let Some(nics) = &mut added.nics {
            nics.retain(|name, nic| old.nics().get(name) != Some(nic));
        }
        if added.placement == old.placement {
            added.placement = PlacementSpec::default();
        }
        Self(added)
    }

    pub fn into_inner(self) -> VmSpec {
        self.0
    }

    pub fn vcpus(&self) -> u16 {
        self.0.cpu.vcpus.unwrap_or(built_in::VCPUS)
    }

    pub fn cpu_model(&self) -> &CpuModel {
        self.0.cpu.model.as_ref().unwrap_or(&built_in::CPU_MODEL)
    }

    pub fn memory(&self) -> MiB {
        self.0.memory.mib.unwrap_or(built_in::MEMORY)
    }

    pub fn nics(&self) -> &BTreeMap<Name, NicSpec> {
        const NONE: &BTreeMap<Name, NicSpec> = &BTreeMap::new();
        self.0.nics.as_ref().unwrap_or(NONE)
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

    /// None of it has a default that comes from elsewhere, so changing it leaves a spec complete.
    pub fn placement_mut(&mut self) -> &mut PlacementSpec {
        &mut self.0.placement
    }

    /// A disk has no default that depends on the others, so changing them leaves a spec complete.
    pub fn disks_mut(&mut self) -> &mut BTreeMap<Name, crate::DiskSpec> {
        &mut self.0.disks
    }

    /// Nothing in it has a default.
    pub fn cloud_init_mut(&mut self) -> Option<&mut crate::CloudInitSpec> {
        self.0.cloud_init.as_mut()
    }
}

/// Settings that fill in what a VM leaves open.
#[derive(Clone, Copy, Debug)]
pub struct Level<'a> {
    pub origin: SettingOrigin,
    pub defaults: &'a VmDefaults,
}

/// A spec with where its values came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Completed {
    pub spec: CompleteSpec,
    pub origins: Origins,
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
/// project comes before the node and the node before the fleet.
pub fn resolve(asked: &VmSpec, levels: &[Level<'_>]) -> Result<Completed, Vec<FieldError>> {
    validate(asked)?;
    checked(fill(asked.clone(), Origins::new(), levels))
}

/// Makes the spec complete that a VM has after a change.
///
/// What the VM has from a default stays as it is until somebody chooses another value, even if the
/// default has changed: a change says nothing about what it leaves out or repeats. A choice that is
/// taken back, because the new spec lacks it or a patch has `null` for it, gives today's default.
pub fn rewrite(
    stored: &Completed,
    change: SpecChange<'_>,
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
    let ControlFlow::Continue(()) = each_field(&mut keep);
    checked(fill(keep.asked, keep.kept, levels))
}

impl Completed {
    /// For a copy of the VM, without what only one VM can have. It goes on having what the original
    /// had from a default.
    #[must_use]
    pub fn for_clone(&self) -> Self {
        Self {
            spec: CompleteSpec(self.spec.for_clone()),
            origins: self.origins.clone(),
        }
    }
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

type Pick<T> = fn(&mut VmSpec) -> &mut Option<T>;

/// Does something with every field that has a default.
trait EachField {
    type Break;

    fn field<T: Clone + PartialEq>(
        &mut self,
        path: &'static str,
        pick: Pick<T>,
    ) -> ControlFlow<Self::Break>;
}

/// The only list of these fields. One that is missing here is noticed when [`fill`] has a value for
/// it, by a test.
fn each_field<E: EachField>(each: &mut E) -> ControlFlow<E::Break> {
    each.field(path::VCPUS, |spec| &mut spec.cpu.vcpus)?;
    each.field(path::CPU_MODEL, |spec| &mut spec.cpu.model)?;
    each.field(path::MEMORY, |spec| &mut spec.memory.mib)?;
    each.field(path::NICS, |spec| &mut spec.nics)?;
    each.field(path::RUN_STRATEGY, |spec| &mut spec.run_strategy)?;
    each.field(path::GRACEFUL, |spec| {
        &mut spec.stop.graceful_timeout_seconds
    })?;
    each.field(path::AUTOSTART, |spec| &mut spec.autostart.enabled)
}

mod path {
    pub const VCPUS: &str = "cpu.vcpus";
    pub const CPU_MODEL: &str = "cpu.model";
    pub const MEMORY: &str = "memory.mib";
    pub const NICS: &str = "nics";
    pub const RUN_STRATEGY: &str = "runStrategy";
    pub const GRACEFUL: &str = "stop.gracefulTimeoutSeconds";
    pub const AUTOSTART: &str = "autostart.enabled";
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

impl EachField for Keep<'_> {
    type Break = std::convert::Infallible;

    fn field<T: Clone + PartialEq>(
        &mut self,
        path: &'static str,
        pick: Pick<T>,
    ) -> ControlFlow<std::convert::Infallible> {
        let Some(origin) = self.origins.get(path) else {
            return ControlFlow::Continue(());
        };
        let (had, now) = (pick(&mut self.stored), pick(&mut self.asked));
        let is_left_alone = match self.change {
            // Whoever reads a VM and writes it back does not choose what was in it.
            SpecChange::Put(_) => now.is_none() || now == had,
            SpecChange::Declared(_) => now.is_none(),
            SpecChange::Patch(patch) => !names(patch, path),
        };
        if is_left_alone {
            now.clone_from(had);
            self.kept.insert(path.to_owned(), *origin);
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
}

/// The pattern names every field, so that a new one does not compile before somebody has decided
/// whether it has a default. One that has is in [`each_field`] too.
fn fill(mut spec: VmSpec, origins: Origins, levels: &[Level<'_>]) -> Completed {
    let VmSpec {
        cpu: CpuSpec { vcpus, model },
        memory: MemorySpec { mib },
        nics,
        run_strategy,
        stop: StopSpec {
            graceful_timeout_seconds: graceful,
        },
        // The order means something only if the VM starts with its host.
        autostart: AutostartSpec {
            enabled: autostart,
            order: _,
        },
        // Absent means something else than a value.
        arch: _,
        cloud_init: _,
        ttl_seconds: _,
        delegate: _,
        // Always there.
        class: _,
        firmware: _,
        disks: _,
        placement: _,
    } = &mut spec;
    let mut fill = Fill { levels, origins };
    fill.field(path::VCPUS, vcpus, |_| None, built_in::VCPUS);
    fill.field(path::CPU_MODEL, model, |_| None, built_in::CPU_MODEL);
    fill.field(path::MEMORY, mib, |_| None, built_in::MEMORY);
    fill.field(path::NICS, nics, |_| None, BTreeMap::new());
    let strategy = built_in::RUN_STRATEGY;
    fill.field(path::RUN_STRATEGY, run_strategy, |_| None, strategy);
    fill.field(
        path::GRACEFUL,
        graceful,
        |defaults| defaults.stop.graceful_timeout_seconds,
        built_in::GRACEFUL_TIMEOUT_SECONDS,
    );
    fill.field(path::AUTOSTART, autostart, |_| None, built_in::AUTOSTART);
    Completed {
        spec: CompleteSpec(spec),
        origins: fill.origins,
    }
}
