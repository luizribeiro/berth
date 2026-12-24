//! Images are verified before anything parses them, and parsed only by a separate process.

pub mod inspect;
mod qcow2;
mod service;

pub use service::new;

use berth_api::{Problem, ProblemCode};

fn internal(detail: impl Into<String>) -> Problem {
    Problem::new(ProblemCode::Internal, detail)
}
