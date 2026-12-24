//! One table of operations drives the router, the client, the OpenAPI document and the Nix options.
#![allow(clippy::todo)]

mod manifest;
mod op;
pub mod ops;
mod params;
mod payload;
mod problem;
mod resources;
mod stream;

pub use berth_spec::FieldError;
pub use manifest::{Manifest, ManifestEntry, ProjectEntry};
pub use op::{AuthKind, Method, Op, OpScope, OpSpec, find};
pub use ops::OPS;
pub use params::*;
pub use payload::{Bytes, NoBody, Payload, PayloadKind, Upgrade};
pub use problem::{Problem, ProblemCode};
pub use resources::*;
pub use stream::{MAX_MESSAGE, StreamChannel};

/// Names the program that manages an object, such as `nix`.
pub const MANAGER_HEADER: &str = "berth-manager";
/// Carries the [`berth_auth::RequestProof`] as a signed token.
pub const PROOF_HEADER: &str = "berth-proof";
/// Carries a [`berth_fleet_core::CallerEvidence`] when a node forwards a request for a caller that
/// has no key of its own.
pub const ON_BEHALF_HEADER: &str = "berth-on-behalf";

/// The OpenAPI 3.1 document, assembled from [`OPS`].
pub fn openapi() -> serde_json::Value {
    todo!()
}
