use std::{fmt, str::FromStr};

use berth_types::{
    Blake3, DeviceId, FleetId, Millis, Name, NodeId, ParseError, Sha256, TokenId, UnixMillis,
};
use serde::{Deserialize, Serialize};

use crate::{
    NonceUse, Principal, PublicKey, ReplayCache, Signed, SignedPayload, UserVia, VerifyError,
    WorkloadId,
};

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

/// The routes that create a VM on a node that placement chooses. They and no others are signed for
/// [`RequestTarget::Place`].
const PLACED_ROUTES: [&str; 2] = ["/v1/vms", "/v1/sandboxes"];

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
            .map_err(|_: ParseError| {
                ParseError::new("SignerId", "must be a device, token or node id")
            })
    }
}

berth_types::text_serde!(SignerId, "SignerId", "^[dtn]_[a-z2-7]{26}$");

/// Who spoke on one of the signing node's own channels. It has no node, because that is the signer,
/// and no services, because those are never forwarded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChannelPrincipal {
    LocalAdmin { uid: u32, manifest: Option<Name> },
    LocalUser { uid: u32, user: Name },
    Workload(WorkloadId),
}

/// Where a request may run. A node refuses a proof that does not name it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RequestTarget {
    Node(NodeId),
    /// Creates a VM on one of `nodes`. `via` picks the node and passes the proof on as evidence.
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

impl BodyDigest {
    /// For a body that is sent in one piece.
    pub fn of(body: &[u8]) -> Self {
        if body.is_empty() {
            Self::Empty
        } else {
            Self::Blake3(Blake3::of(body))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestProof {
    pub fleet: FleetId,
    pub signer: SignerId,
    /// Only when the signer is a node, which can speak for nobody but its own channels.
    pub on_behalf: Option<ChannelPrincipal>,
    pub target: RequestTarget,
    pub method: String,
    pub path_and_query: String,
    /// Digest of the [`COVERED_HEADERS`] that are present, from [`headers_digest`].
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
    /// The fleet node at the other end of the transport, if it is one.
    pub delivered_by: Option<NodeId>,
}

#[derive(Clone, Copy, Debug)]
pub enum ObservedBody<'a> {
    Complete(&'a [u8]),
    /// Too large to buffer. The caller compares the digest in the proof while reading.
    Streaming,
}

/// Shared by the signer and the verifier. A header that occurs twice counts twice, and lengths keep
/// a value from being read as another header.
pub fn headers_digest(headers: &[(&str, &[u8])]) -> Blake3 {
    let mut covered = Vec::new();
    for name in COVERED_HEADERS {
        let values = headers
            .iter()
            .filter(|(other, _)| other.eq_ignore_ascii_case(name));
        for (_, value) in values {
            for part in [name.as_bytes(), value] {
                covered.extend_from_slice(&(part.len() as u64).to_be_bytes());
                covered.extend_from_slice(part);
            }
        }
    }
    Blake3::of(&covered)
}

/// Those of `headers` that a proof covers, to pass on with it. One that is not text is left out, so
/// the digest no longer matches.
pub fn covered_headers(headers: &[(&str, &[u8])]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(name, _)| {
            let covered = |other: &&str| other.eq_ignore_ascii_case(name);
            COVERED_HEADERS.iter().any(covered)
        })
        .filter_map(|(name, value)| {
            let value = std::str::from_utf8(value).ok()?;
            Some((name.to_ascii_lowercase(), value.to_owned()))
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRecord {
    pub key: PublicKey,
    /// The user that a device or token belongs to.
    pub owner: Option<Name>,
    pub name: Name,
    pub revoked: bool,
    pub not_after: Option<UnixMillis>,
    pub roles_ceiling: Option<Name>,
}

/// What the roster knows about keys.
pub trait KeyDirectory: Send + Sync {
    fn fleet(&self) -> FleetId;
    fn home(&self) -> NodeId;
    fn key(&self, id: &SignerId) -> Option<KeyRecord>;
    /// The user that a Unix account of a node belongs to.
    fn local_user(&self, node: &NodeId, uid: u32) -> Option<Name>;
}

#[derive(Clone, Copy)]
pub struct VerifyContext<'a> {
    pub me: NodeId,
    pub keys: &'a dyn KeyDirectory,
    pub now: UnixMillis,
    /// Older proofs are refused, because the replay cache does not survive a restart. Comes from
    /// [`crate::ReplayFloor::started`].
    pub started: UnixMillis,
}

/// Only [`verify_request`] creates one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedRequest {
    principal: Principal,
    proof: RequestProof,
    local_only: bool,
}

impl VerifiedRequest {
    pub fn principal(&self) -> &Principal {
        &self.principal
    }

    /// Holds the digest that a streamed body must have.
    pub fn proof(&self) -> &RequestProof {
        &self.proof
    }

    /// Whether another node collects the answers, so this one must not ask any other.
    pub fn local_only(&self) -> bool {
        self.local_only
    }

    pub fn into_principal(self) -> Principal {
        self.principal
    }
}

/// Checks signature, coverage, lifetime, target and replay, then names the principal.
pub fn verify_request(
    signed: &Signed<RequestProof>,
    request: &RequestView<'_>,
    cx: &VerifyContext<'_>,
    replay: &mut ReplayCache,
) -> Result<VerifiedRequest, VerifyError> {
    let proof = verify_proof(signed, cx)?;
    if proof.method != request.method {
        return Err(VerifyError::Mismatch("method"));
    }
    if proof.path_and_query != request.path_and_query {
        return Err(VerifyError::Mismatch("path"));
    }
    if proof.headers != headers_digest(request.headers) {
        return Err(VerifyError::Mismatch("headers"));
    }
    let body_matches = match (&proof.body, request.body) {
        (BodyDigest::Empty, ObservedBody::Complete(body)) => body.is_empty(),
        (BodyDigest::Blake3(digest), ObservedBody::Complete(body)) => *digest == Blake3::of(body),
        (BodyDigest::Streamed(digest), ObservedBody::Complete(body)) => *digest == Sha256::of(body),
        (BodyDigest::Streamed(_), ObservedBody::Streaming) => true,
        (BodyDigest::Empty | BodyDigest::Blake3(_), ObservedBody::Streaming) => false,
    };
    if !body_matches {
        return Err(VerifyError::Mismatch("body"));
    }
    let local_only = check_target(&proof, request.delivered_by, &cx.me)?;
    let principal = principal_of(&proof, cx)?;
    replay.consume(
        &proof.signer,
        &proof.nonce,
        proof.exp,
        NonceUse::Once,
        cx.now,
    )?;
    Ok(VerifiedRequest {
        principal,
        proof,
        local_only,
    })
}

/// The checks that hold wherever a proof is used: a live signer of this fleet, and the lifetime.
/// The caller still has to compare the proof with a request and a target.
pub fn verify_proof(
    signed: &Signed<RequestProof>,
    cx: &VerifyContext<'_>,
) -> Result<RequestProof, VerifyError> {
    let signer = signed.peek_unverified()?.signer;
    let record = cx.keys.key(&signer).ok_or(VerifyError::UnknownSigner)?;
    let proof = signed.verify(&record.key)?.into_inner();
    if record.revoked {
        return Err(VerifyError::Revoked);
    }
    if record.not_after.is_some_and(|end| end <= cx.now) {
        return Err(VerifyError::Expired);
    }
    if proof.fleet != cx.keys.fleet() {
        return Err(VerifyError::WrongFleet);
    }
    if proof.exp.0.saturating_sub(proof.iat.0) > MAX_PROOF_LIFETIME.0 {
        return Err(VerifyError::LifetimeTooLong);
    }
    if proof.exp.0.saturating_add(CLOCK_SKEW.0) <= cx.now.0 || proof.exp <= proof.iat {
        return Err(VerifyError::Expired);
    }
    if proof.iat.0 > cx.now.0.saturating_add(CLOCK_SKEW.0) {
        return Err(VerifyError::NotYetValid);
    }
    if proof.iat < cx.started {
        return Err(VerifyError::ProofStale);
    }
    Ok(proof)
}

/// Whether a method and path create a VM on a node that placement chooses.
pub fn is_placed(method: &str, path_and_query: &str) -> bool {
    let path = path_and_query.split('?').next().unwrap_or_default();
    method == "POST" && PLACED_ROUTES.contains(&path)
}

/// Returns whether this node answers for itself only.
fn check_target(
    proof: &RequestProof,
    delivered_by: Option<NodeId>,
    me: &NodeId,
) -> Result<bool, VerifyError> {
    // A node delivers its own proofs, and a client is not a node.
    let sender = match proof.signer {
        SignerId::Node(node) => Some(node),
        SignerId::Device(_) | SignerId::Token(_) => None,
    };
    let placed = is_placed(&proof.method, &proof.path_and_query);
    let local_only = match &proof.target {
        RequestTarget::Node(node) if !placed && node == me && delivered_by == sender => false,
        RequestTarget::Place { via, .. }
            if placed && via == me && sender.is_none() && delivered_by.is_none() =>
        {
            false
        }
        RequestTarget::Fanout { via } if proof.method == "GET" => {
            let at_the_first_node = via == me && sender.is_none() && delivered_by.is_none();
            let passed_on =
                via != me && delivered_by == Some(*via) && sender.is_none_or(|node| node == *via);
            if !at_the_first_node && !passed_on {
                return Err(VerifyError::WrongTarget);
            }
            passed_on
        }
        _ => return Err(VerifyError::WrongTarget),
    };
    Ok(local_only)
}

/// Who a verified proof speaks for, by this node's own roster.
pub fn principal_of(
    proof: &RequestProof,
    cx: &VerifyContext<'_>,
) -> Result<Principal, VerifyError> {
    let owner = || -> Result<(Name, Name), VerifyError> {
        let record = cx
            .keys
            .key(&proof.signer)
            .ok_or(VerifyError::UnknownSigner)?;
        let owner = record.owner.ok_or(VerifyError::UnknownSigner)?;
        Ok((record.name, owner))
    };
    match (proof.signer, &proof.on_behalf) {
        (SignerId::Device(id), None) => Ok(Principal::User {
            user: owner()?.1,
            via: UserVia::Device(id),
        }),
        (SignerId::Token(id), None) => {
            let (name, owner) = owner()?;
            Ok(Principal::Token { id, name, owner })
        }
        (SignerId::Node(node), None) => Ok(Principal::Node { node }),
        (SignerId::Device(_) | SignerId::Token(_), Some(_)) => Err(VerifyError::NotItsChannel),
        (SignerId::Node(node), Some(channel)) => match channel.clone() {
            ChannelPrincipal::LocalAdmin { uid, manifest } => Ok(Principal::LocalAdmin {
                node,
                uid,
                manifest,
            }),
            ChannelPrincipal::LocalUser { uid, user }
                if cx.keys.local_user(&node, uid).as_ref() == Some(&user) =>
            {
                Ok(Principal::User {
                    user,
                    via: UserVia::LocalSocket { node, uid },
                })
            }
            ChannelPrincipal::Workload(who) if who.node == node && who.is_consistent() => {
                Ok(Principal::Workload(who))
            }
            ChannelPrincipal::LocalUser { .. } | ChannelPrincipal::Workload(_) => {
                Err(VerifyError::NotItsChannel)
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::testing::{
        NOW, World, chain, device_id, device_key, fleet, guest, key, name, node, token_id,
        token_key,
    };

    const BODY: &[u8] = b"{}";

    fn proof(signer: SignerId, target: RequestTarget) -> RequestProof {
        RequestProof {
            fleet: fleet(),
            signer,
            on_behalf: None,
            target,
            method: "POST".to_owned(),
            path_and_query: "/v1/vms/x/start".to_owned(),
            headers: headers_digest(&[]),
            body: BodyDigest::of(BODY),
            nonce: [1; 16],
            iat: NOW,
            exp: UnixMillis(NOW.0 + 30_000),
            roster_head: None,
        }
    }

    fn bob() -> SignerId {
        SignerId::Device(device_id("bob"))
    }

    fn to_me() -> RequestTarget {
        RequestTarget::Node(node(1))
    }

    fn place() -> RequestTarget {
        RequestTarget::Place {
            via: node(1),
            nodes: vec![node(1), node(2)],
        }
    }

    fn sign(proof: &RequestProof) -> Signed<RequestProof> {
        let with = match proof.signer {
            SignerId::Device(_) => key(device_key("bob")),
            SignerId::Token(_) => key(token_key("ci")),
            SignerId::Node(id) => key((1..=3).find(|n| node(*n) == id).unwrap()),
        };
        Signed::sign(proof, &with).unwrap()
    }

    /// Verifies on node 1 a request that says exactly what the proof says.
    fn verify(
        world: &World,
        proof: &RequestProof,
        delivered_by: Option<NodeId>,
    ) -> Result<VerifiedRequest, VerifyError> {
        let request = RequestView {
            method: &proof.method,
            path_and_query: &proof.path_and_query,
            headers: &[],
            body: ObservedBody::Complete(BODY),
            delivered_by,
        };
        verify_as(world, &sign(proof), &request)
    }

    fn verify_as(
        world: &World,
        signed: &Signed<RequestProof>,
        request: &RequestView<'_>,
    ) -> Result<VerifiedRequest, VerifyError> {
        let cx = VerifyContext {
            me: world.me,
            keys: world,
            now: NOW,
            started: UnixMillis(NOW.0 - 1000),
        };
        verify_request(signed, request, &cx, &mut ReplayCache::default())
    }

    #[test]
    fn every_signer_is_named_from_the_roster() {
        let world = World::new();
        let user = verify(&world, &proof(bob(), to_me()), None).unwrap();
        assert_eq!(*user.principal(), crate::testing::on_device("bob"));
        assert!(!user.local_only());

        let token = proof(SignerId::Token(token_id("ci")), to_me());
        assert_eq!(
            verify(&world, &token, None).unwrap().into_principal(),
            Principal::Token {
                id: token_id("ci"),
                name: name("ci"),
                owner: name("bob")
            }
        );
        let peer = proof(SignerId::Node(node(2)), to_me());
        assert_eq!(
            verify(&world, &peer, Some(node(2)))
                .unwrap()
                .into_principal(),
            Principal::Node { node: node(2) }
        );
    }

    #[test]
    fn a_proof_covers_the_whole_request() {
        let world = World::new();
        let headers: &[(&str, &[u8])] = &[("Berth-Manager", b"nix"), ("x-trace", b"1")];
        let mut proof = proof(bob(), to_me());
        proof.headers = headers_digest(headers);
        let signed = sign(&proof);
        let request = RequestView {
            method: "POST",
            path_and_query: "/v1/vms/x/start",
            headers,
            body: ObservedBody::Complete(BODY),
            delivered_by: None,
        };
        verify_as(&world, &signed, &request).unwrap();
        let untraced = RequestView {
            headers: &headers[..1],
            ..request
        };
        verify_as(&world, &signed, &untraced).unwrap();

        let twice: &[(&str, &[u8])] = &[("berth-manager", b"nix"), ("berth-manager", b"me")];
        for (request, field) in [
            (
                RequestView {
                    method: "PUT",
                    ..request
                },
                "method",
            ),
            (
                RequestView {
                    path_and_query: "/v1/vms/y/start",
                    ..request
                },
                "path",
            ),
            (
                RequestView {
                    path_and_query: "/v1/vms/x/start?force=true",
                    ..request
                },
                "path",
            ),
            (
                RequestView {
                    headers: &[],
                    ..request
                },
                "headers",
            ),
            (
                RequestView {
                    headers: &[("berth-manager", b"me")],
                    ..request
                },
                "headers",
            ),
            (
                RequestView {
                    headers: twice,
                    ..request
                },
                "headers",
            ),
            (
                RequestView {
                    body: ObservedBody::Complete(b"[]"),
                    ..request
                },
                "body",
            ),
            (
                RequestView {
                    body: ObservedBody::Complete(b""),
                    ..request
                },
                "body",
            ),
            (
                RequestView {
                    body: ObservedBody::Streaming,
                    ..request
                },
                "body",
            ),
        ] {
            assert_eq!(
                verify_as(&world, &signed, &request),
                Err(VerifyError::Mismatch(field))
            );
        }
    }

    #[test]
    fn a_streamed_body_is_left_to_the_reader() {
        let world = World::new();
        let mut proof = proof(bob(), to_me());
        proof.body = BodyDigest::Streamed(Sha256::of(BODY));
        let signed = sign(&proof);
        let request = RequestView {
            method: "POST",
            path_and_query: "/v1/vms/x/start",
            headers: &[],
            body: ObservedBody::Streaming,
            delivered_by: None,
        };
        let verified = verify_as(&world, &signed, &request).unwrap();
        assert_eq!(
            verified.proof().body,
            BodyDigest::Streamed(Sha256::of(BODY))
        );
        let short = RequestView {
            body: ObservedBody::Complete(b"{"),
            ..request
        };
        assert_eq!(
            verify_as(&world, &signed, &short),
            Err(VerifyError::Mismatch("body"))
        );
    }

    #[test]
    fn time_and_keys_limit_a_proof() {
        let changed = |change: &dyn Fn(&mut RequestProof)| {
            let mut proof = proof(bob(), to_me());
            change(&mut proof);
            verify(&World::new(), &proof, None).map(|_| ())
        };
        let at = |iat: i64, exp: i64| {
            changed(&|proof| {
                proof.iat = UnixMillis(NOW.0.strict_add_signed(iat));
                proof.exp = UnixMillis(NOW.0.strict_add_signed(exp));
            })
        };
        assert_eq!(at(0, 60_000), Ok(()));
        assert_eq!(at(0, 60_001), Err(VerifyError::LifetimeTooLong));
        assert_eq!(at(30_000, 60_000), Ok(()), "a clock that is a little ahead");
        assert_eq!(at(30_001, 60_000), Err(VerifyError::NotYetValid));
        assert_eq!(at(-1000, -500), Ok(()), "a clock that is a little behind");
        assert_eq!(at(-1001, 0), Err(VerifyError::ProofStale));
        assert_eq!(at(-31_000, -30_000), Err(VerifyError::Expired));
        assert_eq!(at(0, 0), Err(VerifyError::Expired));
        assert_eq!(at(0, -1), Err(VerifyError::Expired));
        let elsewhere = berth_types::FleetId::new([9; 16]);
        assert_eq!(
            changed(&|proof| proof.fleet = elsewhere),
            Err(VerifyError::WrongFleet)
        );

        let with_key = |change: &dyn Fn(&mut crate::PolicyEntry<crate::DeviceSpec>)| {
            let mut world = World::new();
            change(world.policy.devices.get_mut(&name("bob")).unwrap());
            verify(&world, &proof(bob(), to_me()), None).map(|_| ())
        };
        assert_eq!(
            with_key(&|device| device.revoked = true),
            Err(VerifyError::Revoked)
        );
        assert_eq!(
            with_key(&|device| device.spec.expires_at = Some(NOW)),
            Err(VerifyError::Expired)
        );
        let other_key = crate::testing::public(9);
        assert_eq!(
            with_key(&|device| device.spec.public_key = other_key),
            Err(VerifyError::UnknownSigner)
        );
        let stolen = Signed::sign(&proof(bob(), to_me()), &key(9)).unwrap();
        let request = RequestView {
            method: "POST",
            path_and_query: "/v1/vms/x/start",
            headers: &[],
            body: ObservedBody::Complete(BODY),
            delivered_by: None,
        };
        assert_eq!(
            verify_as(&World::new(), &stolen, &request),
            Err(VerifyError::WrongKey)
        );
    }

    #[test]
    fn a_proof_works_once() {
        let world = World::new();
        let signed = sign(&proof(bob(), to_me()));
        let request = RequestView {
            method: "POST",
            path_and_query: "/v1/vms/x/start",
            headers: &[],
            body: ObservedBody::Complete(BODY),
            delivered_by: None,
        };
        let cx = VerifyContext {
            me: node(1),
            keys: &world,
            now: NOW,
            started: NOW,
        };
        let mut replay = ReplayCache::default();
        let altered = RequestView {
            method: "PUT",
            ..request
        };
        assert!(verify_request(&signed, &altered, &cx, &mut replay).is_err());
        assert!(
            replay.is_empty(),
            "a refused request must not use up the nonce"
        );
        verify_request(&signed, &request, &cx, &mut replay).unwrap();
        assert_eq!(
            verify_request(&signed, &request, &cx, &mut replay),
            Err(VerifyError::Replayed)
        );
    }

    #[test]
    fn a_request_runs_only_where_it_was_sent() {
        let (home, attic, cellar) = (node(1), node(2), node(3));
        let peer = SignerId::Node(attic);
        let fanout = |via| RequestTarget::Fanout { via };
        let start = ("POST", "/v1/vms/x/start");
        let create = ("POST", "/v1/vms");
        let list = ("GET", "/v1/vms?project=lab");
        let ok = |local_only| Some(local_only);
        for (what, signer, target, (method, path), delivered_by, expected) in [
            ("a client here", bob(), to_me(), start, None, ok(false)),
            (
                "a client elsewhere",
                bob(),
                RequestTarget::Node(attic),
                start,
                None,
                None,
            ),
            (
                "a client's proof from a node",
                bob(),
                to_me(),
                start,
                Some(attic),
                None,
            ),
            ("a node", peer, to_me(), start, Some(attic), ok(false)),
            (
                "a node's proof from another",
                peer,
                to_me(),
                start,
                Some(cellar),
                None,
            ),
            (
                "a node's proof from a client",
                peer,
                to_me(),
                start,
                None,
                None,
            ),
            (
                "a create for this node only",
                bob(),
                to_me(),
                create,
                None,
                None,
            ),
            ("a create", bob(), place(), create, None, ok(false)),
            (
                "a sandbox",
                bob(),
                place(),
                ("POST", "/v1/sandboxes"),
                None,
                ok(false),
            ),
            (
                "a create through a node",
                bob(),
                place(),
                create,
                Some(attic),
                None,
            ),
            (
                "a create by a node",
                peer,
                place(),
                create,
                Some(attic),
                None,
            ),
            (
                "a node's create from a client",
                peer,
                place(),
                create,
                None,
                None,
            ),
            (
                "a client's create at a node that only runs it",
                bob(),
                RequestTarget::Place {
                    via: attic,
                    nodes: vec![home],
                },
                create,
                None,
                None,
            ),
            (
                "a placed delete",
                bob(),
                place(),
                ("DELETE", "/v1/vms/x"),
                None,
                None,
            ),
            (
                "a placed list",
                bob(),
                place(),
                ("GET", "/v1/vms"),
                None,
                None,
            ),
            (
                "a create for another entry node",
                bob(),
                RequestTarget::Place {
                    via: attic,
                    nodes: vec![home],
                },
                create,
                Some(attic),
                None,
            ),
            ("a list", bob(), fanout(home), list, None, ok(false)),
            (
                "a list that was passed on",
                bob(),
                fanout(attic),
                list,
                Some(attic),
                ok(true),
            ),
            (
                "a list passed on by another",
                bob(),
                fanout(attic),
                list,
                Some(cellar),
                None,
            ),
            (
                "a list for another node",
                bob(),
                fanout(attic),
                list,
                None,
                None,
            ),
            (
                "a node's own list",
                peer,
                fanout(attic),
                list,
                Some(attic),
                ok(true),
            ),
            (
                "a list in another's name",
                peer,
                fanout(cellar),
                list,
                Some(cellar),
                None,
            ),
            (
                "a change for all nodes",
                bob(),
                fanout(attic),
                start,
                Some(attic),
                None,
            ),
        ] {
            let proof = RequestProof {
                method: method.to_owned(),
                path_and_query: path.to_owned(),
                ..proof(signer, target)
            };
            let verified = verify(&World::new(), &proof, delivered_by);
            let expected = expected.ok_or(VerifyError::WrongTarget);
            assert_eq!(
                verified.map(|verified| verified.local_only()),
                expected,
                "{what}"
            );
        }
    }

    #[test]
    fn a_node_speaks_only_for_its_own_channels() {
        let mut world = World::new();
        let uids = [(name("attic"), 1001)].into();
        world
            .policy
            .users
            .get_mut(&name("bob"))
            .unwrap()
            .spec
            .local_uids = uids;
        let speak = |signer: SignerId, channel: ChannelPrincipal| {
            let mut proof = proof(signer, to_me());
            proof.on_behalf = Some(channel);
            let delivered_by = match signer {
                SignerId::Node(node) => Some(node),
                _ => None,
            };
            verify(&world, &proof, delivered_by).map(VerifiedRequest::into_principal)
        };
        let attic = SignerId::Node(node(2));
        let user = |uid, user| ChannelPrincipal::LocalUser {
            uid,
            user: name(user),
        };
        assert_eq!(
            speak(attic, user(1001, "bob")),
            Ok(Principal::User {
                user: name("bob"),
                via: UserVia::LocalSocket {
                    node: node(2),
                    uid: 1001
                },
            })
        );
        assert_eq!(
            speak(
                attic,
                ChannelPrincipal::LocalAdmin {
                    uid: 0,
                    manifest: None
                }
            ),
            Ok(crate::testing::root_on(2))
        );
        let own = guest(&[(1, 1), (5, 2)]);
        assert_eq!(
            speak(attic, ChannelPrincipal::Workload(own.clone())),
            Ok(Principal::Workload(own.clone()))
        );

        let other_node = guest(&[(5, 1)]);
        let borrowed = WorkloadId {
            chain: chain(&[(5, 1), (6, 2)]),
            ..own.clone()
        };
        let moved = WorkloadId {
            node: node(2),
            ..other_node.clone()
        };
        for (signer, channel) in [
            (attic, user(1001, "alice")),
            (attic, user(1000, "alice")),
            (SignerId::Node(node(3)), user(1001, "bob")),
            (bob(), user(1001, "bob")),
            (
                bob(),
                ChannelPrincipal::LocalAdmin {
                    uid: 0,
                    manifest: None,
                },
            ),
            (attic, ChannelPrincipal::Workload(other_node)),
            (attic, ChannelPrincipal::Workload(borrowed)),
            (attic, ChannelPrincipal::Workload(moved)),
            (
                SignerId::Token(token_id("ci")),
                ChannelPrincipal::Workload(own),
            ),
        ] {
            let what = format!("{channel:?}");
            assert_eq!(
                speak(signer, channel),
                Err(VerifyError::NotItsChannel),
                "{what}"
            );
        }
    }

    #[test]
    fn signer_ids_are_told_apart_by_their_prefix() {
        for id in [
            bob(),
            SignerId::Token(token_id("ci")),
            SignerId::Node(node(1)),
        ] {
            assert_eq!(id.to_string().parse(), Ok(id));
        }
        for text in ["", "d_", "f_aaaaaaaaaaaaaaaaaaaaaaaaaa", "bob"] {
            assert!(text.parse::<SignerId>().is_err());
        }
    }

    proptest! {
        #[test]
        fn a_header_never_passes_for_another(
            a in prop::collection::vec((0..5usize, prop::collection::vec(any::<u8>(), 0..4)), 0..4),
            b in prop::collection::vec((0..5usize, prop::collection::vec(any::<u8>(), 0..4)), 0..4),
        ) {
            let digest = |headers: &[(usize, Vec<u8>)]| {
                let headers: Vec<_> = (headers.iter())
                    .map(|(name, value)| (COVERED_HEADERS[*name], value.as_slice()))
                    .collect();
                headers_digest(&headers)
            };
            // Only the order of different headers is free.
            let sorted = |headers: &[(usize, Vec<u8>)]| {
                let mut headers = headers.to_vec();
                headers.sort_by_key(|(name, _)| *name);
                headers
            };
            prop_assert_eq!(digest(&a) == digest(&b), sorted(&a) == sorted(&b));
        }
    }
}
