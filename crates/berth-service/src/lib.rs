//! Services depend on these traits and never on each other. berthd wires them together, so a
//! service can be replaced or tested alone.
//!
//! A method that takes a [`berth_auth::Permit`] begins with `permit.require(<op>)` and reads the
//! object that it is about from the permit, see [`About`]. So what was checked is what is used.

mod about;
mod access;
mod backup;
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
pub use config::{NodeConfig, Seed};
#[cfg(any(test, feature = "testing"))]
pub use deps::SomeServices;
pub use deps::{Backend, Clock, Deps, Late, NodeIdentity, Services, SystemClock};
pub use fleet::{
    FanoutCaller, FanoutReply, FleetService, ForwardReply, ForwardRequest, own_record,
};
pub use needs::{Ask, Needs, UNKNOWN_IMAGE, any_image};
pub use placement::{Admission, ManagedBinding, PlacementService};
pub use storage::{
    BoxRead, ImageContent, ImageSource, ImportImage, KeptVolume, StorageService, VolumeBase,
};
pub use vm::{
    DeleteOptions, Growth, PowerOptions, PowerVerb, StreamFrame, StreamRequest, VmService, VmStream,
};
pub use workload::{GuestRefusals, WorkloadService};

use berth_api::{Problem, ProblemCode};
use berth_auth::{Permit, RequestProof, Signed};
use berth_types::Manager;

// `--force` of `berth vm delete` cuts the power of the VM and says nothing about its manager.
pub const HOW_TO_OVERRIDE: &str =
    "`--force` changes it all the same, and for `berth vm delete` that is `--override-manager`";
const HOW_TO_ADOPT: &str = "`--adopt` takes it over, or `adopt = true` in a manifest";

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

    /// Who manages an object after the write. `current` is absent for a new object, and holds the
    /// manager of one that exists.
    pub fn manager_after(
        &self,
        current: Option<Option<&Manager>>,
    ) -> Result<Option<Manager>, Problem> {
        let Some(current) = current else {
            return if self.release {
                Err(Problem::new(
                    ProblemCode::NotFound,
                    "there is nothing to release",
                ))
            } else {
                Ok(self.manager.clone())
            };
        };
        match (current, &self.manager) {
            (Some(current), manager)
                if manager.as_ref() != Some(current) && !self.overrides(current) =>
            {
                let detail = format!("{current} manages this object");
                Err(Problem::new(ProblemCode::ManagedByOther, detail).with_hint(HOW_TO_OVERRIDE))
            }
            _ if self.release => Ok(None),
            (None, Some(_)) if !self.adopt => Err(Problem::new(
                ProblemCode::ExistsUnmanaged,
                "the object exists and has no manager",
            )
            .with_hint(HOW_TO_ADOPT)),
            (current, manager) => Ok(manager.as_ref().or(current).cloned()),
        }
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
