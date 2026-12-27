//! The only client of a VM's control socket, and the framing that the proxy at its other end shares.

pub mod blocking;
mod client;
mod fds;
mod link;
mod queue;
mod stream;
#[cfg(test)]
mod tests;

pub use client::{CtlClient, CtlError, CtlEvent};
pub use fds::{Closer, Closers};
pub use link::{FrameReader, FrameWriter, LinkError, read_first, split};
pub use queue::CtlEvents;
pub use stream::CtlStream;
