//! Services depend on these traits and never on each other. roostd wires them together, so a
//! service can be replaced or tested alone.
//!
//! A method that takes a [`roost_auth::Permit`] begins with `permit.require(<op>)` and reads the
//! object that it is about from the permit, see [`About`]. So what was checked is what is used.

mod about;
mod access;
mod backup;
mod checks;
pub mod config;
mod deps;
pub mod failpoint;
mod fleet;
pub mod moving;
mod needs;
mod placement;
pub mod projects;
pub mod settings;
mod storage;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod transfer;
mod vm;
mod workload;

pub use about::About;
pub use access::{AccessService, NamedPolicy, PolicyVerb, UnixPeer, policy_op};
pub use backup::{BackupService, DiskToTake, FillVolumes, TakeBackup, WantedBackup};
pub use checks::{Checks, Facts, Requester, could, holds, when};
pub use config::{NodeConfig, Seed};
#[cfg(any(test, feature = "testing"))]
pub use deps::SomeServices;
pub use deps::{Backend, BackendSelection, Clock, Deps, Late, NodeIdentity, Services, SystemClock};
pub use fleet::{
    FanoutCaller, FanoutReply, FleetService, ForwardReply, ForwardRequest, own_record,
};
pub use needs::{Ask, Needs, Place, SpecTargets, UNKNOWN_IMAGE, any_image};
pub use placement::{Admission, ManagedBinding, PlacementService};
pub use storage::{
    BoxRead, ImageContent, ImageSource, ImportImage, KeptVolume, StorageService, VolumeBase,
};
pub use vm::{
    DeleteOptions, Growth, InUse, PowerOptions, PowerVerb, StreamFrame, StreamRequest, Users,
    VmService, VmStream,
};
pub use workload::{GuestRefusals, WorkloadService};

use roost_api::{Problem, ProblemCode};
use roost_auth::{Permit, RequestProof, Signed};
use roost_types::Manager;

// `--force` of `roost vm delete` cuts the power of the VM and says nothing about its manager.
pub const HOW_TO_OVERRIDE: &str =
    "`--force` changes it all the same, and for `roost vm delete` that is `--override-manager`";
const HOW_TO_ADOPT: &str = "`--adopt` takes it over, or `adopt = true` in a manifest";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManagedObject {
    Roster,
    Vm,
    Storage,
}

/// Conditions that every write shares.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WriteOptions {
    /// Work out the result without storing it.
    pub dry_run: bool,
    /// Take the object over from another manager. Has no effect without [`Self::permitted_by`].
    pub force: bool,
    /// The manager that the caller was allowed to override.
    pub permitted: Option<Manager>,
    /// Take the object over if it has no manager.
    pub adopt: bool,
    /// Only remove the manager.
    pub release: bool,
    /// The `If-Match` header: refuse if the object has another version.
    pub if_match: Option<String>,
    pub manager: Option<Manager>,
    /// The caller's own signature. A change of the roster keeps it, so that every node can see who
    /// asked for the change.
    pub proof: Option<Signed<RequestProof>>,
}

impl WriteOptions {
    /// Refuses a write that was meant for another version. `current` is absent for a new object.
    pub fn check_version(&self, current: Option<&str>) -> Result<(), Problem> {
        match &self.if_match {
            Some(expected) if current != Some(expected) => Err(Problem::new(
                ProblemCode::PreconditionFailed,
                "the object is not at the version that the request expects",
            )),
            _ => Ok(()),
        }
    }

    /// The permit is about the manager that its target names, and another one can have taken the
    /// object since.
    #[must_use]
    pub fn permitted_by(self, permit: &Permit) -> Self {
        Self {
            permitted: permit.target().managed_by.clone(),
            ..self
        }
    }

    /// Whether the caller takes an object from this manager.
    pub fn overrides(&self, manager: &Manager) -> bool {
        self.force && self.permitted.as_ref() == Some(manager)
    }

    /// Roster edits may release an already unmanaged entry. VM and storage writes still
    /// require adoption when a manager asks for that release.
    pub fn check_manager(
        &self,
        object: ManagedObject,
        current: Option<&Manager>,
    ) -> Result<(), Problem> {
        use ManagedObject::{Roster, Storage, Vm};
        let noun = if object == Vm { "VM" } else { "object" };
        match (current, self.manager.as_ref()) {
            (Some(owner), caller) if caller != Some(owner) && !self.overrides(owner) => {
                let detail = format!("{owner} manages this {noun}");
                let problem = Problem::new(ProblemCode::ManagedByOther, detail);
                Err(match object {
                    Storage => problem,
                    Vm | Roster => problem.with_hint(HOW_TO_OVERRIDE),
                })
            }
            (None, Some(manager)) if !self.adopt => match object {
                Roster if self.release => Ok(()),
                Roster => Err(Problem::new(
                    ProblemCode::ExistsUnmanaged,
                    "the object exists and has no manager",
                )
                .with_hint(HOW_TO_ADOPT)),
                Vm | Storage => {
                    let detail = format!("the {noun} exists, and {manager} did not make it");
                    Err(Problem::new(ProblemCode::ExistsUnmanaged, detail))
                }
            },
            _ => Ok(()),
        }
    }

    /// Who manages a roster entry after the write. `current` is absent for a new entry.
    pub fn manager_after(
        &self,
        current: Option<Option<&Manager>>,
    ) -> Result<Option<Manager>, Problem> {
        if let Some(owner) = current {
            self.check_manager(ManagedObject::Roster, owner)?;
        } else if self.release {
            return Err(Problem::new(
                ProblemCode::NotFound,
                "there is nothing to release",
            ));
        }
        Ok(if self.release {
            None
        } else {
            self.manager.as_ref().or(current.flatten()).cloned()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_object_changes_its_manager_only_when_somebody_says_so() {
        let manager = |text: &str| text.parse::<Manager>().unwrap();
        let (nix, tofu) = (manager("nix"), manager("tofu"));
        let by = |manager: Option<&Manager>, flags: &str| WriteOptions {
            manager: manager.cloned(),
            force: flags.contains("force"),
            permitted: flags.contains("force").then(|| nix.clone()),
            adopt: flags.contains("adopt"),
            release: flags.contains("release"),
            ..WriteOptions::default()
        };
        let new = None;
        let free = Some(None);
        let managed = Some(Some(&nix));
        for (current, options, expected) in [
            (new, by(None, ""), Ok(None)),
            (new, by(Some(&nix), ""), Ok(Some(&nix))),
            (new, by(Some(&nix), "release"), Err(ProblemCode::NotFound)),
            (free, by(None, ""), Ok(None)),
            (free, by(Some(&nix), ""), Err(ProblemCode::ExistsUnmanaged)),
            (
                free,
                by(Some(&nix), "force"),
                Err(ProblemCode::ExistsUnmanaged),
            ),
            (free, by(Some(&nix), "adopt"), Ok(Some(&nix))),
            (free, by(Some(&nix), "release"), Ok(None)),
            (managed, by(Some(&nix), ""), Ok(Some(&nix))),
            (managed, by(Some(&nix), "release"), Ok(None)),
            (managed, by(None, ""), Err(ProblemCode::ManagedByOther)),
            (
                managed,
                by(None, "release"),
                Err(ProblemCode::ManagedByOther),
            ),
            (
                managed,
                by(Some(&tofu), "adopt"),
                Err(ProblemCode::ManagedByOther),
            ),
            (managed, by(None, "force"), Ok(Some(&nix))),
            (managed, by(None, "force release"), Ok(None)),
            (managed, by(Some(&tofu), "force"), Ok(Some(&tofu))),
            (
                Some(Some(&tofu)),
                by(None, "force"),
                Err(ProblemCode::ManagedByOther),
            ),
        ] {
            let result = options.manager_after(current).map_err(|problem| {
                // What a person can type, and not what the API calls it.
                let hint = problem.hint.unwrap_or_default();
                let refused = problem.code != ProblemCode::NotFound;
                assert_eq!(hint.contains("`--"), refused, "{hint}");
                problem.code
            });
            assert_eq!(
                result,
                expected.map(|manager| manager.cloned()),
                "{current:?} {options:?}"
            );
        }
    }

    #[test]
    fn releasing_a_vm_or_storage_object_checks_its_owner_even_when_unmanaged() {
        use ManagedObject::{Storage, Vm};
        let owner = "nix".parse().unwrap();
        let mut options = WriteOptions {
            manager: Some("tofu".parse().unwrap()),
            release: true,
            ..WriteOptions::default()
        };
        for (object, noun, hint) in [(Vm, "VM", Some(HOW_TO_OVERRIDE)), (Storage, "object", None)] {
            let error = options.check_manager(object, Some(&owner)).unwrap_err();
            assert_eq!(error.code, ProblemCode::ManagedByOther);
            assert_eq!(error.detail, format!("nix manages this {noun}"));
            assert_eq!(error.hint.as_deref(), hint);
            let error = options.check_manager(object, None).unwrap_err();
            assert_eq!(error.code, ProblemCode::ExistsUnmanaged);
            assert_eq!(
                error.detail,
                format!("the {noun} exists, and tofu did not make it")
            );
            assert_eq!(error.hint, None);
        }
        options.adopt = true;
        assert_eq!(options.check_manager(Vm, None), Ok(()));
        assert_eq!(options.check_manager(Storage, None), Ok(()));
    }

    #[test]
    fn a_write_for_another_version_is_refused() {
        let options = WriteOptions {
            if_match: Some("7".into()),
            ..WriteOptions::default()
        };
        assert!(options.check_version(Some("7")).is_ok());
        for current in [Some("8"), None] {
            assert_eq!(options.check_version(current).unwrap_err().status, 412);
            assert!(WriteOptions::default().check_version(current).is_ok());
        }
    }
}
