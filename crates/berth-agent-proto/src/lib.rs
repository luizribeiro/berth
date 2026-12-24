//! Everything received through these types comes from a guest and is untrusted.
#![allow(clippy::todo)]

mod filter;
mod frame;
mod message;

pub use berth_types::{ExecRequest, PtySize, StreamControl};

pub use filter::{GUEST_HTTP_LIMITS, GuestHttpLimits, GuestRoute, REFUSED_HEADERS};
pub use frame::{Frame, FrameDecoder, FrameError, FrameKind, MAX_FRAME, encode};
pub use message::{
    AgentHello, FromAgent, GuestMetadata, GuestReport, NicReport, StreamOpen, ToAgent,
};

pub const PROTO: u16 = 1;

/// Below 1024, so only root in the guest can listen on them.
pub const AGENT_CONTROL_PORT: u32 = 1000;
pub const AGENT_STREAM_PORT: u32 = 1001;

/// Where the host (CID 2) listens for API requests from the guest.
pub const GUEST_API_PORT: u32 = 1083;

/// The socket inside the guest that `berth` talks to.
pub const GUEST_API_SOCKET: &str = "/run/berth/guest-api.sock";
