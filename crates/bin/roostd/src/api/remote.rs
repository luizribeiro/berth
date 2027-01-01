//! Requests that involve another node: those it has to answer, those it helps to answer, and those
//! that it sends itself.

use std::{sync::Arc, time::Duration};

use http::{
    HeaderName, HeaderValue, Request, Response, StatusCode,
    header::{CONTENT_TYPE, ETAG, RETRY_AFTER},
};
use http_body_util::BodyExt;
use roost_api::{
    AdvertReply, LeaseReply, LeaseRequest, NoBody, NoPath, NoQuery, PayloadKind, Problem,
    ProblemCode, SettleRequest, UnleaseRequest, UnreachableNode, Verdict, ops,
};
use roost_auth::{COVERED_HEADERS, DenyCode, Permit, RequestTarget, Signed, Target};
use roost_fleet_core::VmRecord;
use roost_service::{Admission, FanoutCaller, ForwardReply, ForwardRequest};
use roost_transport::{BoxIo, accept_upgrade};
use roost_types::NodeId;
use serde::de::DeserializeOwned;
use tokio::io::AsyncWriteExt;

use super::{
    call::Call,
    reply::{Reply, full},
    routes::{Routes, invalid},
};

pub fn add(routes: &mut Routes) {
    macro_rules! node {
        ($op:ident, $service:ident.$method:ident) => {
            routes.add(
                &ops::$op,
                |call, _: NoPath, _: NoQuery, request| async move {
                    let permit = call.permit_node().await?;
                    call.deps().late.$service()?.$method(&permit, request).await
                },
            );
        };
    }
    node!(NODERPC_QUOTE, fleet.answer_quote);
    node!(NODERPC_RESERVE, fleet.answer_reserve);
    node!(NODERPC_CREATED, fleet.answer_created);
    node!(NODERPC_ROSTER, fleet.answer_roster);
    node!(NODERPC_LOCATE, vms.held);
    node!(NODERPC_PROJECT, access.answer_project);

    routes.add(&ops::NODERPC_COMMIT, |call, _, _, request| async move {
        let admission = call.permitted_admission().await?;
        admission.commit(request.reservation).await
    });
    routes.add(&ops::NODERPC_RELEASE, |call, _, _, request| async move {
        let admission = call.permitted_admission().await?;
        admission.release(request.reservation, request.vm).await?;
        Ok(NoBody)
    });
    routes.add(&ops::NODERPC_OUTCOME, |call, _, _, request| async move {
        call.permitted_admission().await?.outcome(request.vm).await
    });
    routes.add(&ops::NODERPC_ADVERT, |call, _, _, _| async move {
        let advert = call.permitted_admission().await?.advert().await?;
        Ok(AdvertReply { advert })
    });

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
            let Ok(local) = local.await else {
                return;
            };
            // The other node checks what it knows. Only this one knows whether its own channel is
            // still the same caller's.
            tokio::select! {
                () = relay(local, remote) => {}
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
                let list: roost_api::List<T> = serde_json::from_value(list).map_err(|error| {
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

    async fn permitted_admission(&self) -> Result<Arc<dyn Admission>, Problem> {
        self.permit_node().await?;
        self.deps().late.admission()
    }

    async fn permit_node(&self) -> Result<Permit, Problem> {
        let nodes = self.deps().late.fleet()?.node_facts();
        let target = Target::node(self.me(), &nodes);
        self.permit(&target).await
    }
}

/// The caller signs again for the right node, which it can only do if it learns which that is.
fn misdirected(node: NodeId) -> Problem {
    let detail = format!("the node {node} has to answer this");
    Problem::new(ProblemCode::Misdirected, detail).with_hint(node.to_string())
}

/// A node whose guest is finished reads no more, and what it said last may still be on its way. A
/// caller that takes nothing more ends both directions, because a command that reads nothing would
/// never notice.
async fn relay(local: BoxIo, remote: BoxIo) {
    let (mut from_local, mut to_local) = tokio::io::split(local);
    let (mut from_remote, mut to_remote) = tokio::io::split(remote);
    let there = async {
        let _ = tokio::io::copy(&mut from_local, &mut to_remote).await;
        let _ = to_remote.shutdown().await;
        Ok(())
    };
    let back = async {
        tokio::io::copy(&mut from_remote, &mut to_local).await?;
        to_local.shutdown().await
    };
    let _ = tokio::try_join!(there, back);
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
    let problem = match status.is_success() {
        true => None,
        false => serde_json::from_slice::<Problem>(&body).ok(),
    };
    let mut reply = Response::new(full(body));
    *reply.status_mut() = status;
    // The status alone does not say whether it was a refusal.
    if let Some(problem) = problem {
        reply.extensions_mut().insert(problem.code);
    }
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
    let permit = call.permit(&grant).await?;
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
