//! One table of operations drives the router, the client, the OpenAPI document and the Nix options.

mod changes;
mod collection;
mod declare;
mod lenient;
mod manifest;
mod op;
mod openapi;
pub mod ops;
mod params;
mod payload;
mod problem;
mod resources;
mod rule;
mod stream;
mod validate;

pub use changes::changed_fields;
pub use collection::{Collection, CollectionSpec, collection};
pub(crate) use collection::{DeleteOp, GetOp, ListOp, PutOp};
pub use manifest::{
    Declaration, Entry, KeyEntry, Manifest, ManifestEntry, ManifestImage, ManifestImageSource,
    ManifestVersion, OnRemove, RestartPolicy, VmEntry, VolumeEntry,
};
pub use op::{AuthKind, IfMatch, Method, Op, OpScope, OpSpec, find};
pub use openapi::openapi;
pub use ops::{COLLECTIONS, OPS};
pub use params::*;
pub use payload::{Bytes, MAX_JSON_BODY, NoBody, Payload, PayloadKind, Upgrade};
pub use problem::{Problem, ProblemCode};
pub use resources::*;
pub use roost_spec::FieldError;
pub use roost_types::StreamChannel;
pub use rule::{
    Asked, Count, InManifest, Named, NothingElse, ObjectFamily, ObjectRights, Rule, SpecUse,
};
pub use stream::MAX_MESSAGE;
pub use validate::Validate;

/// Names the program that manages an object, such as `nix`.
pub const MANAGER_HEADER: &str = "roost-manager";
/// Carries the [`roost_auth::RequestProof`] as a signed token.
pub const PROOF_HEADER: &str = "roost-proof";
/// Comes with the content of an image: its [`roost_fleet_core::ImageFacts`] as JSON.
pub const IMAGE_FACTS_HEADER: &str = "roost-image-facts";
