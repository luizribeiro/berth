//! Makes the API agree with a manifest. It uses the same calls a user would, so a declared object
//! is no different from one made by hand.

mod failpoint;
mod kinds;
mod ledger;
mod local;
mod report;
mod run;
mod vms;

use berth_api::FieldError;
use berth_client::ClientError;

pub use report::{ObjectReport, Outcome, Report};
pub use run::{ApplyOptions, fleet, run};

#[derive(Debug, thiserror::Error)]
pub enum ApplyError {
    #[error("the manifest is not valid: {}", list(.0))]
    Invalid(Vec<FieldError>),
    /// Without one, nothing that this makes could be told from what a person made.
    #[error("the client has no manager to act as")]
    Manager,
    /// Nothing more can be applied. Failures of single objects are in the report.
    #[error(transparent)]
    Client(#[from] ClientError),
}

fn list(errors: &[FieldError]) -> String {
    let errors: Vec<_> = errors.iter().map(ToString::to_string).collect();
    errors.join("; ")
}
