//! Calls operations of [`berth_api::OPS`] and nothing else. Every request to a fleet is signed for
//! the node that will execute it, so a node cannot use it against another one.

mod client;
mod clock;
mod context;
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

pub use berth_transport::{ApiStream, StreamError, StreamReceiver, StreamSender};
pub use client::{Client, ConnectOptions};
pub use context::{Context, ContextStore, KeyKind, KeyRef, load_key, save_key};
pub use error::ClientError;
pub use events::EventStream;
pub use everyone::{Survey, Told};
pub use patience::{PATIENCE, patience};
pub use place::verify_record;
pub use route::{node_address, verify_roster};
pub use select::{
    GUEST_SOCKET, SYSTEM_SOCKET, Selection, SelectionInput, place_variables, relay_variable, select,
};
pub use sign::{ProofScope, RequestSigner};
pub use upload::Upload;
