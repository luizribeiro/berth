//! What the program tells its caller when something went wrong.

use std::{fmt, process::ExitCode};

use roost_api::ProblemCode;
use roost_client::ClientError;

use crate::output;

/// Scripts can rely on these. clap also exits with 2 when it does not understand the arguments.
const FAILED: u8 = 1;
const USAGE: u8 = 2;
const DENIED: u8 = 3;
const NOT_FOUND: u8 = 4;
const UNKNOWN_OUTCOME: u8 = 5;
/// What a shell says about a command that it did not start.
const COMMAND_NOT_ALLOWED: u8 = 126;
const COMMAND_NOT_FOUND: u8 = 127;

pub const EXIT_CODES: &[(u8, &str)] = &[
    (0, "done"),
    (FAILED, "failed"),
    (USAGE, "not understood"),
    (DENIED, "denied"),
    (NOT_FOUND, "not found"),
    (UNKNOWN_OUTCOME, "no answer in time or outcome unknown"),
];

pub fn summary() -> String {
    let meanings: Vec<_> = EXIT_CODES
        .iter()
        .map(|(status, meaning)| format!("{status} {meaning}"))
        .collect();
    format!("Exit codes: {}.", meanings.join(", "))
}

/// The arguments are well formed and make no sense.
#[derive(Debug)]
pub struct Usage(pub String);

/// The object that a command is about does not exist.
#[derive(Debug)]
pub struct NotFound(pub String);

/// Nobody listens on the socket of this machine's node.
#[derive(Debug)]
pub struct NoDaemon(pub String);

/// Ends the program with this code. Whoever returns it has said why.
#[derive(Debug)]
pub struct Exit(pub u8);

impl fmt::Display for Usage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for NotFound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for NoDaemon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for Exit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "exit code {}", self.0)
    }
}

impl std::error::Error for Usage {}
impl std::error::Error for NotFound {}
impl std::error::Error for NoDaemon {}
impl std::error::Error for Exit {}

pub fn usage(why: impl Into<String>) -> anyhow::Error {
    Usage(why.into()).into()
}

pub fn not_found(what: impl Into<String>) -> anyhow::Error {
    NotFound(what.into()).into()
}

pub fn failed() -> anyhow::Error {
    Exit(FAILED).into()
}

pub fn report(error: &anyhow::Error) -> ExitCode {
    if output::is_closed_pipe(error) {
        return ExitCode::SUCCESS;
    }
    if let Some(Exit(code)) = error.downcast_ref() {
        return (*code).into();
    }
    output::warn(said(error));
    if let Some(hint) = hint(error) {
        output::hint(hint);
    }
    code(error).into()
}

/// The error and its causes. Many errors have the text of their cause in their own.
pub fn said(error: &anyhow::Error) -> String {
    let mut said = String::new();
    for cause in error.chain() {
        let cause = cause.to_string();
        if said.is_empty() {
            said = cause;
        } else if !said.ends_with(&cause) {
            said = format!("{said}: {cause}");
        }
    }
    said
}

fn hint(error: &anyhow::Error) -> Option<String> {
    if let Some(NoDaemon(_)) = error.downcast_ref() {
        let hint = "`roostd user up` starts a node of your own, and `--instance` chooses it";
        return Some(hint.to_owned());
    }
    let error = error.downcast_ref::<ClientError>()?;
    if let ClientError::MaybeCreated { vm, via } = error {
        let via = via.map(|node| format!(" --via {node}")).unwrap_or_default();
        return Some(format!(
            "look for it with `roost vm show {vm}`; `roost vm create` with the same name and \
             `--id {vm}{via}` never makes a second one"
        ));
    }
    if matches!(error, ClientError::UnknownOutcome) {
        return Some("it may have worked; look before you try again".to_owned());
    }
    error.problem()?.hint.clone()
}

#[doc(alias = "cli.exit-codes")]
fn code(error: &anyhow::Error) -> u8 {
    if error.is::<Usage>() {
        return USAGE;
    }
    if error.is::<NotFound>() {
        return NOT_FOUND;
    }
    let Some(error) = error.downcast_ref::<ClientError>() else {
        return FAILED;
    };
    if matches!(error, ClientError::Timeout) || error.leaves_outcome_open() {
        return UNKNOWN_OUTCOME;
    }
    if error.is_denied() {
        return DENIED;
    }
    match error.problem().map(|problem| problem.code) {
        Some(ProblemCode::NotFound) => NOT_FOUND,
        Some(ProblemCode::GuestNotFound) => COMMAND_NOT_FOUND,
        Some(ProblemCode::GuestNotAllowed) => COMMAND_NOT_ALLOWED,
        Some(ProblemCode::Timeout) => UNKNOWN_OUTCOME,
        _ => FAILED,
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use roost_api::Problem;
    use roost_transport::DialError;

    use super::*;

    #[test]
    fn a_cause_is_said_once() {
        let lost = ClientError::from(DialError::Unreachable("there is no way".into()));
        let error = anyhow::Error::from(lost).context("reading the roster");
        assert_eq!(
            said(&error),
            "reading the roster: cannot reach the node: no route to the node: there is no way"
        );
    }

    #[test]
    fn whoever_repeats_a_create_asks_the_same_node() {
        let vm = roost_types::VmId::new(roost_types::UnixMillis(0), [0; 10]);
        let node = roost_types::NodeId::new([1; 16]);
        for (via, expected) in [
            (Some(node), format!("`--id {vm} --via {node}` never")),
            (None, format!("`--id {vm}` never")),
        ] {
            let hint = hint(&ClientError::MaybeCreated { vm, via }.into()).unwrap();
            assert!(hint.contains(&expected), "{hint}");
        }
    }

    #[test]
    fn exit_codes_tell_what_kind_of_failure_it_was() {
        let of = |code| {
            let error = ClientError::from(Problem::new(code, "no"));
            super::code(&anyhow::Error::from(error).context("reading the roster"))
        };
        assert_eq!(of(ProblemCode::Forbidden), DENIED);
        assert_eq!(of(ProblemCode::Unauthenticated), DENIED);
        assert_eq!(of(ProblemCode::NotFound), NOT_FOUND);
        assert_eq!(of(ProblemCode::OutcomeUnknown), UNKNOWN_OUTCOME);
        assert_eq!(of(ProblemCode::GuestNotFound), COMMAND_NOT_FOUND);
        assert_eq!(of(ProblemCode::GuestNotAllowed), COMMAND_NOT_ALLOWED);
        for failed in [
            ProblemCode::NotImplemented,
            ProblemCode::HostUnreachable,
            ProblemCode::AgentUnavailable,
            ProblemCode::GuestStarting,
            ProblemCode::GuestRefused,
            ProblemCode::Unknown,
        ] {
            assert_eq!(of(failed), FAILED, "{failed}");
        }
        assert_eq!(code(&ClientError::Timeout.into()), UNKNOWN_OUTCOME);
        assert_eq!(code(&ClientError::UnknownOutcome.into()), UNKNOWN_OUTCOME);
        assert_eq!(code(&usage("no")), USAGE);
        assert_eq!(code(&not_found("no")), NOT_FOUND);
        let refused = DialError::NotAdmitted("revoked".into());
        assert_eq!(code(&ClientError::from(refused).into()), DENIED);
        assert_eq!(code(&ClientError::from(DialError::Timeout).into()), FAILED);
        assert_eq!(code(&anyhow::anyhow!("no")), FAILED);
        let io: Result<(), _> = Err(std::io::Error::other("no"));
        assert_eq!(code(&io.context("reading").unwrap_err()), FAILED);
    }
}
