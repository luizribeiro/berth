//! Requests that involve another node: those it has to answer, those it helps to answer, and those
//! that it sends itself.

use std::time::Duration;

use berth_api::{
    AdvertReply, AskProject, CommitRequest, LeaseReply, LeaseRequest, LocateReply, LocateRequest,
    NoBody, NoPath, NoQuery, OutcomeRequest, PayloadKind, Problem, ProblemCode, ProjectContents,
    ReleaseRequest, RosterPage, RosterSync, SettleRequest, UnleaseRequest, UnreachableNode,
    Verdict, VmCreated, ops,
};
use berth_auth::{COVERED_HEADERS, DenyCode, Permit, RequestTarget, Signed, Target};
use berth_fleet_core::{
    CommitReply, OutcomeReply, QuoteReply, QuoteRequest, ReserveReply, ReserveRequest, VmRecord,
};
use berth_service::{FanoutCaller, ForwardReply, ForwardRequest};
use berth_transport::{BoxIo, accept_upgrade};
use berth_types::NodeId;
use http::{
    HeaderName, HeaderValue, Request, Response, StatusCode,
    header::{CONTENT_TYPE, ETAG, RETRY_AFTER},
};
use http_body_util::BodyExt;
use serde::de::DeserializeOwned;

use super::{
    call::{Also, Call},
    reply::{Reply, full},
    routes::{Routes, invalid},
};

pub fn add(routes: &mut Routes) {
    routes.add(&ops::NODERPC_QUOTE, quote);
    routes.add(&ops::NODERPC_RESERVE, reserve);
    routes.add(&ops::NODERPC_COMMIT, commit);
    routes.add(&ops::NODERPC_RELEASE, release);
    routes.add(&ops::NODERPC_OUTCOME, outcome);
    routes.add(&ops::NODERPC_ADVERT, advert);
    routes.add(&ops::NODERPC_CREATED, created);
    routes.add(&ops::NODERPC_ROSTER, roster);
    routes.add(&ops::NODERPC_LOCATE, locate);
    routes.add(&ops::NODERPC_PROJECT, project);
    routes.add(&ops::NODERPC_LEASE, lease);
    routes.add(&ops::NODERPC_SETTLE, settle);
    routes.add(&ops::NODERPC_UNLEASE, unlease);
}

/// How often a stream that stays open is checked, besides at every change of the policy.
pub const RECHECK: Duration = Duration::from_secs(5);

/// The headers of another node's reply that mean something here.
const REPLY_HEADERS: [HeaderName; 3] = [CONTENT_TYPE, ETAG, RETRY_AFTER];

type Accepted = (
    Reply,
    std::pin::Pin<Box<dyn Future<Output = hyper::Result<BoxIo>> + Send>>,
);

impl Call {
    /// Agrees to turn the connection into a stream. The future waits until the reply is sent.
    pub fn accept_stream(&self) -> Result<Accepted, Problem> {
        let mut request = Request::from_parts(self.parts.clone(), ());
        let (reply, io) = accept_upgrade(&mut request).map_err(invalid)?;
        let reply = reply.map(|body| body.map_err(|never| match never {}).boxed_unsync());
        Ok((reply, Box::pin(io)))
    }

    /// Those that a proof covers, and nothing else reaches another node.
    pub fn covered_headers(&self) -> Result<Vec<(String, String)>, Problem> {
        let headers = self.parts.headers.iter();
        let covered = headers.filter(|(name, _)| COVERED_HEADERS.contains(&name.as_str()));
        covered
            .map(|(name, value)| {
                let value = value.to_str().map_err(invalid)?;
                Ok((name.to_string(), value.to_owned()))
            })
            .collect()
    }

    fn path_and_query(&self) -> &str {
        let path = self.parts.uri.path_and_query();
        path.map_or("/", |path| path.as_str())
    }

    /// Resolves once the caller must not have an open stream any more.
    pub async fn caller_is_gone(&self) {
        let Ok(fleet) = self.deps().late.fleet() else {
            return;
        };
        let mut changes = fleet.roster_changes();
        loop {
            tokio::select! {
                Ok(()) = changes.changed() => {}
                () = tokio::time::sleep(RECHECK) => {}
            }
            if !self.is_live().await {
                return;
            }
        }
    }

    /// Has another node answer. That node decides, so it also writes the audit record.
    ///
    /// Whoever has a key signs again for that node. A caller on one of this node's own channels has
    /// none, so this node signs for it, once: what came from another node goes no further.
    pub async fn pass_on(self, node: NodeId) -> Result<Reply, Problem> {
        let Some(caller) = &self.caller else {
            return Err(misdirected(node));
        };
        if caller.proof.is_some() {
            return Err(misdirected(node));
        }
        let Some(on_behalf) = caller.channel() else {
            let code = DenyCode::NoRole;
            let target = self.spec.target.to_string();
            self.audit(target, Verdict::Deny { code }).await?;
            let detail = "a service may only use its own node";
            return Err(Problem::new(ProblemCode::Forbidden, detail));
        };
        let accepted = match self.spec.reply {
            PayloadKind::Upgrade => Some(self.accept_stream()?),
            _ => None,
        };
        let request = ForwardRequest {
            node,
            method: self.spec.method,
            path_and_query: self.path_and_query().to_owned(),
            headers: self.covered_headers()?,
            body: self.body.clone(),
            on_behalf,
        };
        let forwarded = self.deps().late.fleet()?.forward(request).await?;
        let (remote, (reply, local)) = match (forwarded, accepted) {
            (ForwardReply::Upgraded(remote), Some(accepted)) => (remote, accepted),
            (
                ForwardReply::Response {
                    status,
                    headers,
                    body,
                },
                _,
            ) => return passed_back(status, &headers, body),
            (ForwardReply::Upgraded(_), None) => {
                let detail = "the other node opened a stream that nobody asked for";
                return Err(Problem::new(ProblemCode::Internal, detail));
            }
        };
        tokio::spawn(async move {
            let Ok(mut local) = local.await else {
                return;
            };
            let mut remote = remote;
            // The other node checks what it knows. Only this one knows whether its own channel is
            // still the same caller's.
            tokio::select! {
                _ = tokio::io::copy_bidirectional(&mut local, &mut remote) => {}
                () = self.caller_is_gone() => {}
            }
        });
        Ok(reply)
    }

    /// Adds what the other nodes say to a list. A node counts only for what `is_from` says is its
    /// own, so none can speak for another.
    pub async fn ask_others<T: DeserializeOwned>(
        &self,
        local: bool,
        items: &mut Vec<T>,
        is_from: impl Fn(&T, NodeId) -> bool,
    ) -> Result<Vec<UnreachableNode>, Problem> {
        let caller = self.caller()?;
        if local || caller.local_only || self.asks_no_others()? {
            return Ok(Vec::new());
        }
        let fleet = self.deps().late.fleet()?;
        let on_behalf = match (&caller.proof, &caller.allows) {
            (Some(proof), Some(RequestTarget::Fanout { .. })) => FanoutCaller::Proof {
                proof: proof.clone(),
                headers: self.covered_headers()?,
            },
            (Some(_), _) => {
                let detail = "the proof is for one node, so ask with local=true or sign for all";
                return Err(invalid(detail));
            }
            (None, _) => match caller.channel() {
                Some(channel) => FanoutCaller::Channel(channel),
                None => {
                    let nodes = fleet.node_facts();
                    let others = nodes.values().filter(|node| node.id != self.me());
                    let silent = others.map(|node| UnreachableNode {
                        id: node.id,
                        name: node.name.clone(),
                        reason: "a service may only use its own node".to_owned(),
                    });
                    return Ok(silent.collect());
                }
            },
        };
        let replies = fleet.fanout(self.path_and_query(), on_behalf).await?;
        let reach = self.guest_reach()?;
        let mut unreachable = Vec::new();
        for reply in replies {
            let list = reply.reply.and_then(|list| {
                let list: berth_api::List<T> = serde_json::from_value(list).map_err(|error| {
                    let detail = format!("its answer cannot be read: {error}");
                    Problem::new(ProblemCode::Internal, detail)
                })?;
                Ok(list)
            });
            match list {
                Ok(list) => {
                    let own = list.items.into_iter();
                    items.extend(own.filter(|item| is_from(item, reply.node)));
                }
                Err(_) if (reach.as_ref()).is_some_and(|nodes| !nodes.contains(&reply.node)) => {}
                Err(problem) => unreachable.push(UnreachableNode {
                    id: reply.node,
                    name: reply.name,
                    reason: problem.detail,
                }),
            }
        }
        Ok(unreachable)
    }

    async fn permit_node(&self) -> Result<Permit, Problem> {
        let nodes = self.deps().late.fleet()?.node_facts();
        let target = Target::node(self.me(), &nodes);
        self.permit(&target, Also::NOTHING).await
    }
}

/// The caller signs again for the right node, which it can only do if it learns which that is.
fn misdirected(node: NodeId) -> Problem {
    let detail = format!("the node {node} has to answer this");
    Problem::new(ProblemCode::Misdirected, detail).with_hint(node.to_string())
}

fn passed_back(
    status: u16,
    headers: &[(String, String)],
    body: bytes::Bytes,
) -> Result<Reply, Problem> {
    let status = StatusCode::from_u16(status).map_err(|_| {
        let detail = "the other node answered with something that is not HTTP";
        Problem::new(ProblemCode::Internal, detail)
    })?;
    let mut reply = Response::new(full(body));
    *reply.status_mut() = status;
    for name in REPLY_HEADERS {
        let same = |(other, _): &&(String, String)| name.as_str().eq_ignore_ascii_case(other);
        let value = headers.iter().find(same);
        let value = value.and_then(|(_, value)| HeaderValue::from_str(value).ok());
        if let Some(value) = value {
            reply.headers_mut().insert(name, value);
        }
    }
    Ok(reply)
}

async fn quote(
    call: Call,
    _: NoPath,
    _: NoQuery,
    request: QuoteRequest,
) -> Result<QuoteReply, Problem> {
    let permit = call.permit_node().await?;
    let fleet = call.deps().late.fleet()?;
    fleet.answer_quote(&permit, request).await
}

async fn reserve(
    call: Call,
    _: NoPath,
    _: NoQuery,
    request: ReserveRequest,
) -> Result<ReserveReply, Problem> {
    let permit = call.permit_node().await?;
    let fleet = call.deps().late.fleet()?;
    fleet.answer_reserve(&permit, request).await
}

async fn commit(
    call: Call,
    _: NoPath,
    _: NoQuery,
    request: CommitRequest,
) -> Result<CommitReply, Problem> {
    call.permit_node().await?;
    let admission = call.deps().late.admission()?;
    admission.commit(request.reservation).await
}

async fn release(
    call: Call,
    _: NoPath,
    _: NoQuery,
    request: ReleaseRequest,
) -> Result<NoBody, Problem> {
    call.permit_node().await?;
    let admission = call.deps().late.admission()?;
    admission.release(request.reservation, request.vm).await?;
    Ok(NoBody)
}

async fn outcome(
    call: Call,
    _: NoPath,
    _: NoQuery,
    request: OutcomeRequest,
) -> Result<OutcomeReply, Problem> {
    call.permit_node().await?;
    call.deps().late.admission()?.outcome(request.vm).await
}

async fn advert(call: Call, _: NoPath, _: NoQuery, _: NoBody) -> Result<AdvertReply, Problem> {
    call.permit_node().await?;
    let advert = call.deps().late.admission()?.advert().await?;
    Ok(AdvertReply { advert })
}

async fn created(
    call: Call,
    _: NoPath,
    _: NoQuery,
    request: ReserveRequest,
) -> Result<VmCreated, Problem> {
    let permit = call.permit_node().await?;
    let fleet = call.deps().late.fleet()?;
    fleet.answer_created(&permit, request).await
}

async fn roster(
    call: Call,
    _: NoPath,
    _: NoQuery,
    sync: RosterSync,
) -> Result<RosterPage, Problem> {
    let permit = call.permit_node().await?;
    let fleet = call.deps().late.fleet()?;
    fleet.answer_roster(&permit, sync).await
}

async fn locate(
    call: Call,
    _: NoPath,
    _: NoQuery,
    request: LocateRequest,
) -> Result<LocateReply, Problem> {
    let permit = call.permit_node().await?;
    call.deps().late.vms()?.held(&permit, request).await
}

async fn project(
    call: Call,
    _: NoPath,
    _: NoQuery,
    ask: AskProject,
) -> Result<ProjectContents, Problem> {
    let permit = call.permit_node().await?;
    let access = call.deps().late.access()?;
    access.answer_project(&permit, ask).await
}

async fn lease(
    call: Call,
    _: NoPath,
    _: NoQuery,
    request: LeaseRequest,
) -> Result<LeaseReply, Problem> {
    let permit = call.permit_lease(request.grant.as_ref()).await?;
    let workload = call.deps().late.workload()?;
    workload.grant_lease(&permit, request).await
}

/// What a record says about its grant is only for the audit log. The service checks who signed it.
fn grant_in(record: &Signed<VmRecord>) -> Option<Target> {
    let record = record.peek_unverified().ok()?;
    let grant = record.chain.links().last()?.grant.clone()?;
    Some(Target::grant(grant.name, record.project.name))
}

async fn settle(
    call: Call,
    _: NoPath,
    _: NoQuery,
    request: SettleRequest,
) -> Result<NoBody, Problem> {
    let grant = grant_in(&request.record).unwrap_or_else(|| Target::missing_grant(None));
    let permit = call.permit(&grant, Also::NOTHING).await?;
    let workload = call.deps().late.workload()?;
    workload.settle_lease(&permit, request).await?;
    Ok(NoBody)
}

async fn unlease(
    call: Call,
    _: NoPath,
    _: NoQuery,
    request: UnleaseRequest,
) -> Result<NoBody, Problem> {
    let grant = Target::missing_grant(None);
    let note = request.child.to_string();
    let permit = call.permit_noting(&grant, &note).await?;
    let workload = call.deps().late.workload()?;
    workload.end_lease(&permit, request).await?;
    Ok(NoBody)
}
