use std::collections::BTreeMap;

use berth_types::{Arch, MiB};

use crate::Cap;

/// What a VM needs of the backend and the host that run it. Each capability comes with the field of
/// the spec that asks for it.
///
/// Only `berth_spec` makes one, and only [`crate::Offer::refuse`] compares it with a backend.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Needs {
    pub arch: Option<Arch>,
    pub caps: BTreeMap<Cap, String>,
    pub vcpus: u16,
    pub memory: MiB,
    pub disks: u16,
    pub nics: u16,
    /// Absent for whatever the host has.
    pub cpu_model: Option<String>,
}

impl Needs {
    /// The first field that asks for a capability is the one that a refusal names.
    pub fn ask(&mut self, cap: Cap, field: impl Into<String>) {
        self.caps.entry(cap).or_insert_with(|| field.into());
    }
}
