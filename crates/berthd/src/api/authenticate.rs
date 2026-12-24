use std::sync::PoisonError;

use berth_api::{AuditRecord, OpSpec, PROOF_HEADER, PeerKind, Problem, ProblemCode, Verdict};
use berth_auth::{
    ObservedBody, Principal, RequestProof, RequestView, Signed, VerifyContext, VerifyError,
    verify_request,
};
use berth_service::UnixPeer;
use berth_transport::PeerIdentity;
use http::request::Parts;

use super::Api;

/// Who asks, and how that is known.
pub struct Caller {
    pub principal: Principal,
    pub peer: PeerKind,
    /// The caller's own signature. Without one, the kernel said who it is.
    pub proof: Option<Signed<RequestProof>>,
}

pub fn peer_kind(peer: &PeerIdentity) -> PeerKind {
    match peer {
        PeerIdentity::Unix { .. } => PeerKind::LocalSocket,
        PeerIdentity::Guest { .. } => PeerKind::Guest,
        PeerIdentity::Endpoint { .. } | PeerIdentity::Memory => PeerKind::Fleet,
    }
}

impl Api {
    /// A guest is who its VM is, whatever it sends. Everybody else may sign, on any channel.
    pub async fn authenticate(
        &self,
        parts: &Parts,
        body: Option<&[u8]>,
        peer: &PeerIdentity,
    ) -> Result<Caller, Problem> {
        if let PeerIdentity::Guest { .. } = peer {
            return Err(Problem::not_implemented("the API for guests"));
        }
        if parts.headers.contains_key(PROOF_HEADER) {
            return self.verify(parts, body, peer);
        }
        let PeerIdentity::Unix { uid, gid, pid } = *peer else {
            let detail = "the request is not signed";
            return Err(Problem::new(ProblemCode::Unauthenticated, detail));
        };
        let access = self.deps.late.access()?;
        Ok(Caller {
            principal: access.local_principal(UnixPeer { uid, gid, pid }).await?,
            peer: peer_kind(peer),
            proof: None,
        })
    }

    fn verify(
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
        let proof = Signed::<RequestProof>::from_token(token)?;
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
            started: self.started,
        };
        let mut replay = self.replay.lock().unwrap_or_else(PoisonError::into_inner);
        let verified = verify_request(&proof, &view, &context, &mut replay)?;
        Ok(Caller {
            principal: verified.into_principal(),
            peer: peer_kind(peer),
            proof: Some(proof),
        })
    }

    pub async fn audit_stranger(
        &self,
        spec: &OpSpec,
        peer: &PeerIdentity,
        request_id: &str,
        problem: &Problem,
    ) -> Result<(), Problem> {
        let record = AuditRecord {
            at: self.deps.clock.now(),
            node: self.deps.node.id,
            request_id: request_id.to_owned(),
            principal: None,
            op: spec.id.to_owned(),
            target: String::new(),
            verdict: Verdict::Unauthenticated {
                reason: problem.detail.clone(),
            },
            peer: peer_kind(peer),
            proof: None,
            count: 1,
        };
        self.deps.late.access()?.audit(record).await
    }
}
