use std::collections::BTreeMap;

use roost_types::{Arch, MiB};

use crate::{BackendId, Cap, CapKey, CapSet, Granted};

/// What a VM needs of the backend and the host that run it. Each capability comes with the field of
/// the spec that asks for it.
///
/// Only `roost_spec` makes one, and only [`crate::Offer`] compares it with a backend.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Needs {
    pub arch: Option<Arch>,
    pub backend: Option<BackendId>,
    pub prefer_backend: Option<BackendId>,
    pub caps: BTreeMap<Cap, String>,
    /// What the VM should have and can do without. No backend is refused for lacking one of these, and
    /// whoever looks at the VM is told.
    pub wishes: BTreeMap<Cap, String>,
    /// Which of `caps` nothing asks for, except that the VM has them already.
    pub kept: CapSet,
    /// What this release does not know. No backend offers it.
    pub unknown: BTreeMap<String, String>,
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
        self.wishes.remove(&cap);
        self.caps.entry(cap).or_insert_with(|| field.into());
    }

    pub fn ask_key(&mut self, key: &CapKey, field: impl Into<String>) {
        match key {
            CapKey::Known(cap) => self.ask(*cap, field),
            CapKey::Unknown(key) => {
                let asks = self.unknown.entry(key.clone());
                asks.or_insert_with(|| field.into());
            }
        }
    }

    pub fn wish(&mut self, cap: Cap, field: impl Into<String>) {
        if !self.caps.contains_key(&cap) {
            self.wishes.entry(cap).or_insert_with(|| field.into());
        }
    }

    /// Makes a need of every wish that the VM was granted. Its guest may have built on it since.
    pub fn keep(&mut self, granted: &CapSet) {
        let wishes = std::mem::take(&mut self.wishes).into_iter();
        let (kept, open): (BTreeMap<_, _>, _) = wishes.partition(|(cap, _)| granted.contains(cap));
        self.wishes = open;
        self.kept.extend(kept.keys());
        // No change of a field would help.
        self.caps
            .extend(kept.into_keys().map(|cap| (cap, String::new())));
    }

    /// The same for all that the record of the VM says.
    pub fn keep_all(&mut self, granted: &Granted) {
        self.keep(&granted.caps);
        for key in &granted.unknown {
            self.unknown.entry(key.clone()).or_default();
        }
    }
}
