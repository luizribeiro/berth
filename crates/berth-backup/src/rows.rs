use std::collections::BTreeSet;

use berth_store::Record;
use berth_types::{Name, SeriesId, Sha256, UniqueName, VmId};
use serde::{Deserialize, Serialize};

/// A directory that had backups. If it has none any more, its disk is not there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RootRow {
    pub name: Name,
    pub path: String,
}

impl Record for RootRow {
    const KIND: &'static str = "backupRoot";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.name.to_string()
    }
}

/// What the next backup of a VM goes on with. Without it, it stores everything again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesRow {
    pub vm: VmId,
    pub root: Name,
    pub series: SeriesId,
    /// The public half of its key. This node has no other.
    pub recipient: String,
    /// The digest of the other half, encrypted to the readers.
    pub key: Sha256,
    /// The digests of the recovery keys.
    pub readers: BTreeSet<Sha256>,
    pub digest_key: [u8; 32],
    /// What is encrypted together with the key.
    pub label: String,
}

impl SeriesRow {
    pub fn key_of(vm: VmId, root: &Name) -> String {
        format!("{vm}/{root}")
    }
}

impl Record for SeriesRow {
    const KIND: &'static str = "backupSeries";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        Self::key_of(self.vm, &self.root)
    }
}

/// What a VM was called when it was backed up last. The store says that to nobody, and the VM may be
/// gone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NameRow {
    pub vm: VmId,
    pub name: Name,
    pub project: UniqueName,
}

impl Record for NameRow {
    const KIND: &'static str = "backedUpVm";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.vm.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_of_every_version_can_be_read() {
        berth_forms::check_rows!(RootRow, SeriesRow, NameRow);
    }
}
