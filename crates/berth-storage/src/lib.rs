//! Images are verified before anything parses them, and parsed only by a separate process.

mod addresses;
#[allow(dead_code)]
mod fetch;
mod images;
pub mod inspect;
mod iso;
mod objects;
mod pools;
mod qcow2;
mod seed;
mod service;
#[allow(dead_code)]
mod staging;
#[cfg(test)]
mod tests;
mod turns;
mod volumes;
mod world;

pub use service::new;

use berth_api::{Problem, ProblemCode};

fn internal(detail: impl Into<String>) -> Problem {
    Problem::new(ProblemCode::Internal, detail)
}

fn conflict(detail: impl Into<String>) -> Problem {
    Problem::new(ProblemCode::Conflict, detail)
}

/// A mistake in one field of a request.
fn invalid(path: &str, code: &str, message: impl Into<String>) -> Problem {
    Problem::unprocessable(vec![berth_spec::FieldError {
        path: path.to_owned(),
        code: code.to_owned(),
        message: message.into(),
    }])
}
