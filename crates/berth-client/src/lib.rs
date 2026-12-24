//! Calls operations of [`berth_api::OPS`] and nothing else. Every request to a fleet is signed for
//! the node that will execute it, so a node cannot use it against another one.

mod client;
mod clock;
mod context;
mod draft;
mod error;
mod place;
mod route;
mod select;
mod sign;
mod upload;

pub use client::{Client, ConnectOptions};
pub use context::{Context, ContextStore, KeyKind, KeyRef, load_key, save_key};
pub use error::ClientError;
pub use route::verify_roster;
pub use select::{GUEST_SOCKET, SYSTEM_SOCKET, Selection, SelectionInput, select};
pub use sign::{ProofScope, RequestSigner};
pub use upload::Upload;
