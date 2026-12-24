use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{Cap, CapSet, Limits};

/// What a backend declares for one platform.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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

    pub fn effective(&self) -> CapSet {
        self.caps
            .iter()
            .copied()
            .filter(|cap| !self.unavailable.contains_key(cap))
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
}

#[cfg(test)]
mod tests {
    use berth_types::MiB;

    use super::*;

    #[test]
    fn unavailable_caps_are_not_effective() {
        let limits = Limits {
            max_vcpus: 8,
            max_memory: MiB(4096),
            max_vms: None,
        };
        let mut report = CapReport::new([Cap::BootUefi, Cap::Pause].into(), limits);
        report.unavailable.insert(
            Cap::Pause,
            Unavailability::KernelLacks("userfaultfd".into()),
        );
        assert_eq!(report.effective(), [Cap::BootUefi].into());
    }
}
