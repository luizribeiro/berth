//! What the program tells its caller when something went wrong.

use std::{fmt, process::ExitCode};

use roost_api::ProblemCode;
use roost_client::{ClientError, INSTANCE_VAR, Selection};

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
pub struct NoDaemon {
    pub said: String,
    pub hint: String,
}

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
        f.write_str(&self.said)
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

impl NoDaemon {
    /// For a place on this machine that is set up or was chosen.
    pub fn at(selection: &Selection) -> Option<Self> {
        // `roost local` follows the variable, which can name another node than this one.
        let has_variable = std::env::var_os(INSTANCE_VAR).is_some_and(|name| !name.is_empty());
        let (said, hint) = match selection {
            Selection::Instance { .. } if selection.is_local() && !has_variable => (
                "your local node is not running".to_owned(),
                "`roost local start` starts it".to_owned(),
            ),
            Selection::Instance { name, .. } => (
                format!("your node {name} is not running"),
                format!("`roost local start --instance {name}` starts it"),
            ),
            Selection::System => (
                "the system service does not answer".to_owned(),
                "`systemctl status roostd` says more".to_owned(),
            ),
            Selection::Context(_) | Selection::Guest => return None,
        };
        Some(Self { said, hint })
    }
}

/// What helps somebody who has not chosen a place yet.
pub fn first_steps(knows_fleets: bool, has_roostd: bool) -> &'static str {
    if knows_fleets {
        "`roost context use NAME` chooses where commands go; `roost context list` has the names"
    } else if has_roostd {
        "`roost local start` starts a node on this machine; `roost login` gives access to a fleet"
    } else {
        "install the roost-node package to run VMs on this machine, or get access to a fleet with \
         `roost login`"
    }
}

fn hint(error: &anyhow::Error) -> Option<String> {
    if let Some(NoDaemon { hint, .. }) = error.downcast_ref() {
        return Some(hint.clone());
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
    let problem = error.problem()?;
    let is_unknown = problem.detail.contains("unknown field");
    let older = || is_unknown.then(|| "the node may have an older version of Roost".to_owned());
    problem.hint.clone().or_else(older)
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
    fn a_field_that_a_node_does_not_know_may_be_too_new_for_it() {
        for (detail, helps) in [
            ("the body: unknown field `persistent`", true),
            ("a VM needs a disk", false),
        ] {
            let refused = ClientError::from(Problem::new(ProblemCode::Invalid, detail));
            assert_eq!(hint(&refused.into()).is_some(), helps, "{detail}");
        }
    }

    #[test]
    fn whoever_finds_no_node_learns_what_helps_there() {
        let instance = |name: &str| Selection::Instance {
            name: name.parse().unwrap(),
            socket: "/run/api.sock".into(),
        };
        for (selection, helps) in [
            (instance("default"), "`roost local start`"),
            (instance("dev"), "`roost local start --instance dev`"),
            (instance("local"), "`roost local start --instance local`"),
            (Selection::System, "`systemctl status roostd`"),
        ] {
            let hint = NoDaemon::at(&selection).unwrap().hint;
            assert!(hint.contains(helps), "{hint}");
        }
        let fleet = Selection::Context("home".parse().unwrap());
        assert!(NoDaemon::at(&fleet).is_none());
        assert!(NoDaemon::at(&Selection::Guest).is_none());
    }

    #[test]
    fn whoever_has_chosen_nothing_learns_what_is_possible() {
        for (knows_fleets, has_roostd, helps, not) in [
            (true, true, "`roost context use NAME`", "roost local"),
            (true, false, "`roost context use NAME`", "roost-node"),
            (false, true, "`roost local start`", "roost-node"),
            (false, false, "roost-node", "roost local"),
        ] {
            let said = first_steps(knows_fleets, has_roostd);
            assert!(said.contains(helps) && !said.contains(not), "{said}");
            assert_eq!(said.contains("`roost login`"), !knows_fleets, "{said}");
            assert!(!said.contains("roostd"), "{said}");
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
