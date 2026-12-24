use berth_privd_proto::{HostRefusal, HostRequest, HostResult, RefusalKind};

use crate::{Bundle, Paths, UnitManager};

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("{context}: {source}")]
    Io {
        context: String,
        source: std::io::Error,
    },
    #[error("{program} failed: {detail}")]
    Program { program: String, detail: String },
    #[error("invalid: {0}")]
    Invalid(String),
    #[error("not found: {0}")]
    Missing(String),
}

impl From<HostError> for HostRefusal {
    fn from(error: HostError) -> Self {
        let kind = match &error {
            HostError::Io { source, .. } if source.kind() == std::io::ErrorKind::StorageFull => {
                RefusalKind::NoSpace
            }
            HostError::Io { .. } | HostError::Program { .. } => RefusalKind::Io,
            HostError::Invalid(_) => RefusalKind::Invalid,
            HostError::Missing(_) => RefusalKind::Missing,
        };
        Self::new(kind, error.to_string())
    }
}

/// Carries out requests one at a time.
pub struct Executor<U: UnitManager> {
    paths: Paths,
    bundle: Bundle,
    units: U,
}

impl<U: UnitManager> Executor<U> {
    pub fn new(paths: Paths, bundle: Bundle, units: U) -> Self {
        Self {
            paths,
            bundle,
            units,
        }
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    pub fn bundle(&self) -> &Bundle {
        &self.bundle
    }

    pub fn units(&self) -> &U {
        &self.units
    }

    pub fn handle(&self, _request: HostRequest) -> HostResult {
        todo!()
    }
}
