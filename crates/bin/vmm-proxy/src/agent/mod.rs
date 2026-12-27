//! The host's side of the guest's agent. Everything that it reads was written in the guest.

mod control;
mod stream;
mod wire;

pub use control::{Agent, Request, run};
pub use stream::open;
