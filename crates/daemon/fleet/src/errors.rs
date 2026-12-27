use berth_api::{Problem, ProblemCode};
use berth_fleet_core::RosterError;

pub fn internal(what: impl Into<String>) -> Problem {
    Problem::new(ProblemCode::Internal, what)
}

pub fn roster_problem(error: RosterError) -> Problem {
    use RosterError as E;
    let code = match error {
        E::Signature(error) => return error.into(),
        E::Outdated => ProblemCode::Unavailable,
        E::WrongFleet | E::NotAllowed | E::BadEvidence(_) | E::InviteSpent | E::NotAdmitted => {
            ProblemCode::Forbidden
        }
        E::Backdated
        | E::OutOfOrder { .. }
        | E::WrongEpoch { .. }
        | E::Fork
        | E::LastAuthority
        | E::HomeStays
        | E::Revoked(_) => ProblemCode::Conflict,
        E::RolledBack => ProblemCode::Internal,
        E::Unknown(_) => ProblemCode::NotFound,
        E::Exists(_) => ProblemCode::AlreadyExists,
        E::Policy(_) => ProblemCode::Unprocessable,
    };
    Problem::new(code, error.to_string())
}
