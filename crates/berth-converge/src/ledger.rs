use std::{
    fs, io,
    io::Write as _,
    path::{Path, PathBuf},
};

use berth_api::{Manifest, OnRemove};
use berth_types::Name;
use serde::{Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
#[error("cannot remember which VMs were declared, in {}: {error}", path.display())]
pub struct LedgerError {
    path: PathBuf,
    error: io::Error,
}

/// A VM that a manifest declares, or declared.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Declared {
    pub project: Name,
    pub name: Name,
    pub on_remove: OnRemove,
}

/// The VMs that this converger has declared so far. Another node's converger may use the same
/// manager, so the tag of a VM does not say whose manifest it is missing from. It also keeps what
/// the entry said about its removal, because the entry is gone by then.
#[derive(Debug, Default)]
pub struct Ledger {
    path: Option<PathBuf>,
    vms: Vec<Declared>,
}

impl Ledger {
    pub fn open(directory: Option<&Path>, manager: &Name) -> Result<Self, LedgerError> {
        let Some(directory) = directory else {
            return Ok(Self::default());
        };
        let path = directory.join(format!("{manager}.json"));
        let vms = match fs::read(&path) {
            Ok(text) => serde_json::from_slice(&text).map_err(io::Error::other),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error),
        };
        match vms {
            Ok(vms) => Ok(Self {
                path: Some(path),
                vms,
            }),
            Err(error) => Err(LedgerError { path, error }),
        }
    }

    /// Adds the VMs of a manifest. Done before any of them is created, so that none is forgotten
    /// when the converger is killed.
    pub fn declare(mut self, manifest: &Manifest) -> Result<Self, LedgerError> {
        let declared = manifest.vms.iter().map(|(name, vm)| Declared {
            project: vm.project.clone(),
            name: name.clone(),
            on_remove: vm.on_remove,
        });
        for vm in declared {
            self.vms.retain(|old| !old.is(&vm));
            self.vms.push(vm);
        }
        self.save()?;
        Ok(self)
    }

    /// The VMs that were declared once and are not in this manifest.
    pub fn removed(&self, manifest: &Manifest) -> Vec<Declared> {
        let declared = |vm: &&Declared| {
            let entry = manifest.vms.get(&vm.name);
            entry.is_none_or(|entry| entry.project != vm.project)
        };
        self.vms.iter().filter(declared).cloned().collect()
    }

    pub fn knows(&self, project: &Name, name: &Name) -> bool {
        let mut vms = self.vms.iter();
        vms.any(|vm| vm.project == *project && vm.name == *name)
    }

    pub fn forget(&mut self, vm: &Declared) -> Result<(), LedgerError> {
        self.vms.retain(|old| !old.is(vm));
        self.save()
    }

    fn save(&self) -> Result<(), LedgerError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        write(path, &self.vms).map_err(|error| LedgerError {
            path: path.clone(),
            error,
        })
    }
}

impl Declared {
    fn is(&self, other: &Self) -> bool {
        (&self.project, &self.name) == (&other.project, &other.name)
    }
}

fn write(path: &Path, vms: &[Declared]) -> io::Result<()> {
    let directory = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut file, vms)?;
    file.flush()?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn manifest(vms: serde_json::Value) -> Manifest {
        serde_json::from_value(json!({ "vms": vms })).unwrap()
    }

    #[test]
    fn a_vm_that_leaves_the_manifest_keeps_its_last_wish() {
        let state = tempfile::tempdir().unwrap();
        let manager = "nix".parse().unwrap();
        let open = || Ledger::open(Some(&state.path().join("new")), &manager).unwrap();
        let web = |on_remove| json!({ "web": { "spec": {}, "onRemove": on_remove } });

        open().declare(&manifest(web("release"))).unwrap();
        open().declare(&manifest(web("deleteData"))).unwrap();
        assert!(open().removed(&manifest(web("keepData"))).is_empty());
        let removed = open().removed(&manifest(json!({})));
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].on_remove, OnRemove::DeleteData);

        // The same name in another project is another VM.
        let moved = json!({ "web": { "spec": {}, "project": "lab" } });
        assert_eq!(open().removed(&manifest(moved)), removed);

        open().forget(&removed[0]).unwrap();
        assert!(open().removed(&manifest(json!({}))).is_empty());
    }

    #[test]
    fn a_damaged_ledger_is_not_an_empty_one() {
        let state = tempfile::tempdir().unwrap();
        fs::write(state.path().join("nix.json"), "[{").unwrap();
        assert!(Ledger::open(Some(state.path()), &"nix".parse().unwrap()).is_err());
    }
}
