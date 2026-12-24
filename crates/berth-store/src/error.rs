use berth_api::{Problem, ProblemCode};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("the record already exists")]
    Exists,
    #[error("the record does not exist")]
    Missing,
    #[error("the record changed in the meantime")]
    Stale,
    #[error("the stored record is not valid: {0}")]
    Corrupt(String),
    /// Guessing at what a newer berthd meant could lose data, so nothing is read or replaced.
    #[error("newer_schema: {what} has schema {found}, and this berthd knows {known}")]
    NewerSchema {
        what: String,
        found: u32,
        known: u32,
    },
    #[error("another berthd is using this store")]
    InUse,
    #[error("the store closed before the request was finished")]
    Closed,
    #[error("the store cannot be opened: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    /// Lets a closure give up and undo its writes for a reason of its own.
    #[error("{}", .0.detail)]
    Refused(Box<Problem>),
}

impl From<Problem> for StoreError {
    fn from(problem: Problem) -> Self {
        Self::Refused(Box::new(problem))
    }
}

impl From<StoreError> for Problem {
    fn from(error: StoreError) -> Self {
        let code = match error {
            StoreError::Refused(problem) => return *problem,
            StoreError::Exists => ProblemCode::AlreadyExists,
            StoreError::Missing => ProblemCode::NotFound,
            StoreError::Stale => ProblemCode::PreconditionFailed,
            StoreError::InUse | StoreError::Closed => ProblemCode::Unavailable,
            StoreError::Corrupt(_)
            | StoreError::NewerSchema { .. }
            | StoreError::Io(_)
            | StoreError::Sqlite(_) => ProblemCode::Internal,
        };
        Self::new(code, error.to_string())
    }
}
