use berth_api::{Problem, ProblemCode};
use berth_auth::SignError;
use berth_transport::{DialError, StreamError, UpgradeError};
use berth_types::NodeId;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("{0}")]
    Api(Box<Problem>),
    #[error("cannot reach the node: {0}")]
    Dial(#[from] DialError),
    #[error("no address of node {0} is known")]
    UnknownNode(NodeId),
    #[error("cannot sign the request: {0}")]
    Sign(#[from] SignError),
    #[error("the context is not valid: {0}")]
    Context(String),
    #[error("the node sent a reply that is not valid: {0}")]
    Reply(String),
    /// The request may or may not have taken effect.
    #[error("no answer to a change; the outcome is unknown")]
    UnknownOutcome,
    /// Nothing was changed.
    #[error("the connection was lost: {0}")]
    Lost(String),
    /// Nothing was changed.
    #[error("no answer in time")]
    Timeout,
    #[error(transparent)]
    Stream(#[from] StreamError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl ClientError {
    /// What the server said, if it is the server that refused.
    pub fn problem(&self) -> Option<&Problem> {
        match self {
            Self::Api(problem) => Some(problem),
            _ => None,
        }
    }

    /// Whether the same read may succeed a moment later, for instance after a daemon restarted.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Dial(error) => !matches!(error, DialError::Config(_) | DialError::NotAdmitted(_)),
            Self::Lost(_) | Self::Timeout | Self::UnknownOutcome => true,
            // The clock of this device may be behind the start of a node that has just restarted.
            Self::Api(problem) => {
                problem.code == ProblemCode::ProofStale || matches!(problem.status, 429 | 502..=504)
            }
            _ => false,
        }
    }
}

impl From<Problem> for ClientError {
    fn from(problem: Problem) -> Self {
        Self::Api(Box::new(problem))
    }
}

impl From<UpgradeError> for ClientError {
    fn from(error: UpgradeError) -> Self {
        match error {
            UpgradeError::Http(error) => Self::Lost(error.to_string()),
            UpgradeError::Handshake(why) => Self::Reply(why.to_owned()),
        }
    }
}
