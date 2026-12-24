use std::{sync::Arc, time::Duration};

use berth_api::{MAX_JSON_BODY, NoPath, NoQuery, Op, Payload, PayloadKind, Problem, ProblemCode};
use berth_auth::{BodyDigest, ChannelPrincipal, RequestTarget, Signer, WorkloadId};
use berth_client::{ProofScope, RequestSigner};
use berth_fleet_core::{NodeAddr, NodeRecord, Roster};
use berth_transport::{Dialer, send};
use berth_types::NodeId;
use bytes::Bytes;
use http::{HeaderValue, Request, header};
use http_body_util::{BodyExt as _, Full, Limited};
use serde::{Serialize, de::DeserializeOwned};
use tokio::time::timeout;

const TIMEOUT: Duration = Duration::from_secs(10);

/// Asks other nodes, in the name of this one or of one of its guests.
pub struct Peers {
    signer: Arc<dyn Signer>,
}

impl Peers {
    pub fn new(signer: Arc<dyn Signer>) -> Self {
        Self { signer }
    }

    pub async fn call<B, R>(
        &self,
        (roster, dialer): (&Roster, &dyn Dialer),
        to: NodeId,
        op: &Op<NoPath, NoQuery, B, R>,
        body: &B,
        on_behalf: Option<&WorkloadId>,
    ) -> Result<R, Problem>
    where
        B: Payload + Serialize,
        R: Payload + DeserializeOwned,
    {
        let body: Bytes = (serde_json::to_vec(body))
            .map_err(|error| Problem::new(ProblemCode::Internal, error.to_string()))?
            .into();
        let attempt = || async {
            let once = self.attempt((roster, dialer), to, op, body.clone(), on_behalf);
            timeout(TIMEOUT, once).await.unwrap_or_else(|_| {
                let detail = format!("no answer from node {to}");
                Err(Problem::new(ProblemCode::Timeout, detail))
            })
        };
        match attempt().await {
            Err(problem) if problem.code == ProblemCode::ProofStale => attempt().await,
            reply => reply,
        }
    }

    async fn attempt<B, R>(
        &self,
        (roster, dialer): (&Roster, &dyn Dialer),
        to: NodeId,
        op: &Op<NoPath, NoQuery, B, R>,
        body: Bytes,
        on_behalf: Option<&WorkloadId>,
    ) -> Result<R, Problem>
    where
        B: Payload,
        R: Payload + DeserializeOwned,
    {
        let lost = |error: String| {
            let detail = format!("node {to}: {error}");
            Problem::new(ProblemCode::Unreachable, detail)
        };
        let internal = |error: String| Problem::new(ProblemCode::Internal, error);
        let record = roster
            .node(&to)
            .ok_or_else(|| lost("it is not in the fleet".into()))?;
        let connection = dialer.dial(&address(roster, record)).await;
        let connection = connection.map_err(|error| lost(error.to_string()))?;
        let io = connection.open().await;
        let io = io.map_err(|error| lost(error.to_string()))?;

        let mut head = Request::builder()
            .method(op.spec.method.key())
            .uri(op.path(&NoPath {}))
            .header(header::HOST, HeaderValue::from_static("berth"))
            .header(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            )
            .body(())
            .map_err(|error| internal(error.to_string()))?;
        let scope = ProofScope {
            on_behalf: on_behalf.cloned().map(ChannelPrincipal::Workload),
            roster_head: Some(roster.head().2),
            ..ProofScope::new(RequestTarget::Node(to), BodyDigest::of(&body))
        };
        RequestSigner::node(roster.fleet_id(), self.signer.clone())
            .sign(&mut head, scope)
            .map_err(|error| internal(error.to_string()))?;

        let reply = send(io, head.map(|()| Full::new(body))).await;
        let reply = reply.map_err(|error| lost(error.to_string()))?;
        let success = reply.status().is_success();
        let body = Limited::new(reply.into_body(), MAX_JSON_BODY).collect();
        let body = body.await.map_err(|error| lost(error.to_string()))?;
        let body = body.to_bytes();
        if !success {
            return Err(serde_json::from_slice(&body)
                .unwrap_or_else(|_| lost("it refused without saying why".into())));
        }
        let body = if R::KIND == PayloadKind::Empty {
            &b"null"[..]
        } else {
            &body
        };
        serde_json::from_slice(body).map_err(|error| lost(format!("its answer: {error}")))
    }
}

fn address(roster: &Roster, node: &NodeRecord) -> NodeAddr {
    let relays = roster.relays().filter(|relay| !relay.disabled);
    NodeAddr {
        node: node.id,
        transport_key: node.transport_key,
        direct: node.addrs.clone(),
        relays: relays.cloned().collect(),
    }
}
