//! Calls operations of [`roost_api::OPS`] and nothing else. Every request to a fleet is signed for
//! the node that will execute it, so a node cannot use it against another one.

mod client;
mod clock;
mod context;
mod destination;
mod download;
mod draft;
mod error;
mod events;
mod everyone;
mod patience;
mod place;
mod route;
mod select;
mod sign;
mod upload;

pub use client::{Client, ConnectOptions};
pub use context::{Context, ContextStore, KeyKind, KeyRef, load_key, save_key};
pub use destination::Destination;
pub use error::ClientError;
pub use events::EventStream;
pub use everyone::{Survey, Told};
pub use patience::{PATIENCE, patience};
pub use place::verify_record;
pub use roost_transport::{ApiStream, StreamError, StreamReceiver, StreamSender};
pub use route::{node_address, verify_roster};
pub use select::{
    CONTEXT_VAR, Choice, ChosenBy, DEFAULT_INSTANCE, GUEST_SOCKET, INSTANCE_VAR, SYSTEM_SOCKET,
    Selection, SelectionInput, Selector, has_system_service, select,
};
pub use sign::{ProofScope, RequestSigner};
pub use upload::Upload;
