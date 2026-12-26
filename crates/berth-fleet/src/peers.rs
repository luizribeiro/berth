//! Requests to other nodes, and what this node knows about how they are.

use std::{
    collections::BTreeMap,
    pin::pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use berth_api::{
    AuthKind, Op, PROOF_HEADER, PathParams, Payload, PayloadKind, Problem, ProblemCode, RosterHead,
};
use berth_auth::{
    BodyDigest, ChannelPrincipal, Permit, Principal, RequestProof, RequestTarget, Signed,
};
use berth_client::{ProofScope, RequestSigner};
use berth_fleet_core::{AdvertFacts, Lost, NodeAddr, NodeAdvert, NodeRecord, Roster, Unreadable};
use berth_service::Deps;
use berth_transport::{BoxIo, Connection, PathInfo, send};
use berth_types::{NodeId, UnixMillis};
use bytes::Bytes;
use futures_util::future::{Either, select};
use http::{
    HeaderName, HeaderValue, Request, Response,
    header::{CONTENT_TYPE, HOST},
};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use serde::{Serialize, de::DeserializeOwned};
use tokio::time::{Instant, sleep, timeout_at};

use crate::{errors::internal, replica::Replica};

/// A reply that is larger is not read to the end.
const MAX_REPLY: usize = 64 << 20;
/// How long a failure counts against a node when it is compared with others.
const FAILURE_MEMORY: u64 = 10 * 60 * 1000;
/// How long to wait before a request is signed again that was signed before the start of its node.
const TOO_EARLY: Duration = Duration::from_millis(200);

#[derive(Debug, thiserror::Error)]
pub enum CallError {
    /// Nothing reached the node.
    #[error("{0}")]
    Unsent(String),
    /// The request may have had its effect.
    #[error("{0}")]
    Unanswered(String),
    #[error("{}", .0.detail)]
    Refused(Box<Problem>),
}

impl From<CallError> for Lost {
    fn from(error: CallError) -> Self {
        Self(error.to_string())
    }
}

impl CallError {
    /// For a read, which has no effect that could be lost.
    pub fn into_problem(self, unreachable: ProblemCode) -> Problem {
        match self {
            Self::Refused(problem) => *problem,
            Self::Unsent(why) | Self::Unanswered(why) => Problem::new(unreachable, why),
        }
    }
}

/// The node that asks, from its own signature.
pub fn asking(permit: &Permit) -> Result<NodeId, Problem> {
    match permit.principal() {
        Some(Principal::Node { node }) => Ok(*node),
        _ => Err(internal("the permit is not for a node")),
    }
}

/// What this node has seen of another one.
#[derive(Clone, Debug, Default)]
pub struct Seen {
    pub online: bool,
    pub at: Option<UnixMillis>,
    pub path: Option<PathInfo>,
    /// The number of its last advert.
    advert: u64,
    /// From that advert, and nothing but the version if this release cannot read them.
    pub facts: AdvertFacts,
    pub head: Option<RosterHead>,
    /// Whether it did not answer the last time that it was asked.
    pub is_silent: bool,
    failures: Vec<UnixMillis>,
}

pub struct Peers {
    deps: Deps,
    replica: Arc<Replica>,
    seen: Mutex<BTreeMap<NodeId, Seen>>,
}

/// How a node can be reached, by what the roster says about it.
pub fn address(roster: &Roster, node: &NodeRecord) -> NodeAddr {
    let relays = roster.relays().filter(|relay| !relay.disabled);
    NodeAddr {
        node: node.id,
        transport_key: node.transport_key,
        direct: node.addrs.clone(),
        relays: relays.cloned().collect(),
    }
}

impl Peers {
    pub fn new(deps: Deps, replica: Arc<Replica>) -> Self {
        Self {
            deps,
            replica,
            seen: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<NodeId, Seen>> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn seen(&self, node: &NodeId) -> Seen {
        self.lock().get(node).cloned().unwrap_or_default()
    }

    pub fn node(&self, id: &NodeId) -> Result<NodeRecord, Problem> {
        let roster = self.replica.roster();
        roster.node(id).cloned().ok_or_else(|| {
            let detail = format!("the node {id} is not in the fleet");
            Problem::new(ProblemCode::NotFound, detail)
        })
    }

    /// Every node of the roster but this one.
    pub fn others(&self) -> Vec<NodeRecord> {
        let roster = self.replica.roster();
        let others = roster.nodes().filter(|node| node.id != self.deps.node.id);
        others.cloned().collect()
    }

    fn record(&self, node: NodeId, update: impl FnOnce(&mut Seen, UnixMillis)) {
        let now = self.deps.clock.now();
        update(self.lock().entry(node).or_default(), now);
    }

    fn answered(&self, node: NodeId, path: PathInfo) {
        self.record(node, |seen, now| {
            seen.online = true;
            seen.at = Some(now);
            seen.path = Some(path);
        });
    }

    fn failed(&self, node: NodeId) {
        self.record(node, |seen, now| {
            seen.online = false;
            seen.path = None;
            seen.is_silent = true;
            seen.failures.retain(|at| at.0 + FAILURE_MEMORY > now.0);
            seen.failures.push(now);
        });
    }

    pub fn learn_head(&self, node: NodeId, head: RosterHead) {
        self.record(node, |seen, _| seen.head = Some(head));
    }

    /// Checks that the node signed the advert for this fleet, and keeps what it says if it is the
    /// latest.
    pub fn learn_advert(
        &self,
        node: &NodeRecord,
        advert: &Signed<NodeAdvert>,
    ) -> Result<Result<AdvertFacts, Unreadable>, Problem> {
        let advert = advert.verify(&node.sign_key)?.into_inner();
        if advert.node != node.id || advert.fleet != self.replica.roster().fleet_id() {
            let detail = "the node sent an offer that is not its own";
            return Err(Problem::new(ProblemCode::Forbidden, detail));
        }
        let read = advert.facts();
        let facts = read.clone().unwrap_or_else(|unreadable| AdvertFacts {
            version: unreadable.version.unwrap_or_default(),
            ..AdvertFacts::default()
        });
        self.record(node.id, |seen, _| {
            if seen.advert < advert.seq {
                (seen.advert, seen.facts) = (advert.seq, facts);
            }
        });
        Ok(read)
    }

    pub fn recent_failures(&self) -> BTreeMap<NodeId, u32> {
        let now = self.deps.clock.now();
        let count = |seen: &Seen| {
            let recent = (seen.failures.iter()).filter(|at| at.0 + FAILURE_MEMORY > now.0);
            u32::try_from(recent.count()).unwrap_or(u32::MAX)
        };
        (self.lock().iter())
            .map(|(node, seen)| (*node, count(seen)))
            .collect()
    }

    /// Opens a stream to the node. The transport shares connections, so one that broke unnoticed
    /// gets a second try.
    async fn open(&self, node: &NodeRecord) -> Result<(BoxIo, Arc<dyn Connection>), CallError> {
        let unsent = |why: &dyn std::fmt::Display| CallError::Unsent(why.to_string());
        let address = address(&self.replica.roster(), node);
        let dialer = self.deps.late.dialer();
        let dialer = dialer.map_err(|problem| unsent(&problem.detail))?;
        let mut last = None;
        for _ in 0..2 {
            let connection = dialer.dial(&address).await;
            let connection = connection.map_err(|error| unsent(&error))?;
            match connection.open().await {
                Ok(io) => return Ok((io, connection)),
                Err(error) => last = Some(error),
            }
        }
        Err(last.map_or_else(|| unsent(&"no stream"), |error| unsent(&error)))
    }

    /// Opens a stream and keeps account of whether the node could be reached.
    pub async fn stream(&self, node: &NodeRecord, until: Instant) -> Result<BoxIo, CallError> {
        let opened = self.connect(node, until).await;
        let (io, _) = opened.inspect_err(|_| self.failed(node.id))?;
        Ok(io)
    }

    /// Whoever calls this keeps account of a failure, which counts only once for each request.
    async fn connect(
        &self,
        node: &NodeRecord,
        until: Instant,
    ) -> Result<(BoxIo, Arc<dyn Connection>), CallError> {
        let opened = timeout_at(until, self.open(node)).await;
        let (io, connection) =
            opened.unwrap_or_else(|_| Err(CallError::Unsent("no connection in time".into())))?;
        self.answered(node.id, connection.path());
        Ok((io, connection))
    }

    /// Adds this node's proof, for the caller on one of its own channels if there is one.
    pub fn sign<B>(
        &self,
        request: &mut Request<B>,
        target: RequestTarget,
        body: BodyDigest,
        on_behalf: Option<ChannelPrincipal>,
    ) -> Result<(), Problem> {
        let roster = self.replica.roster();
        let signer = RequestSigner::node(roster.fleet_id(), self.deps.node.signer.clone());
        let scope = ProofScope {
            on_behalf,
            roster_head: Some(roster.head().2),
            ..ProofScope::new(target, body)
        };
        let signed = signer.sign(request, scope);
        signed.map_err(|error| internal(error.to_string()))
    }

    /// Sends a request that is signed already.
    pub async fn exchange(
        &self,
        node: &NodeRecord,
        request: Request<Full<Bytes>>,
        until: Instant,
    ) -> Result<Response<Incoming>, CallError> {
        let io = self.stream(node, until).await?;
        self.noted(node.id, reply_to(request, io, until).await)
    }

    pub async fn read(
        &self,
        node: &NodeRecord,
        reply: Response<Incoming>,
        until: Instant,
    ) -> Result<(u16, Bytes), CallError> {
        self.noted(node.id, read(reply, until).await)
    }

    /// Keeps account of whether a node has answered.
    fn noted<T>(&self, node: NodeId, reply: Result<T, CallError>) -> Result<T, CallError> {
        match &reply {
            Ok(_) => self.record(node, |seen, _| seen.is_silent = false),
            Err(CallError::Unsent(_) | CallError::Unanswered(_)) => self.failed(node),
            Err(CallError::Refused(_)) => {}
        }
        reply
    }

    /// Calls an operation as this node itself.
    ///
    /// The request goes out once more if the node dials this one while it waits: a node that was
    /// restarted has never seen it, and the old connection would be silent until the time is up. So
    /// nothing may come of a request that arrives twice but what comes of the first.
    pub async fn call<P, Q, B, R>(
        &self,
        node: &NodeRecord,
        op: &Op<P, Q, B, R>,
        path: &P,
        body: &B,
        within: Duration,
    ) -> Result<R, CallError>
    where
        P: PathParams,
        B: Payload + Serialize,
        R: Payload + DeserializeOwned,
    {
        self.call_until(node, op, path, body, within, |_| true)
            .await
    }

    /// The same for an operation that may also answer that the other one of two requests is still
    /// under way. Such an answer counts only if there is no other.
    pub async fn call_until<P, Q, B, R>(
        &self,
        node: &NodeRecord,
        op: &Op<P, Q, B, R>,
        path: &P,
        body: &B,
        within: Duration,
        is_final: impl Fn(&R) -> bool,
    ) -> Result<R, CallError>
    where
        P: PathParams,
        B: Payload + Serialize,
        R: Payload + DeserializeOwned,
    {
        let until = Instant::now() + within;
        let refused = |problem: Problem| CallError::Refused(Box::new(problem));
        let body = match B::KIND {
            PayloadKind::Empty => Bytes::new(),
            _ => serde_json::to_vec(body)
                .map_err(|error| refused(internal(error.to_string())))?
                .into(),
        };
        // Each has a proof of its own, since a node takes none twice.
        let ask = async |mut io| loop {
            let mut request =
                request(op.spec.method, &op.path(path), body.clone()).map_err(refused)?;
            // An authority has signed the request itself, and needs nobody to vouch for it.
            if op.spec.auth != AuthKind::Authority {
                let target = RequestTarget::Node(node.id);
                self.sign(&mut request, target, BodyDigest::of(&body), None)
                    .map_err(refused)?;
            }
            let (status, body) = read(reply_to(request, io, until).await?, until).await?;
            // The clock of a node that was just restarted may be ahead of this one. It has not even
            // looked at the request.
            let is_early = status == 401 && refusal(status, &body).code == ProblemCode::ProofStale;
            if !is_early || Instant::now() + TOO_EARLY >= until {
                return Ok((status, body));
            }
            sleep(TOO_EARLY).await;
            io = self.connect(node, until).await?.0;
        };
        let answer = async {
            let (io, connection) = self.connect(node, until).await?;
            let mut first = pin!(ask(io));
            tokio::select! {
                reply = &mut first => reply,
                () = connection.replaced() => {
                    let again = async { ask(self.connect(node, until).await?.0).await };
                    either(first, pin!(again), |(status, body)| {
                        parse(*status, body).map_or(true, |reply| is_final(&reply))
                    })
                    .await
                }
            }
        };
        let (status, body) = self.noted(node.id, answer.await)?;
        parse(status, &body)
    }
}

async fn reply_to(
    request: Request<Full<Bytes>>,
    io: BoxIo,
    until: Instant,
) -> Result<Response<Incoming>, CallError> {
    match timeout_at(until, send(io, request)).await {
        Ok(Ok(reply)) => Ok(reply),
        Ok(Err(error)) => Err(CallError::Unanswered(error.to_string())),
        Err(_) => Err(CallError::Unanswered("no answer in time".into())),
    }
}

async fn read(reply: Response<Incoming>, until: Instant) -> Result<(u16, Bytes), CallError> {
    let status = reply.status().as_u16();
    let body = Limited::new(reply.into_body(), MAX_REPLY).collect();
    match timeout_at(until, body).await {
        Ok(Ok(body)) => Ok((status, body.to_bytes())),
        Ok(Err(error)) => Err(CallError::Unanswered(error.to_string())),
        Err(_) => Err(CallError::Unanswered(
            "the answer did not end in time".into(),
        )),
    }
}

/// The answer to whichever of two equal requests gets one, or what became of the first.
async fn either<T>(
    first: impl Future<Output = Result<T, CallError>> + Unpin,
    again: impl Future<Output = Result<T, CallError>> + Unpin,
    is_final: impl Fn(&T) -> bool,
) -> Result<T, CallError> {
    let is_answer = |reply: &Result<T, CallError>| match reply {
        Ok(reply) => is_final(reply),
        Err(CallError::Refused(_)) => true,
        Err(CallError::Unsent(_) | CallError::Unanswered(_)) => false,
    };
    let (first, again) = match select(first, again).await {
        Either::Left((reply, _)) | Either::Right((reply, _)) if is_answer(&reply) => return reply,
        Either::Left((first, again)) => (first, again.await),
        Either::Right((again, first)) => (first.await, again),
    };
    match first {
        // The other one may have had its effect.
        Err(CallError::Unsent(_)) => again,
        _ if is_answer(&again) => again,
        first => first,
    }
}

pub fn parse<R: DeserializeOwned>(status: u16, body: &[u8]) -> Result<R, CallError> {
    if !(200..300).contains(&status) {
        return Err(CallError::Refused(Box::new(refusal(status, body))));
    }
    let body = if body.is_empty() { b"null" } else { body };
    serde_json::from_slice(body)
        .map_err(|error| CallError::Unanswered(format!("an answer that is not valid: {error}")))
}

/// What another node said went wrong. Its text is shown, but it cannot pick any status it likes.
pub fn refusal(status: u16, body: &[u8]) -> Problem {
    match serde_json::from_slice::<Problem>(body) {
        Ok(problem) => Problem {
            status: problem.code.status(),
            ..problem
        },
        Err(_) => {
            let detail = format!("the node answered with status {status}");
            Problem::new(ProblemCode::Internal, detail)
        }
    }
}

pub fn request(
    method: berth_api::Method,
    path_and_query: &str,
    body: Bytes,
) -> Result<Request<Full<Bytes>>, Problem> {
    let mut request = Request::new(Full::new(body.clone()));
    let invalid = |error: &dyn std::fmt::Display| internal(format!("cannot ask a node: {error}"));
    *request.method_mut() = method.key().parse().map_err(|error| invalid(&error))?;
    *request.uri_mut() = path_and_query.parse().map_err(|error| invalid(&error))?;
    let headers = request.headers_mut();
    headers.insert(HOST, HeaderValue::from_static("berth"));
    if !body.is_empty() {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    Ok(request)
}

/// Passes on a proof that somebody else signed.
pub fn attach(
    request: &mut Request<Full<Bytes>>,
    proof: &Signed<RequestProof>,
) -> Result<(), Problem> {
    let value = HeaderValue::from_str(&proof.to_token());
    let value = value.map_err(|error| internal(error.to_string()))?;
    let name = HeaderName::from_static(PROOF_HEADER);
    request.headers_mut().insert(name, value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio::task::yield_now;

    use super::*;

    #[tokio::test]
    async fn of_two_equal_requests_the_one_with_an_answer_counts() {
        const UNDER_WAY: Result<u8, &str> = Ok(0);
        const LOST: Result<u8, &str> = Err("lost");
        const UNSENT: Result<u8, &str> = Err("unsent");
        for (first, again, expected) in [
            (LOST, Ok(1), Ok(1)),
            (Ok(1), LOST, Ok(1)),
            (UNDER_WAY, Ok(1), Ok(1)),
            (Ok(1), UNDER_WAY, Ok(1)),
            (LOST, UNDER_WAY, LOST),
            (UNSENT, Ok(1), Ok(1)),
            // One that got to the node may have had its effect.
            (LOST, UNSENT, LOST),
            (UNSENT, LOST, LOST),
        ] {
            for turns in [(0, 3), (3, 0)] {
                let after = async |turns, reply: Result<u8, &str>| {
                    for _ in 0..turns {
                        yield_now().await;
                    }
                    reply.map_err(|why| match why {
                        "unsent" => CallError::Unsent(why.into()),
                        _ => CallError::Unanswered(why.into()),
                    })
                };
                let first = pin!(after(turns.0, first));
                let again = pin!(after(turns.1, again));
                let reply = either(first, again, |reply| Ok(*reply) != UNDER_WAY).await;
                assert_eq!(
                    reply.map_err(|lost| lost.to_string()),
                    expected.map_err(str::to_owned)
                );
            }
        }
    }
}
