//! A transport says which endpoint is at the other end and nothing more. Every request still
//! carries its own proof, so a transport can be replaced without touching authorization.

mod admission;
mod cuttable;
mod http;
mod memory;
mod relay;
mod stream;
#[cfg(test)]
mod testing;
mod traits;
mod unix;

pub use admission::{RosterAdmission, Visit, is_not_a_member};
pub use cuttable::cuttable;
pub use http::{DigestBody, DigestMismatch, MAX_HEAD, ServerLimits, send, serve, serve_stream};
pub use memory::MemoryTransport;
pub use relay::{RelayConfig, RelayFilesError, RosterSnapshot, refusals_log, write_relay_files};
pub use stream::{
    ApiStream, MAX_DATA, StreamError, StreamReceiver, StreamSender, UPGRADE_HEADER, UpgradeError,
    UpgradeReply, accept_upgrade, request_upgrade,
};
pub use traits::{
    BoxIo, Connection, DialError, Dialer, HelloSource, Incoming, Io, Listener, NoHello, PathInfo,
    PeerAdmission, PeerIdentity,
};
pub use unix::{UnixDialer, UnixTransport};

/// The ALPN of roost's HTTP/1.1 over one bidirectional stream per connection.
pub const ALPN: &[u8] = b"roost/1";
