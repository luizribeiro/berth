use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use serde::{Deserialize, Serialize};

use crate::{Cap, CapSet, Limits, Offer, PlatformFacts};

/// What a backend declares for one platform.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapReport {
    pub caps: CapSet,
    /// Works, but is never used for placement unless a spec opts in.
    pub experimental: CapSet,
    pub unavailable: BTreeMap<Cap, Unavailability>,
    /// Pairs that one VM cannot use together.
    pub conflicts: Vec<(Cap, Cap)>,
    pub limits: Limits,
    pub relaxations: BTreeSet<Relaxation>,
    /// The CPU models that a guest can have here. Empty without [`Cap::CpuModels`].
    pub cpu_models: BTreeSet<String>,
    /// Those of them that a guest with VMs of its own can have.
    pub nested_cpu_models: BTreeSet<String>,
    /// Why this host cannot run any VM with the backend.
    pub blocked: Vec<Unavailability>,
}

impl CapReport {
    pub fn new(caps: CapSet, limits: Limits) -> Self {
        Self {
            caps,
            experimental: CapSet::new(),
            unavailable: BTreeMap::new(),
            conflicts: Vec::new(),
            limits,
            relaxations: BTreeSet::new(),
            cpu_models: BTreeSet::new(),
            nested_cpu_models: BTreeSet::new(),
            blocked: Vec::new(),
        }
    }

    /// What is left of it for a VM on the host that the facts are about.
    pub fn offer<F>(&self, facts: &PlatformFacts<F>) -> Offer {
        let caps = self.effective();
        let missing = self.caps.union(&self.experimental);
        let missing = missing.filter(|cap| !caps.contains(cap));
        let lacking =
            missing.filter_map(|&cap| Some((cap.key().to_owned(), self.why_not(cap, &caps)?)));
        Offer {
            backend: facts.backend.clone(),
            arch: facts.host.arch,
            accelerator: None,
            vmm_version: (facts.vmm_version != roost_types::SemVer::new(0, 0, 0))
                .then(|| facts.vmm_version.to_string()),
            lacking: lacking.collect(),
            caps,
            conflicts: self.conflicts.clone(),
            limits: self.limits,
            cpu_models: self.cpu_models.clone(),
            nested_cpu_models: self.nested_cpu_models.clone(),
            blocked: self.blocked.iter().map(ToString::to_string).collect(),
        }
    }

    /// Why a declared capability is not in `usable`. `None` if the reason is that no VM can run here.
    fn why_not(&self, cap: Cap, usable: &CapSet) -> Option<String> {
        if let Some(why) = self.unavailable.get(&cap) {
            return Some(why.to_string());
        }
        if !self.caps.contains(&cap) {
            return Some("it is experimental".to_owned());
        }
        let mut requires = cap.meta().requires.iter();
        let need = requires.find(|need| self.blocked.is_empty() && !usable.contains(need))?;
        Some(format!("it needs {need}, which is missing"))
    }

    /// Declared and usable now. A capability goes when one that it requires goes.
    pub fn effective(&self) -> CapSet {
        if !self.blocked.is_empty() {
            return CapSet::new();
        }
        let mut caps = self.caps.clone();
        caps.retain(|cap| !self.unavailable.contains_key(cap));
        loop {
            let before = caps.len();
            let present = caps.clone();
            caps.retain(|cap| {
                cap.meta()
                    .requires
                    .iter()
                    .all(|need| present.contains(need))
            });
            if caps.len() == before {
                return caps;
            }
        }
    }

    /// Capabilities declared without one they require, which is a mistake in the backend.
    pub fn incomplete(&self) -> Vec<(Cap, Cap)> {
        let declared = self.caps.iter().chain(&self.experimental);
        declared
            .flat_map(|&cap| cap.meta().requires.iter().map(move |&need| (cap, need)))
            .filter(|(_, need)| !self.caps.contains(need) && !self.experimental.contains(need))
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Unavailability {
    KernelLacks(String),
    MissingDevice(String),
    MissingProgram(String),
    /// The backend is not made for this kind of host.
    WrongHost(String),
    /// The VMM on this host is too old, too new or built without it.
    VmmLacks(String),
    /// Nobody could find out, so nobody may promise it.
    NotKnown(String),
}

impl fmt::Display for Unavailability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KernelLacks(what) => write!(f, "the kernel has no {what}"),
            Self::MissingDevice(device) => write!(f, "{device} is missing or not accessible"),
            Self::MissingProgram(program) => write!(f, "the program {program} is missing"),
            Self::WrongHost(why) => f.write_str(why),
            Self::VmmLacks(what) => write!(f, "the VMM has no {what}"),
            Self::NotKnown(why) => write!(f, "roost could not find out, because {why}"),
        }
    }
}

/// A named widening of the reference model for a backend that cannot tell two outcomes apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Relaxation {
    PanicIndistinguishable,
    /// The VMM may end while control is lost, and then its exit status does not say why.
    UnheardExit,
}

#[cfg(test)]
mod tests {
    use roost_types::MiB;

    use super::*;

    fn report(caps: impl Into<CapSet>) -> CapReport {
        let limits = Limits {
            max_vcpus: 8,
            max_memory: MiB(4096),
            max_disks: 16,
            max_nics: 1,
        };
        CapReport::new(caps.into(), limits)
    }

    #[test]
    fn an_unavailable_cap_takes_its_dependents_along() {
        let mut report = report([Cap::BootUefi, Cap::PersistentNvram, Cap::Pause]);
        report
            .unavailable
            .insert(Cap::BootUefi, Unavailability::MissingProgram("OVMF".into()));
        assert_eq!(report.effective(), [Cap::Pause].into());
        assert!(report.incomplete().is_empty());
    }

    #[test]
    fn a_missing_requirement_is_found() {
        assert_eq!(
            report([Cap::PersistentNvram]).incomplete(),
            [(Cap::PersistentNvram, Cap::BootUefi)]
        );
    }
}
