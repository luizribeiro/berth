//! Real daemons in temporary directories. Tests are ignored by default; `just e2e <file>` builds
//! what they need and runs them.
#![allow(clippy::todo)]

mod client_env;
mod env;
mod instance;

pub use client_env::ClientEnv;
pub use env::{bin, bundle, fixture};
pub use instance::{Instance, InstanceOptions};
