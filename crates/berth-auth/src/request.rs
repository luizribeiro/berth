use std::{fmt, str::FromStr};

use berth_types::{
    Blake3, DeviceId, FleetId, Millis, Name, NodeId, ParseError, Sha256, TokenId, UnixMillis, VmId,
};
use serde::{Deserialize, Serialize};

use crate::{Principal, PublicKey, Signed, SignedPayload, VerifyError, WorkloadId};

pub const MAX_PROOF_LIFETIME: Millis = Millis(60_000);
pub const CLOCK_SKEW: Millis = Millis(30_000);

/// Headers that change what a request means. Sorted, so the digest over them is canonical.
pub const COVERED_HEADERS: &[&str] = &[
    "berth-manager",
    "content-type",
    "if-match",
    "if-none-match",
    "upgrade",
];

/// The prefix of the id says which kind of key it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SignerId {
    Device(DeviceId),
    Token(TokenId),
    Node(NodeId),
}

impl fmt::Display for SignerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Device(id) => id.fmt(f),
            Self::Token(id) => id.fmt(f),
            Self::Node(id) => id.fmt(f),
        }
    }
}

impl FromStr for SignerId {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, ParseError> {
        let device = text.parse().map(Self::Device);
        device
            .or_else(|_| text.parse().map(Self::Token))
            .or_else(|_| text.parse().map(Self::Node))
            .map_err(|_| ParseError::new("SignerId", "must be a device, token or node id"))
    }
}

berth_types::text_serde!(SignerId, "SignerId", "^[dtn]_[a-z2-7]{26}$");

/// Where a request may run. A node refuses a proof that does not name it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RequestTarget {
    Node(NodeId),
    Place {
        via: NodeId,
        nodes: Vec<NodeId>,
    },
    /// Reads only: `via` collects answers from every node.
    Fanout {
        via: NodeId,
    },
}

/// Who spoke on one of the signing node's own channels. The node itself is the signer, and services
/// are never forwarded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChannelPrincipal {
    LocalAdmin { uid: u32, manifest: Option<Name> },
    LocalUser { uid: u32, user: Name },
    Workload(WorkloadId),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BodyDigest {
    Empty,
    Blake3(Blake3),
    /// Checked while the body is read; a mismatch aborts the operation.
    Streamed(Sha256),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestProof {
    pub fleet: FleetId,
    pub signer: SignerId,
    /// Only when the signer is a node.
    pub on_behalf: Option<ChannelPrincipal>,
    pub target: RequestTarget,
    pub method: String,
    pub path_and_query: String,
    /// Digest of the [`COVERED_HEADERS`] that are present.
    pub headers: Blake3,
    pub body: BodyDigest,
    pub nonce: [u8; 16],
    pub iat: UnixMillis,
    pub exp: UnixMillis,
    pub roster_head: Option<Blake3>,
}

impl SignedPayload for RequestProof {
    const DOMAIN: &'static str = "berth/request/v1";
    const MAX_LEN: usize = 16 << 10;
}

/// The request as the server received it.
#[derive(Clone, Copy, Debug)]
pub struct RequestView<'a> {
    pub method: &'a str,
    pub path_and_query: &'a str,
    pub headers: &'a [(&'a str, &'a [u8])],
    pub body: ObservedBody<'a>,
    /// The fleet node at the other end of the transport.
    pub delivered_by: Option<NodeId>,
}

#[derive(Clone, Copy)]
pub struct VerifyContext<'a> {
    pub me: NodeId,
    pub keys: &'a dyn KeyDirectory,
    pub now: UnixMillis,
    /// Older proofs are refused, because the replay cache does not survive a restart.
    pub started: UnixMillis,
}

/// How a nonce may be used again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NonceUse {
    Once,
    /// The same create again is the same create.
    Create {
        vm: VmId,
        body: Blake3,
    },
}

impl RequestView<'_> {
    /// Shared by the signer and the verifier.
    pub fn headers_digest(&self) -> Blake3 {
        todo!()
    }
}

#[derive(Clone, Copy, Debug)]
pub enum ObservedBody<'a> {
    Complete(&'a [u8]),
    /// Too large to buffer. The caller compares the digest in the proof while reading.
    Streaming,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRecord {
    pub key: PublicKey,
    pub owner: Option<Name>,
    pub name: Name,
    pub revoked: bool,
    pub not_after: Option<UnixMillis>,
    pub roles_ceiling: Option<Name>,
}

pub trait KeyDirectory: Send + Sync {
    fn fleet(&self) -> FleetId;
    fn key(&self, id: &SignerId) -> Option<KeyRecord>;
    /// The user that a Unix account of a node belongs to.
    fn local_user(&self, node: &NodeId, uid: u32) -> Option<Name>;
}

/// Remembers nonces until their proofs expire. Bounded: when full it refuses, it never forgets.
#[derive(Debug, Default)]
pub struct ReplayCache {
    seen: std::collections::BTreeMap<(SignerId, [u8; 16]), UnixMillis>,
}

impl ReplayCache {
    pub const MAX_ENTRIES: usize = 100_000;

    pub fn consume(
        &mut self,
        _signer: &SignerId,
        _nonce: &[u8; 16],
        _exp: UnixMillis,
        _use: NonceUse,
        _now: UnixMillis,
    ) -> Result<(), VerifyError> {
        let _ = &mut self.seen;
        todo!()
    }
}

/// Checks signature, fleet, target, coverage, lifetime and replay, then names the principal.
pub fn verify_request(
    _proof: &Signed<RequestProof>,
    _request: &RequestView<'_>,
    _cx: &VerifyContext<'_>,
    _replay: &mut ReplayCache,
) -> Result<Principal, VerifyError> {
    todo!()
}
