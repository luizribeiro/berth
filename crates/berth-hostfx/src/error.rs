use std::io;

use berth_privd_proto::{HostRefusal, LaunchError, RefusalKind};

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("{context}: {source}")]
    Io { context: String, source: io::Error },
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
            HostError::Io { source, .. } => match source.kind() {
                io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => RefusalKind::NoSpace,
                _ => RefusalKind::Io,
            },
            HostError::Program { .. } => RefusalKind::Io,
            HostError::Invalid(_) => RefusalKind::Invalid,
            HostError::Missing(_) => RefusalKind::Missing,
        };
        Self::new(kind, error.to_string())
    }
}

impl From<LaunchError> for HostError {
    fn from(error: LaunchError) -> Self {
        Self::Invalid(error.to_string())
    }
}
