use std::{io, sync::Arc};

use async_trait::async_trait;
use berth_auth::Signed;
use berth_fleet_core::{Admitted, HelloAudience, NodeAddr, PeerHello, RosterError};
use berth_types::{Incarnation, NodeId, UnixMillis, VmId};
use tokio::io::{AsyncRead, AsyncWrite};

pub trait Io: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}

pub type BoxIo = Box<dyn Io>;

/// Established by the kernel, the transport's handshake or the socket's owner, never by the peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerIdentity {
    Unix {
        uid: u32,
        gid: u32,
        pid: Option<u32>,
    },
    Endpoint {
        key: [u8; 32],
        admitted: Admitted,
    },
    Guest {
        vm: VmId,
        incarnation: Incarnation,
    },
    /// Tests only.
    Memory,
}

impl PeerIdentity {
    /// The roster node at the other end, if it is one.
    pub fn node(&self) -> Option<NodeId> {
        match self {
            Self::Endpoint {
                admitted: Admitted::Node(node),
                ..
            } => Some(*node),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathInfo {
    Local,
    Direct,
    Relay { url: String },
}

#[derive(Debug, thiserror::Error)]
pub enum DialError {
    #[error("no route to the node: {0}")]
    Unreachable(String),
    #[error("the node answered with another key")]
    WrongPeer,
    #[error("the node refused this endpoint: {0}")]
    NotAdmitted(String),
    #[error("timed out")]
    Timeout,
    #[error("the transport is misconfigured: {0}")]
    Config(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[async_trait]
pub trait Connection: Send + Sync {
    fn peer(&self) -> &PeerIdentity;
    /// Opens a new stream. Each stream carries one HTTP/1.1 connection.
    async fn open(&self) -> io::Result<BoxIo>;
    fn path(&self) -> PathInfo;
    /// Why the other end closed the connection, if it did not want this one there any more. The
    /// streams only end.
    fn refusal(&self) -> Option<String> {
        None
    }
    /// Ends when the peer has dialed this end anew, and never if that cannot be known. A process
    /// that was killed says goodbye to nobody, so this is the first sign that a request which waits
    /// here gets no answer. It proves nothing: two nodes that dial each other at once look the same.
    async fn replaced(&self) {
        std::future::pending().await
    }
}

/// Keeps connections open and shares them between callers.
#[async_trait]
pub trait Dialer: Send + Sync {
    async fn dial(&self, to: &NodeAddr) -> Result<Arc<dyn Connection>, DialError>;
}

#[async_trait]
pub trait Listener: Send + Sync {
    /// `None` once the listener is closed. Must be cancel safe: a dropped call loses no stream.
    async fn accept(&self) -> Option<Incoming>;
}

pub struct Incoming {
    pub io: BoxIo,
    pub peer: PeerIdentity,
}

/// Signs the hello that introduces an endpoint whose key is not in the roster.
pub trait HelloSource: Send + Sync {
    fn hello(&self, endpoint: &[u8; 32], audience: HelloAudience) -> Option<Signed<PeerHello>>;
}

/// For a node, whose endpoint key is in the roster.
pub struct NoHello;

impl HelloSource for NoHello {
    fn hello(&self, _endpoint: &[u8; 32], _audience: HelloAudience) -> Option<Signed<PeerHello>> {
        None
    }
}

/// Decides which endpoints may connect. [`RosterAdmission`](crate::RosterAdmission) asks a roster.
pub trait PeerAdmission: Send + Sync {
    fn node(&self, key: &[u8; 32]) -> Option<Admitted>;
    fn hello(
        &self,
        hello: &Signed<PeerHello>,
        key: &[u8; 32],
        audience: &HelloAudience,
    ) -> Result<Admitted, RosterError>;
    /// Asked again while the peer is connected, so that a removed one does not stay.
    fn still(&self, admitted: &Admitted, key: &[u8; 32]) -> bool;
    /// The clock by which all of this is decided.
    fn now(&self) -> UnixMillis;
}
