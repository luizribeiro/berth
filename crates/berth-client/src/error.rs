use berth_api::{Problem, ProblemCode};
use berth_auth::SignError;
use berth_transport::{DialError, StreamError, UpgradeError};
use berth_types::{NodeId, VmId};

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("{0}")]
    Api(Box<Problem>),
    #[error("cannot reach the node: {0}")]
    Dial(DialError),
    #[error("no address of node {0} is known")]
    UnknownNode(NodeId),
    #[error("cannot sign the request: {0}")]
    Sign(SignError),
    #[error("the context is not valid: {0}")]
    Context(String),
    #[error("the node sent a reply that is not valid: {0}")]
    Reply(String),
    /// The nodes have different changes at the same place, so one of them was made to lie.
    #[error("node {0} contradicts the others about the roster: {1}")]
    Disputed(NodeId, String),
    /// The request may or may not have taken effect.
    #[error("no answer to a change; the outcome is unknown")]
    UnknownOutcome,
    /// The same for a new VM. A request with this id finds it, or makes the only one, if it goes to
    /// the same node of the fleet. Others do not know that this one still looks for a place.
    #[error("no answer to the request for a new VM; the outcome is unknown")]
    MaybeCreated { vm: VmId, via: Option<NodeId> },
    /// Nothing was changed.
    #[error("the connection was lost: {0}")]
    Lost(String),
    /// A request that has not begun to change anything, or an operation that still goes on.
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

    /// Whether a change may have been made although nobody confirmed it.
    pub fn leaves_outcome_open(&self) -> bool {
        match self {
            Self::UnknownOutcome | Self::MaybeCreated { .. } => true,
            Self::Api(problem) => problem.code == ProblemCode::OutcomeUnknown,
            _ => false,
        }
    }

    /// Whether there is nobody at the address, so that no request went out.
    pub fn nobody_listens(&self) -> bool {
        matches!(self, Self::Dial(DialError::Unreachable(_)))
    }

    /// Whether the other side knows who asks, or asks who it is, and says no.
    pub fn is_denied(&self) -> bool {
        match self {
            // A key that is unknown or revoked does not get as far as a request.
            Self::Dial(DialError::NotAdmitted(_)) => true,
            Self::Api(problem) => matches!(
                problem.code,
                ProblemCode::Unauthenticated | ProblemCode::ProofStale | ProblemCode::Forbidden
            ),
            _ => false,
        }
    }

    /// Whether the same read may succeed a moment later, for instance after a daemon restarted.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Dial(error) => !matches!(error, DialError::Config(_) | DialError::NotAdmitted(_)),
            Self::Lost(_) | Self::Timeout | Self::UnknownOutcome | Self::MaybeCreated { .. } => {
                true
            }
            // The clock of this device may be behind the start of a node that has just restarted.
            Self::Api(problem) => {
                problem.code == ProblemCode::ProofStale || matches!(problem.status, 429 | 502..=504)
            }
            _ => false,
        }
    }
}

// Not as sources, because the messages have them already.
impl From<DialError> for ClientError {
    fn from(error: DialError) -> Self {
        Self::Dial(error)
    }
}

impl From<SignError> for ClientError {
    fn from(error: SignError) -> Self {
        Self::Sign(error)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_gives_its_reason_once() {
        use std::error::Error as _;
        for error in [DialError::Timeout.into(), SignError("no key".into()).into()] {
            let error: ClientError = error;
            assert!(error.source().is_none(), "{error}");
        }
    }

    #[test]
    fn a_key_that_is_not_let_in_is_denied() {
        let refused = DialError::NotAdmitted("revoked".into());
        assert!(ClientError::from(refused).is_denied());
        assert!(!ClientError::from(DialError::Timeout).is_denied());
        let api = |code| ClientError::from(Problem::new(code, "no"));
        assert!(api(ProblemCode::Forbidden).is_denied());
        assert!(!api(ProblemCode::NotFound).is_denied());
    }
}
