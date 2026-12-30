//! Everything received through these types comes from a guest and is untrusted.

mod filter;
mod frame;
mod key;
mod message;

pub use roost_types::{
    AgentHello, ExecRequest, GuestActivity, GuestMetadata, GuestReport, NicReport, PtySize,
    StreamControl,
};

pub use filter::{
    GUEST_HTTP_LIMITS, GuestHttpLimits, GuestRoute, REFUSED_HEADERS, is_refused_header,
};
pub use frame::{Frame, FrameDecoder, FrameError, FrameKind, MAX_FRAME, encode, encode_message};
pub use key::ApiKey;
pub use message::{AgentError, AgentErrorCode, FromAgent, StreamAnswer, StreamOpen, ToAgent};

pub const PROTO: u16 = 1;

/// Below 1024, so only root in the guest can listen on them.
pub const AGENT_CONTROL_PORT: u32 = 1000;
pub const AGENT_STREAM_PORT: u32 = 1001;

/// Where the host (CID 2) listens for API requests from the guest. Each connection begins with the
/// [`ApiKey`].
pub const GUEST_API_PORT: u32 = 1083;

/// The socket inside the guest that `roost` talks to.
pub const GUEST_API_SOCKET: &str = "/run/roost-guest/api.sock";
