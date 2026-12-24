use berth_types::{
    Blake3, DeviceId, FleetId, InviteId, Millis, Name, NodeId, Sha256, TokenId, UnixMillis,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Principal, PublicKey, Signed, SignedPayload, VerifyError};

pub const MAX_PROOF_LIFETIME: Millis = Millis(60_000);
pub const CLOCK_SKEW: Millis = Millis(30_000);

/// Headers that change what a request means. Sorted, so the digest over them is canonical.
pub const COVERED_HEADERS: &[&str] = &[
    "berth-manager",
    "berth-on-behalf",
    "content-type",
    "if-match",
    "if-none-match",
    "upgrade",
];

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum SignerId {
    Device(DeviceId),
    Token(TokenId),
    Node(NodeId),
}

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
}

pub trait KeyDirectory: Send + Sync {
    fn fleet(&self) -> FleetId;
    fn key(&self, id: &SignerId) -> Option<KeyRecord>;
}

/// Remembers nonces until their proofs expire. Bounded: when full it refuses, it never forgets.
#[derive(Debug, Default)]
pub struct ReplayCache {
    seen: std::collections::BTreeMap<(SignerId, [u8; 16]), UnixMillis>,
}

impl ReplayCache {
    pub const MAX_ENTRIES: usize = 100_000;

    pub fn check_and_insert(
        &mut self,
        _signer: &SignerId,
        _nonce: &[u8; 16],
        _exp: UnixMillis,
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
    _me: NodeId,
    _keys: &dyn KeyDirectory,
    _replay: &mut ReplayCache,
    _now: UnixMillis,
) -> Result<Principal, VerifyError> {
    todo!()
}

/// Sent first on a transport whose endpoint key is not in the roster. Admission only: every request
/// still needs its own proof.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerHello {
    pub fleet: FleetId,
    pub endpoint: [u8; 32],
    pub audience: HelloAudience,
    pub signer: HelloSigner,
    pub exp: UnixMillis,
}

impl SignedPayload for PeerHello {
    const DOMAIN: &'static str = "berth/peer-hello/v1";
    const MAX_LEN: usize = 2 << 10;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelloAudience {
    Relay(String),
    Node(NodeId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelloSigner {
    Key(SignerId),
    Invite(InviteId),
}
