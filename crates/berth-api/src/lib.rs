//! One table of operations drives the router, the client, the OpenAPI document and the Nix options.

mod lenient;
mod manifest;
mod op;
mod openapi;
pub mod ops;
mod params;
mod payload;
mod problem;
mod resources;
mod stream;
mod validate;

pub use berth_spec::FieldError;
pub use berth_types::StreamChannel;
pub use manifest::{
    Declaration, KeyEntry, Manifest, ManifestEntry, ManifestImage, ManifestImageSource, OnRemove,
    ProjectEntry, RestartPolicy, VmEntry,
};
pub use op::{AuthKind, Method, Op, OpScope, OpSpec, find};
pub use openapi::openapi;
pub use ops::OPS;
pub use params::*;
pub use payload::{Bytes, MAX_JSON_BODY, NoBody, Payload, PayloadKind, Upgrade};
pub use problem::{Problem, ProblemCode};
pub use resources::*;
pub use stream::MAX_MESSAGE;
pub use validate::Validate;

/// Names the program that manages an object, such as `nix`.
pub const MANAGER_HEADER: &str = "berth-manager";
/// Carries the [`berth_auth::RequestProof`] as a signed token.
pub const PROOF_HEADER: &str = "berth-proof";
/// Comes with the content of an image: its [`berth_fleet_core::ImageFacts`] as JSON.
pub const IMAGE_FACTS_HEADER: &str = "berth-image-facts";
