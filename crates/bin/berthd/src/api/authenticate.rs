use std::sync::PoisonError;

use berth_api::{AuditRecord, OpSpec, PROOF_HEADER, PeerKind, Problem, ProblemCode, Verdict};
use berth_auth::{
    BodyDigest, ChannelPrincipal, ObservedBody, Principal, RequestProof, RequestTarget,
    RequestView, Signed, SignerId, UserVia, VerifyContext, VerifyError, verify_request,
};
use berth_service::UnixPeer;
use berth_transport::PeerIdentity;
use berth_types::{Blake3, NodeId, Sha256};
use http::{Method, request::Parts};

use super::Api;

/// Who asks, and how that is known.
#[derive(Clone)]
pub struct Caller {
    pub principal: Principal,
    pub peer: PeerIdentity,
    /// The caller's own signature, or that of a node that passes a request on. Without one, the
    /// kernel said who it is.
    pub proof: Option<Signed<RequestProof>>,
    /// Which nodes the proof allows to answer.
    pub allows: Option<RequestTarget>,
    /// The node that speaks for a caller on one of its own channels.
    pub via: Option<NodeId>,
    /// Another node collects the answers, so this one must not ask any other.
    pub local_only: bool,
    /// What an upload must hash to.
    pub upload: Option<Sha256>,
}

impl Caller {
    fn on_channel(principal: Principal, peer: PeerIdentity) -> Self {
        Self {
            principal,
            peer,
            proof: None,
            allows: None,
            via: None,
            local_only: false,
            upload: None,
        }
    }

    /// For whom this node may sign a request to another one. A service gets no further than its own
    /// node, and whoever has a key signs with that.
    pub fn channel(&self) -> Option<ChannelPrincipal> {
        if self.proof.is_some() {
            return None;
        }
        match &self.principal {
            Principal::LocalAdmin { uid, manifest, .. } => Some(ChannelPrincipal::LocalAdmin {
                uid: *uid,
                manifest: manifest.clone(),
            }),
            Principal::User {
                user,
                via: UserVia::LocalSocket { uid, .. },
            } => Some(ChannelPrincipal::LocalUser {
                uid: *uid,
                user: user.clone(),
            }),
            Principal::Workload(who) => Some(ChannelPrincipal::Workload(who.clone())),
            _ => None,
        }
    }
}

pub fn peer_kind(peer: &PeerIdentity) -> PeerKind {
    match peer {
        PeerIdentity::Unix { .. } => PeerKind::LocalSocket,
        PeerIdentity::Guest { .. } => PeerKind::Guest,
        PeerIdentity::Endpoint { .. } | PeerIdentity::Memory => PeerKind::Fleet,
    }
}

/// Who is at the other end, and who it says it is. The latter is not verified.
fn claimed(parts: &Parts) -> String {
    let peer = parts.extensions.get().and_then(|peer| match peer {
        PeerIdentity::Unix { uid, .. } => Some(format!("from uid {uid}")),
        PeerIdentity::Guest { vm, .. } => Some(format!("from VM {vm}")),
        PeerIdentity::Endpoint { key, .. } => Some(format!("from {}", Blake3::new(*key))),
        PeerIdentity::Memory => None,
    });
    let proof = parts.headers.get(PROOF_HEADER).and_then(|token| {
        let signed = Signed::<RequestProof>::from_token(token.to_str().ok()?).ok()?;
        signed.peek_unverified().ok()
    });
    let claim = proof.map(|proof| format!("as {}", proof.signer));
    let known: Vec<_> = [peer, claim].into_iter().flatten().collect();
    known.join(" ")
}

impl Api {
    /// A guest is who its VM is, whatever it sends. Everybody else may sign, on any channel.
    pub async fn authenticate(
        &self,
        parts: &Parts,
        body: Option<&[u8]>,
        peer: &PeerIdentity,
    ) -> Result<Caller, Problem> {
        if let PeerIdentity::Guest { vm, incarnation } = *peer {
            if !self.deps.late.fleet()?.own_settings().guest_api {
                let detail = "this node lets no guest use the API";
                return Err(Problem::new(ProblemCode::Forbidden, detail));
            }
            let who = self.deps.late.workload()?.identity(vm, incarnation).await?;
            return Ok(Caller::on_channel(Principal::Workload(who), *peer));
        }
        if parts.headers.contains_key(PROOF_HEADER) {
            return self.verify(parts, body, peer).await;
        }
        let PeerIdentity::Unix { uid, gid, pid } = *peer else {
            let detail = "the request is not signed";
            return Err(Problem::new(ProblemCode::Unauthenticated, detail));
        };
        let access = self.deps.late.access()?;
        let principal = access.local_principal(UnixPeer { uid, gid, pid }).await?;
        Ok(Caller::on_channel(principal, *peer))
    }

    async fn verify(
        &self,
        parts: &Parts,
        body: Option<&[u8]>,
        peer: &PeerIdentity,
    ) -> Result<Caller, Problem> {
        let mut tokens = parts.headers.get_all(PROOF_HEADER).iter();
        let (Some(token), None) = (tokens.next(), tokens.next()) else {
            return Err(VerifyError::Malformed.into());
        };
        let token = token.to_str().map_err(|_| VerifyError::Malformed)?;
        let signed = Signed::<RequestProof>::from_token(token)?;
        let headers: Vec<_> = (parts.headers.iter())
            .map(|(name, value)| (name.as_str(), value.as_bytes()))
            .collect();
        let view = RequestView {
            method: parts.method.as_str(),
            path_and_query: parts.uri.path_and_query().map_or("/", |path| path.as_str()),
            headers: &headers,
            body: body.map_or(ObservedBody::Streaming, ObservedBody::Complete),
            delivered_by: peer.node(),
        };
        let keys = self.deps.late.access()?.directory();
        let context = VerifyContext {
            me: self.deps.node.id,
            keys: &*keys,
            now: self.deps.clock.now(),
            started: self.floor.started,
        };
        let verified = {
            let mut replay = self.replay.lock().unwrap_or_else(PoisonError::into_inner);
            verify_request(&signed, &view, &context, &mut replay)?
        };
        let proof = verified.proof();
        let only_looks = parts.method == Method::GET;
        self.floor.cover(proof.iat, only_looks).await?;
        Ok(Caller {
            peer: *peer,
            allows: Some(proof.target.clone()),
            via: match (proof.signer, &proof.on_behalf) {
                (SignerId::Node(node), Some(_)) => Some(node),
                _ => None,
            },
            local_only: verified.local_only(),
            upload: match proof.body {
                BodyDigest::Streamed(digest) => Some(digest),
                BodyDigest::Empty | BodyDigest::Blake3(_) => None,
            },
            principal: verified.into_principal(),
            proof: Some(signed),
        })
    }

    /// For a request that is turned away before anybody looks at what it is about.
    pub async fn audit_early(
        &self,
        spec: &OpSpec,
        parts: &Parts,
        request_id: &str,
        caller: Option<&Caller>,
        verdict: Verdict,
    ) -> Result<(), Problem> {
        let record = AuditRecord {
            at: self.deps.clock.now(),
            node: self.deps.node.id,
            request_id: request_id.to_owned(),
            principal: caller.map(|caller| caller.principal.clone()),
            op: spec.id.to_owned(),
            // Nobody has looked for the target, but somebody has to be able to find the caller.
            target: caller.map_or_else(|| claimed(parts), |_| String::new()),
            verdict,
            peer: parts.extensions.get().map_or(PeerKind::Unknown, peer_kind),
            proof: caller.and_then(|caller| Some(caller.proof.as_ref()?.digest())),
            count: 1,
        };
        self.audit(record).await
    }

    /// Fails for what is allowed, because nothing may happen that the log does not know. A refusal
    /// stands even if nobody can write it down.
    pub async fn audit(&self, record: AuditRecord) -> Result<(), Problem> {
        let allows = record.is_allowed();
        let (op, request) = (record.op.clone(), record.request_id.clone());
        let stored = match self.deps.late.access() {
            Ok(access) => access.audit(record).await,
            Err(problem) => Err(problem),
        };
        match stored {
            Err(problem) if !allows => {
                let detail = problem.detail;
                tracing::error!(op, request, detail, "a refusal is not in the audit log");
                Ok(())
            }
            stored => stored,
        }
    }
}
