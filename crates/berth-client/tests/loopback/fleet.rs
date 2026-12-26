//! A fleet in memory. Every node answers as the test says, once the proof has been checked.

use std::{
    collections::VecDeque,
    path::Path,
    sync::{Arc, Mutex},
};

use berth_api::{PROOF_HEADER, Problem, ProblemCode};
use berth_auth::{
    BodyDigest, KeyDirectory, KeyRecord, ObservedBody, Principal, ReplayCache, RequestProof,
    RequestTarget, RequestView, Signed, Signer, SignerId, SoftwareKey, VerifyContext, VerifyError,
    verify_request,
};
use berth_client::{Client, ConnectOptions, Context, KeyKind, KeyRef, RequestSigner};
use berth_fleet_core::{NodeAddr, NodeRecord};
use berth_transport::{
    DigestBody, MemoryTransport, PeerIdentity, ServerLimits, StreamSender, accept_upgrade, serve,
};
use berth_types::{Arch, DeviceId, FleetId, Name, NodeId, UnixMillis};
use bytes::Bytes;
use http::{HeaderMap, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::{body::Incoming, service::service_fn};
use serde::Serialize;

pub const FLEET: FleetId = FleetId::new([9; 16]);

pub fn name(name: &str) -> Name {
    name.parse().unwrap()
}

pub fn now() -> UnixMillis {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    UnixMillis(now.unwrap().as_millis().try_into().unwrap())
}

/// Knows one device of the user `ana`.
struct Directory {
    fleet: FleetId,
    device: berth_auth::PublicKey,
}

impl KeyDirectory for Directory {
    fn home(&self) -> NodeId {
        node(1)
    }

    fn fleet(&self) -> FleetId {
        self.fleet
    }

    fn key(&self, id: &SignerId) -> Option<KeyRecord> {
        let device = DeviceId::from_digest(&self.device.digest());
        (*id == SignerId::Device(device)).then(|| KeyRecord {
            key: self.device,
            owner: Some(name("ana")),
            name: name("laptop"),
            revoked: false,
            not_after: None,
            roles_ceiling: None,
        })
    }

    fn local_user(&self, _: &NodeId, _: u32) -> Option<Name> {
        None
    }
}

/// A request that a node accepted as genuine.
#[derive(Clone, Debug)]
pub struct Seen {
    pub node: NodeId,
    pub method: String,
    pub path: String,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub proof: Option<RequestProof>,
    pub token: Option<String>,
}

impl Seen {
    pub fn target(&self) -> &RequestTarget {
        &self.proof.as_ref().unwrap().target
    }
}

pub enum Answer {
    Json(u16, String),
    Raw(u16, &'static str),
    /// Accepts the stream, sends one message and closes it.
    Stream(&'static str),
    /// Drops the connection without a reply.
    HangUp,
    /// Never replies.
    Silence,
}

pub fn ok(body: &impl Serialize) -> Answer {
    status(200, body)
}

pub fn status(status: u16, body: &impl Serialize) -> Answer {
    Answer::Json(status, serde_json::to_string(body).unwrap())
}

pub fn problem(code: ProblemCode) -> Answer {
    refuse(Problem::new(code, "because the test says so"))
}

pub fn misdirected(to: NodeId) -> Answer {
    refuse(Problem::new(ProblemCode::Misdirected, "not here").with_hint(to.to_string()))
}

pub fn refuse(problem: Problem) -> Answer {
    status(problem.status, &problem)
}

type Script = Box<dyn FnMut(&Seen) -> Answer + Send>;

struct NodeState {
    fleet: FleetId,
    id: NodeId,
    device: berth_auth::PublicKey,
    started: UnixMillis,
    replay: Mutex<ReplayCache>,
    script: Mutex<Script>,
    log: Arc<Mutex<Vec<Seen>>>,
}

pub struct Fleet {
    pub id: FleetId,
    pub transport: MemoryTransport,
    pub device: Arc<SoftwareKey>,
    log: Arc<Mutex<Vec<Seen>>>,
}

pub fn node(n: u8) -> NodeId {
    NodeId::from_digest(&node_key(n).public().digest())
}

pub fn node_key(n: u8) -> SoftwareKey {
    SoftwareKey::from_secret(&[n; 32]).unwrap()
}

pub fn addr(n: u8) -> NodeAddr {
    NodeAddr {
        node: node(n),
        transport_key: [n; 32],
        direct: Vec::new(),
        relays: Vec::new(),
    }
}

/// What the roster says about the node, which is named `node-<n>`.
pub fn member(n: u8) -> NodeRecord {
    NodeRecord {
        id: node(n),
        name: name(&format!("node-{n}")),
        sign_key: node_key(n).public(),
        transport_key: [n; 32],
        arch: Arch::X86_64,
        labels: Default::default(),
        pools: Default::default(),
        explicit_only: false,
        addrs: Vec::new(),
        joined: UnixMillis(0),
    }
}

impl Default for Fleet {
    fn default() -> Self {
        Self {
            id: FLEET,
            transport: MemoryTransport::default(),
            device: Arc::new(SoftwareKey::from_secret(&[200; 32]).unwrap()),
            log: Arc::default(),
        }
    }
}

impl Fleet {
    /// Starts a node that answers with `script`.
    pub fn start(&self, n: u8, script: impl FnMut(&Seen) -> Answer + Send + 'static) {
        self.start_since(n, UnixMillis(0), script);
    }

    /// The node refuses proofs from before `started`.
    pub fn start_since(
        &self,
        n: u8,
        started: UnixMillis,
        script: impl FnMut(&Seen) -> Answer + Send + 'static,
    ) {
        let state = Arc::new(NodeState {
            fleet: self.id,
            id: node(n),
            device: self.device.public(),
            started,
            replay: Mutex::default(),
            script: Mutex::new(Box::new(script)),
            log: self.log.clone(),
        });
        let listener = self.transport.listen(node(n));
        tokio::spawn(async move {
            let service = service_fn(move |request| handle(state.clone(), request));
            let never = std::future::pending();
            serve(&*listener, service, ServerLimits::default(), never).await;
        });
    }

    /// Answers with each of these in turn.
    pub fn start_with(&self, n: u8, answers: impl IntoIterator<Item = Answer>) {
        let mut answers: VecDeque<_> = answers.into_iter().collect();
        self.start(n, move |seen| {
            answers
                .pop_front()
                .unwrap_or_else(|| panic!("unexpected request {} {}", seen.method, seen.path))
        });
    }

    pub fn context(&self, nodes: impl IntoIterator<Item = u8>) -> Context {
        Context {
            name: name("test"),
            fleet: self.id,
            signer: KeyRef {
                kind: KeyKind::Device,
                file: Path::new("/nonexistent").to_owned(),
            },
            user: name("ana"),
            nodes: nodes.into_iter().map(addr).collect(),
            relays: Vec::new(),
            authorities: Vec::new(),
            home: None,
            members: (1..=3).map(member).collect(),
        }
    }

    pub fn client(&self, nodes: impl IntoIterator<Item = u8>) -> Client {
        self.client_with(nodes, ConnectOptions::default())
    }

    pub fn client_with(
        &self,
        nodes: impl IntoIterator<Item = u8>,
        options: ConnectOptions,
    ) -> Client {
        self.client_of(self.context(nodes), options)
    }

    pub fn client_of(&self, context: Context, options: ConnectOptions) -> Client {
        Client::with_dialer(
            Arc::new(self.transport.clone()),
            RequestSigner::device(self.id, self.device.clone()),
            context,
            options,
        )
    }

    /// Every request so far, in order.
    pub fn seen(&self) -> Vec<Seen> {
        self.log.lock().unwrap().clone()
    }

    /// The node and path of every request so far.
    pub fn trace(&self) -> Vec<(NodeId, String)> {
        let seen = self.seen();
        seen.into_iter()
            .map(|seen| (seen.node, seen.path))
            .collect()
    }
}

/// `None` hangs up.
async fn handle(
    state: Arc<NodeState>,
    mut request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, std::io::Error> {
    assert!(request.extensions().get::<PeerIdentity>().is_some());
    let upgrade = accept_upgrade(&mut request).ok();
    let (head, body) = request.into_parts();
    let token = head.headers.get(PROOF_HEADER);
    let token = token.map(|token| token.to_str().unwrap().to_owned());
    let signed: Option<Signed<RequestProof>> = token.as_ref().map(|token| token.parse().unwrap());
    let digest = signed
        .as_ref()
        .map(|proof| proof.peek_unverified().unwrap().body);

    let view = |body| {
        let headers: Vec<_> = head
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_bytes()))
            .collect();
        let Some(signed) = &signed else {
            return Ok(None);
        };
        let request = RequestView {
            method: head.method.as_str(),
            path_and_query: head.uri.path_and_query().unwrap().as_str(),
            headers: &headers,
            body,
            delivered_by: None,
        };
        let keys = Directory {
            fleet: state.fleet,
            device: state.device,
        };
        let context = VerifyContext {
            me: state.id,
            keys: &keys,
            now: now(),
            started: state.started,
        };
        let mut replay = state.replay.lock().unwrap();
        verify_request(signed, &request, &context, &mut replay)
            .map(|verified| Some(verified.into_principal()))
    };
    let (verified, body) = match digest {
        // As a real node: the proof is checked first, and the digest while the body is read.
        Some(BodyDigest::Streamed(sha256)) => match view(ObservedBody::Streaming) {
            Ok(principal) => match DigestBody::new(body, sha256).collect().await {
                Ok(body) => (Ok(principal), body.to_bytes()),
                Err(_) => (Err(VerifyError::Mismatch("body")), Bytes::new()),
            },
            Err(error) => (Err(error), Bytes::new()),
        },
        _ => {
            let body = body.collect().await.map_err(std::io::Error::other)?;
            let body = body.to_bytes();
            (view(ObservedBody::Complete(&body)), body)
        }
    };
    let answer = match verified {
        Err(error) => refuse(error.into()),
        Ok(principal) => {
            assert!(matches!(principal, None | Some(Principal::User { .. })));
            let seen = Seen {
                node: state.id,
                method: head.method.to_string(),
                path: head.uri.to_string(),
                headers: head.headers.clone(),
                body,
                proof: signed.map(|proof| proof.peek_unverified().unwrap()),
                token,
            };
            state.log.lock().unwrap().push(seen.clone());
            (state.script.lock().unwrap())(&seen)
        }
    };
    let (status, body) = match answer {
        Answer::Json(status, body) => (status, body),
        Answer::Raw(status, body) => (status, body.to_owned()),
        Answer::HangUp => return Err(std::io::ErrorKind::ConnectionAborted.into()),
        Answer::Silence => std::future::pending().await,
        Answer::Stream(message) => {
            let (reply, io) = upgrade.expect("a request for a stream");
            tokio::spawn(async move {
                let io = io.await.unwrap();
                let stream = berth_transport::ApiStream::server(io).await;
                greet(stream.split().0, message).await;
            });
            return Ok(reply.map(|_| Full::default()));
        }
    };
    let mut reply = Response::new(Full::from(body));
    *reply.status_mut() = StatusCode::from_u16(status).unwrap();
    Ok(reply)
}

async fn greet(mut stream: StreamSender, message: &'static str) {
    let channel = berth_api::StreamChannel::Stdout;
    stream.send(channel, message.into()).await.unwrap();
    stream.close().await.unwrap();
}
