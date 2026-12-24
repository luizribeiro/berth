use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{Cap, CapSet, Limits};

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
        }
    }

    /// Declared and usable now. A capability goes when one that it requires goes.
    pub fn effective(&self) -> CapSet {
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
    use berth_types::MiB;

    use super::*;

    fn report(caps: impl Into<CapSet>) -> CapReport {
        let limits = Limits {
            max_vcpus: 8,
            max_memory: MiB(4096),
            max_vms: None,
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
