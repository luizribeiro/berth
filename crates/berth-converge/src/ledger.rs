use std::{
    collections::BTreeMap,
    fs, io,
    io::Write as _,
    path::{Path, PathBuf},
};

use berth_api::{Manifest, Metadata, OnRemove};
use berth_types::Name;
use serde::{Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
#[error("cannot remember which VMs and volumes were declared, in {}: {error}", path.display())]
pub struct LedgerError {
    path: PathBuf,
    error: io::Error,
}

/// A VM or a volume that a manifest declares, or declared.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Declared {
    pub project: Name,
    pub name: Name,
    pub on_remove: OnRemove,
    /// Of a VM, once it is there. Somebody else can delete it and make another one of that name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Known {
    vms: Vec<Declared>,
    /// By id, because every node can have a volume of this name, and one that is deleted by hand can
    /// get a successor. Without those that keep their data.
    volumes: BTreeMap<String, Declared>,
}

/// The VMs and volumes that this converger has declared so far. Another node's converger may use the
/// same manager, so the tag of a VM does not say whose manifest it is missing from. It also keeps
/// what an entry said about its removal, because the entry is gone by then.
#[derive(Debug, Default)]
pub struct Ledger {
    path: Option<PathBuf>,
    known: Known,
}

impl Ledger {
    pub fn open(directory: Option<&Path>, manager: &Name) -> Result<Self, LedgerError> {
        let Some(directory) = directory else {
            return Ok(Self::default());
        };
        let path = directory.join(format!("{manager}.json"));
        let known = match fs::read(&path) {
            Ok(text) => serde_json::from_slice(&text).map_err(io::Error::other),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Known::default()),
            Err(error) => Err(error),
        };
        match known {
            Ok(known) => Ok(Self {
                path: Some(path),
                known,
            }),
            Err(error) => Err(LedgerError { path, error }),
        }
    }

    /// Adds what a manifest declares. Done before any of it is created, so that nothing is forgotten
    /// when the converger is killed.
    pub fn declare(mut self, manifest: &Manifest) -> Result<Self, LedgerError> {
        for (name, vm) in &manifest.vms {
            let new = Declared {
                project: vm.project.clone(),
                name: name.clone(),
                on_remove: vm.on_remove,
                id: None,
            };
            match self.known.vms.iter_mut().find(|old| old.is(&new)) {
                Some(old) => old.on_remove = new.on_remove,
                None => self.known.vms.push(new),
            }
        }
        // The entry may be about another volume of that name. If it is about this one, the volume
        // must not go as an earlier entry said, even if this manifest gets no further than here.
        self.known.volumes.retain(|_, old| {
            let entry = manifest.volumes.get(&old.name);
            entry.is_none_or(|entry| {
                entry.project != old.project || entry.on_remove == old.on_remove
            })
        });
        self.save()?;
        Ok(self)
    }

    /// The VMs that were declared once and are not in this manifest.
    pub fn removed_vms(&self, manifest: &Manifest) -> Vec<Declared> {
        let is_declared = |old: &&Declared| {
            let entry = manifest.vms.get(&old.name);
            entry.is_some_and(|entry| entry.project == old.project)
        };
        let vms = self.known.vms.iter();
        vms.filter(|old| !is_declared(old)).cloned().collect()
    }

    pub fn has_vm(&self, vm: &Metadata) -> bool {
        let mut vms = self.known.vms.iter();
        vms.any(|old| {
            (Some(&old.project), &old.name) == (vm.project.as_ref(), &vm.name) && old.can_be(vm)
        })
    }

    /// Remembers which VM the entry is about, or with `None` that this is open.
    pub fn identify_vm(
        &mut self,
        project: &Name,
        name: &Name,
        id: Option<&str>,
    ) -> Result<(), LedgerError> {
        let mut vms = self.known.vms.iter_mut();
        match vms.find(|old| (&old.project, &old.name) == (project, name)) {
            Some(known) if known.id.as_deref() != id => known.id = id.map(ToOwned::to_owned),
            _ => return Ok(()),
        }
        self.save()
    }

    pub fn forget_vm(&mut self, vm: &Declared) -> Result<(), LedgerError> {
        self.known.vms.retain(|old| !old.is(vm));
        self.save()
    }

    /// What should happen to a volume whose entry is gone.
    pub fn volume(&self, id: &str) -> OnRemove {
        let known = self.known.volumes.get(id);
        known.map(|volume| volume.on_remove).unwrap_or_default()
    }

    /// Remembers what the entry of this volume says.
    pub fn declare_volume(
        &mut self,
        volume: &Metadata,
        on_remove: OnRemove,
    ) -> Result<(), LedgerError> {
        if on_remove == self.volume(&volume.id) {
            return Ok(());
        }
        let Some(project) = volume
            .project
            .as_ref()
            .filter(|_| on_remove != OnRemove::KeepData)
        else {
            return self.forget_volume(&volume.id);
        };
        let new = Declared {
            project: project.clone(),
            name: volume.name.clone(),
            on_remove,
            id: None,
        };
        self.known.volumes.insert(volume.id.clone(), new);
        self.save()
    }

    /// For volumes that are gone.
    pub fn forget_volume(&mut self, id: &str) -> Result<(), LedgerError> {
        match self.known.volumes.remove(id) {
            Some(_) => self.save(),
            None => Ok(()),
        }
    }

    fn save(&self) -> Result<(), LedgerError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        write(path, &self.known).map_err(|error| LedgerError {
            path: path.clone(),
            error,
        })
    }
}

impl Declared {
    /// Whether the entry can have been about this one of the VMs that have its name.
    pub fn can_be(&self, vm: &Metadata) -> bool {
        self.id.as_ref().is_none_or(|id| *id == vm.id)
    }

    fn is(&self, other: &Self) -> bool {
        (&self.project, &self.name) == (&other.project, &other.name)
    }
}

fn write(path: &Path, known: &Known) -> io::Result<()> {
    let directory = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut file, known)?;
    file.flush()?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn what_leaves_the_manifest_keeps_its_last_wish() {
        let state = tempfile::tempdir().unwrap();
        let manager = "nix".parse().unwrap();
        let open = || Ledger::open(Some(&state.path().join("new")), &manager).unwrap();
        let vm = |entry| -> Manifest {
            serde_json::from_value(json!({ "vms": { "web": entry } })).unwrap()
        };
        let web = |on_remove| vm(json!({ "spec": {}, "onRemove": on_remove }));
        let nothing = Manifest::default();

        open().declare(&web("release")).unwrap();
        open().declare(&web("deleteData")).unwrap();
        assert!(open().removed_vms(&web("keepData")).is_empty());
        let removed = open().removed_vms(&nothing);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].on_remove, OnRemove::DeleteData);

        // The same name in another project is another VM.
        let moved = vm(json!({ "spec": {}, "project": "lab" }));
        assert_eq!(open().removed_vms(&moved), removed);

        open().forget_vm(&removed[0]).unwrap();
        assert!(open().removed_vms(&nothing).is_empty());
    }

    #[test]
    fn a_damaged_ledger_is_not_an_empty_one() {
        let state = tempfile::tempdir().unwrap();
        fs::write(state.path().join("nix.json"), "[{").unwrap();
        assert!(Ledger::open(Some(state.path()), &"nix".parse().unwrap()).is_err());
    }
}
