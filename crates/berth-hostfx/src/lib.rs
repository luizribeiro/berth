//! The one implementation of every change to the host. In user mode it runs inside berthd, and in
//! system mode inside berth-privd. Synchronous, so the privileged process needs no async runtime.
#![allow(clippy::todo)]

mod bundle;
mod error;
mod executor;
mod paths;
mod units;

pub use bundle::Bundle;
pub use error::HostError;
pub use executor::Executor;
pub use paths::{Env, INSTANCE_VAR, MODE_VAR, Paths, ProcessEnv};
pub use units::{RawUnit, Systemctl, UnitKind, UnitManager, render_units};
