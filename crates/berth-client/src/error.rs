use berth_api::Problem;
use berth_auth::SignError;
use berth_transport::DialError;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("{0}")]
    Api(Box<Problem>),
    #[error("cannot reach the node: {0}")]
    Dial(#[from] DialError),
    #[error("cannot sign the request: {0}")]
    Sign(#[from] SignError),
    #[error("the context is not valid: {0}")]
    Context(String),
    #[error("the node sent a reply that is not valid: {0}")]
    Reply(String),
    /// The request may or may not have taken effect.
    #[error("no answer in time; the outcome is unknown")]
    UnknownOutcome,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl From<Problem> for ClientError {
    fn from(problem: Problem) -> Self {
        Self::Api(Box::new(problem))
    }
}
