use berth_agent_proto::{AgentError, AgentErrorCode};
use nix::unistd::User;

use crate::wire::agent_error;

pub fn find(name: &str) -> Result<User, AgentError> {
    match User::from_name(name) {
        Ok(Some(user)) => Ok(user),
        Ok(None) => Err(agent_error(
            AgentErrorCode::NotFound,
            format!("this guest has no user {name}"),
        )),
        Err(error) => Err(lookup_failed(error)),
    }
}

/// Never `NotFound`, although the error may well be that a file is missing.
pub fn lookup_failed(error: impl std::fmt::Display) -> AgentError {
    agent_error(
        AgentErrorCode::Failed,
        format!("cannot look up the user: {error}"),
    )
}
