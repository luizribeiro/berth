//! Uses the same calls a user would, so a declared object is no different from one made by hand.
#![allow(clippy::todo)]

use berth_api::{Kind, Manifest, Problem};
use berth_client::{Client, ClientError};
use berth_types::Name;
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplyOptions {
    pub manager: Name,
    /// Delete objects of this manager that the manifest does not name.
    pub prune: bool,
    pub dry_run: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Outcome {
    Created,
    Updated,
    Unchanged,
    Deleted,
    /// Stored, but the VM keeps its old shape until it restarts.
    RestartRequired,
    Failed(Problem),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectReport {
    pub kind: Kind,
    pub project: Option<Name>,
    pub name: Name,
    pub outcome: Outcome,
}

/// One line per object, in the order they were applied.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub objects: Vec<ObjectReport>,
}

impl Report {
    pub fn failed(&self) -> bool {
        self.objects
            .iter()
            .any(|object| matches!(object.outcome, Outcome::Failed(_)))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ApplyError {
    #[error("manifest version {0} is not supported")]
    Version(u32),
    /// Nothing more can be applied. Failures of single objects are in the report.
    #[error(transparent)]
    Client(#[from] ClientError),
}

pub async fn run(
    _client: &Client,
    _manifest: &Manifest,
    _options: &ApplyOptions,
) -> Result<Report, ApplyError> {
    todo!()
}
