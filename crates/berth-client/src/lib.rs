//! Calls operations of [`berth_api::OPS`] and nothing else. Every request to a fleet is signed for
//! the node that will execute it, so a node cannot use it against another one.
#![allow(clippy::todo)]

mod client;
mod clock;
mod context;
mod error;
mod select;
mod sign;

pub use client::{ApiStream, Client, ConnectOptions, Upload};
pub use context::{Context, ContextStore, KeyKind, KeyRef, load_key, save_key};
pub use error::ClientError;
pub use select::{GUEST_SOCKET, SYSTEM_SOCKET, Selection, SelectionInput, select};
pub use sign::{ProofScope, RequestSigner};
