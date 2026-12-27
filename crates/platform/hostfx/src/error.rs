use std::{fmt::Display, io};

use roost_privd_proto::{HostRefusal, LaunchError, RefusalKind};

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
    #[error("in use: {0}")]
    Busy(String),
}

impl From<HostError> for HostRefusal {
    fn from(error: HostError) -> Self {
        let kind = match &error {
            HostError::Io { source, .. } => match source.kind() {
                io::ErrorKind::StorageFull
                | io::ErrorKind::QuotaExceeded
                | io::ErrorKind::FileTooLarge => RefusalKind::NoSpace,
                _ => RefusalKind::Io,
            },
            HostError::Program { .. } => RefusalKind::Io,
            HostError::Invalid(_) => RefusalKind::Invalid,
            HostError::Missing(_) => RefusalKind::Missing,
            HostError::Busy(_) => RefusalKind::Busy,
        };
        Self::new(kind, error.to_string())
    }
}

impl From<LaunchError> for HostError {
    fn from(error: LaunchError) -> Self {
        Self::Invalid(error.to_string())
    }
}

pub(crate) trait Context<T> {
    /// Says what was attempted, as in "reading /x".
    fn context(self, action: &str, object: impl Display) -> Result<T, HostError>;
}

impl<T, E: Into<io::Error>> Context<T> for Result<T, E> {
    fn context(self, action: &str, object: impl Display) -> Result<T, HostError> {
        self.map_err(|error| HostError::Io {
            context: format!("{action} {object}"),
            source: error.into(),
        })
    }
}
