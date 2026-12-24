//! A transport says which endpoint is at the other end and nothing more. Every request still
//! carries its own proof, so a transport can be replaced without touching authorization.
#![allow(clippy::todo)]

mod memory;
#[cfg(test)]
mod testing;
mod traits;
mod unix;

pub use memory::MemoryTransport;
pub use traits::{
    BoxIo, Connection, DialError, Dialer, HelloSource, Incoming, Io, Listener, PathInfo,
    PeerAdmission, PeerIdentity,
};
pub use unix::{UnixDialer, UnixTransport};

/// The ALPN of berth's HTTP/1.1 over one bidirectional stream per connection.
pub const ALPN: &[u8] = b"berth/1";
