use std::sync::Arc;

use berth_api::PROOF_HEADER;
use berth_auth::{
    BodyDigest, ChannelPrincipal, MAX_PROOF_LIFETIME, RequestProof, RequestTarget, SignError,
    Signed, Signer, SignerId, SoftwareKey, headers_digest,
};
use berth_fleet_core::{HelloAudience, HelloSigner, InviteGrant, PeerHello};
use berth_transport::HelloSource;
use berth_types::{Blake3, DeviceId, FleetId, NodeId, TokenId, UnixMillis};
use http::{HeaderValue, Request};

use crate::clock::now;

/// Signs the requests of one device, token or node to one fleet.
#[derive(Clone)]
pub struct RequestSigner {
    fleet: FleetId,
    id: SignerId,
    key: Arc<dyn Signer>,
}

/// What a proof says besides the request itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProofScope {
    pub target: RequestTarget,
    pub body: BodyDigest,
    /// Set only by a node, for whoever spoke on one of its own channels.
    pub on_behalf: Option<ChannelPrincipal>,
    /// The newest state of the fleet that the signer knows.
    pub roster_head: Option<Blake3>,
}

impl ProofScope {
    pub fn new(target: RequestTarget, body: BodyDigest) -> Self {
        Self {
            target,
            body,
            on_behalf: None,
            roster_head: None,
        }
    }
}

impl RequestSigner {
    pub fn device(fleet: FleetId, key: Arc<dyn Signer>) -> Self {
        let id = DeviceId::from_digest(&key.public().digest());
        Self::new(fleet, SignerId::Device(id), key)
    }

    pub fn token(fleet: FleetId, key: Arc<dyn Signer>) -> Self {
        let id = TokenId::from_digest(&key.public().digest());
        Self::new(fleet, SignerId::Token(id), key)
    }

    pub fn node(fleet: FleetId, key: Arc<dyn Signer>) -> Self {
        let id = NodeId::from_digest(&key.public().digest());
        Self::new(fleet, SignerId::Node(id), key)
    }

    fn new(fleet: FleetId, id: SignerId, key: Arc<dyn Signer>) -> Self {
        Self { fleet, id, key }
    }

    pub fn fleet(&self) -> FleetId {
        self.fleet
    }

    pub fn id(&self) -> SignerId {
        self.id
    }

    /// Adds the proof to a request whose covered headers are already there. Every call makes a new
    /// nonce, so a request that is repeated must be signed again.
    pub fn sign<B>(&self, request: &mut Request<B>, scope: ProofScope) -> Result<(), SignError> {
        let proof = self.proof(request, scope, now(), rand::random());
        let token = Signed::sign(&proof, &*self.key)?.to_token();
        let value = HeaderValue::from_str(&token).map_err(|error| SignError(error.to_string()))?;
        request.headers_mut().insert(PROOF_HEADER, value);
        Ok(())
    }

    fn proof<B>(
        &self,
        request: &Request<B>,
        scope: ProofScope,
        now: UnixMillis,
        nonce: [u8; 16],
    ) -> RequestProof {
        let uri = request.uri();
        let path_and_query = uri.path_and_query().map_or("/", |path| path.as_str());
        let headers: Vec<_> = request
            .headers()
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_bytes()))
            .collect();
        RequestProof {
            fleet: self.fleet,
            signer: self.id,
            on_behalf: scope.on_behalf,
            target: scope.target,
            method: request.method().to_string(),
            path_and_query: path_and_query.to_owned(),
            headers: headers_digest(&headers),
            body: scope.body,
            nonce,
            iat: now,
            exp: UnixMillis(now.0.saturating_add(MAX_PROOF_LIFETIME.0)),
            roster_head: scope.roster_head,
        }
    }
}

impl HelloSource for RequestSigner {
    fn hello(&self, endpoint: &[u8; 32], audience: HelloAudience) -> Option<Signed<PeerHello>> {
        let signer = HelloSigner::Key(self.id);
        sign_hello(self.fleet, endpoint, audience, signer, &*self.key)
    }
}

/// Introduces an endpoint that has only an invite.
pub(crate) struct InviteHello {
    pub(crate) fleet: FleetId,
    pub(crate) invite: Signed<InviteGrant>,
    /// The one-time key of the invite.
    pub(crate) key: SoftwareKey,
}

impl HelloSource for InviteHello {
    fn hello(&self, endpoint: &[u8; 32], audience: HelloAudience) -> Option<Signed<PeerHello>> {
        let signer = HelloSigner::Invite(self.invite.clone());
        sign_hello(self.fleet, endpoint, audience, signer, &self.key)
    }
}

fn sign_hello(
    fleet: FleetId,
    endpoint: &[u8; 32],
    audience: HelloAudience,
    signer: HelloSigner,
    key: &dyn Signer,
) -> Option<Signed<PeerHello>> {
    let hello = PeerHello {
        fleet,
        endpoint: *endpoint,
        audience,
        signer,
        exp: UnixMillis(now().0.saturating_add(MAX_PROOF_LIFETIME.0)),
    };
    Signed::sign(&hello, key)
        .inspect_err(|error| tracing::warn!(%error, "cannot introduce this endpoint"))
        .ok()
}

#[cfg(test)]
mod tests {
    use berth_types::Name;

    use super::*;

    const FLEET: FleetId = FleetId::new([1; 16]);

    fn key() -> Arc<SoftwareKey> {
        Arc::new(SoftwareKey::from_secret(&[5; 32]).unwrap())
    }

    fn proof_of<B>(request: &Request<B>, key: &SoftwareKey) -> RequestProof {
        let token = request.headers()[PROOF_HEADER].to_str().unwrap();
        let signed: Signed<RequestProof> = token.parse().unwrap();
        signed.verify(&key.public()).unwrap().into_inner()
    }

    #[test]
    fn a_proof_describes_its_request_and_is_never_repeated() {
        let key = key();
        let signer = RequestSigner::device(FLEET, key.clone());
        let target = RequestTarget::Node(NodeId::new([2; 16]));
        let scope = ProofScope::new(target.clone(), BodyDigest::Empty);
        let mut request = Request::delete("/v1/vms/web?force=true").body(()).unwrap();
        signer.sign(&mut request, scope.clone()).unwrap();
        let first = proof_of(&request, &key);
        assert_eq!((first.fleet, first.signer), (FLEET, signer.id()));
        assert_eq!(
            (first.target.clone(), first.body.clone()),
            (target, BodyDigest::Empty)
        );
        assert_eq!(first.method, "DELETE");
        assert_eq!(first.path_and_query, "/v1/vms/web?force=true");
        assert_eq!(first.exp.0 - first.iat.0, MAX_PROOF_LIFETIME.0);

        signer.sign(&mut request, scope).unwrap();
        assert_eq!(request.headers().get_all(PROOF_HEADER).iter().count(), 1);
        let second = proof_of(&request, &key);
        assert_ne!(first.nonce, second.nonce);
        // The proof does not cover itself.
        assert_eq!(first.headers, second.headers);
    }

    #[test]
    fn every_covered_header_changes_the_proof() {
        let signer = RequestSigner::device(FLEET, key());
        let headers = |add: Option<&'static str>| {
            let mut request = Request::new(());
            if let Some(name) = add {
                let value = HeaderValue::from_static("x");
                request.headers_mut().insert(name, value);
            }
            let scope =
                ProofScope::new(RequestTarget::Node(NodeId::new([2; 16])), BodyDigest::Empty);
            signer
                .proof(&request, scope, UnixMillis(0), [0; 16])
                .headers
        };
        for name in berth_auth::COVERED_HEADERS {
            assert_ne!(headers(Some(name)), headers(None), "{name}");
        }
        assert_eq!(headers(Some("accept")), headers(None));
    }

    #[test]
    fn a_node_can_sign_for_whoever_spoke_to_it() {
        let key = key();
        let signer = RequestSigner::node(FLEET, key.clone());
        let user: Name = "ana".parse().unwrap();
        let caller = ChannelPrincipal::LocalUser { uid: 1000, user };
        let target = RequestTarget::Node(NodeId::new([2; 16]));
        let mut scope = ProofScope::new(target, BodyDigest::Empty);
        scope.on_behalf = Some(caller.clone());
        let mut request = Request::new(());
        signer.sign(&mut request, scope).unwrap();
        let proof = proof_of(&request, &key);
        assert_eq!(proof.on_behalf, Some(caller));
        let node = NodeId::from_digest(&key.public().digest());
        assert_eq!(proof.signer, SignerId::Node(node));
    }

    #[test]
    fn a_hello_introduces_one_endpoint_to_one_audience() {
        let key = key();
        let signer = RequestSigner::token(FLEET, key.clone());
        let audience = HelloAudience::Node(NodeId::new([2; 16]));
        let hello = signer.hello(&[7; 32], audience.clone()).unwrap();
        let hello = hello.verify(&key.public()).unwrap().into_inner();
        assert_eq!((hello.fleet, hello.endpoint), (FLEET, [7; 32]));
        assert_eq!(hello.audience, audience);
        assert_eq!(hello.signer, HelloSigner::Key(signer.id()));
        assert!(hello.exp > now());
    }
}
