//! The daemon as a library, so tests can run it in their own process.

pub mod api;
mod keys;
mod network;
#[cfg(test)]
mod route_walk;
pub mod run;
mod seats;
pub mod wiring;
