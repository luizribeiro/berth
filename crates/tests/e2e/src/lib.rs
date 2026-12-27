//! Real daemons in temporary directories. Tests that need guests are ignored by default;
//! `just e2e <file>` builds what they need and runs them.

mod client_env;
mod env;
mod fleet;
mod guests;
mod instance;

pub use client_env::{ClientEnv, run};
pub use env::{bin, bundle, fixture};
pub use fleet::Member;
pub use guests::BOOT_ID;
pub use instance::{Instance, InstanceOptions};
