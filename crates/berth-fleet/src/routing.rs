//! Requests that another node has to answer.

use std::{io, time::Duration};

use berth_api::{
    AskProject, IMAGE_FACTS_HEADER, LocateRequest, Method, NoPath, Problem, ProblemCode,
    ProjectContents,
    ops::{NODERPC_LOCATE, NODERPC_PROJECT},
};
use berth_auth::{BodyDigest, RequestTarget, Signed};
use berth_fleet_core::{ImageFacts, NodeRecord, VmRecord, claimed_twice};
use berth_service::{FanoutCaller, FanoutReply, ForwardReply, ForwardRequest, ImageContent};
use berth_transport::{UpgradeReply, request_upgrade};
use berth_types::{Name, NodeId, Sha256, VmRef};
use bytes::Bytes;
use futures_util::{TryStreamExt as _, future::join_all};
use http::{HeaderMap, HeaderName, HeaderValue, Request, header::UPGRADE};
use http_body_util::{BodyDataStream, Full};
use tokio::time::{Instant, timeout_at};
use tokio_util::io::StreamReader;

use crate::{
    FleetNode,
    errors::internal,
    peers::{CallError, attach, parse, refusal, request},
};

const LOCATE: Duration = Duration::from_secs(3);
/// Long enough for a list, and short enough that one slow node does not spoil it.
const FANOUT: Duration = Duration::from_secs(5);
/// Some requests wait for an operation. A caller that hangs up ends them earlier.
const FORWARD: Duration = Duration::from_secs(10 * 60);
/// Until a stream opens. The stream itself has no limit.
const UPGRADED: Duration = Duration::from_secs(30);
const IMAGE: Duration = Duration::from_secs(10);

/// What the caller of a forwarded request gets to see of the reply's headers.
const PASSED_ON: &[&str] = &["content-type", "etag", "location", "retry-after"];

fn with_headers(
    request: &mut Request<Full<Bytes>>,
    headers: &[(String, String)],
) -> Result<(), Problem> {
    for (name, value) in headers {
        let name = HeaderName::try_from(name.as_str());
        let value = HeaderValue::try_from(value.as_str());
        let (Ok(name), Ok(value)) = (name, value) else {
            return Err(internal("a header that was read cannot be sent"));
        };
        request.headers_mut().insert(name, value);
    }
    Ok(())
}

fn passed_on(headers: &HeaderMap) -> Vec<(String, String)> {
    let text = |name: &&str| {
        let value = headers.get(*name)?.to_str().ok()?;
        Some(((*name).to_owned(), value.to_owned()))
    };
    PASSED_ON.iter().filter_map(text).collect()
}

/// Whether the record answers the question. A node could send something else.
fn answers(record: &VmRecord, vm: &VmRef, project: &Name) -> bool {
    match vm {
        VmRef::Id(id) => record.vm == *id,
        VmRef::Name(name) => (&record.name, &record.project) == (name, project),
    }
}

impl FleetNode {
    async fn own_records(&self) -> Result<Vec<Signed<VmRecord>>, Problem> {
        self.deps.late.vms()?.records().await
    }

    /// The records that another node signed about VMs on it.
    pub(crate) async fn ask_where(
        &self,
        node: &NodeRecord,
        vm: &VmRef,
        project: &Name,
    ) -> Result<Vec<Signed<VmRecord>>, CallError> {
        let ask = LocateRequest {
            vm: vm.clone(),
            project: project.clone(),
        };
        let reply = (self.peers).call(node, &NODERPC_LOCATE, &NoPath {}, &ask, LOCATE);
        Ok(reply.await?.records)
    }

    pub(crate) fn check_record(
        &self,
        node: &NodeRecord,
        signed: &Signed<VmRecord>,
    ) -> Result<VmRecord, Problem> {
        let record = signed.verify(&node.sign_key)?.into_inner();
        if record.node != node.id || record.fleet != self.replica.roster().fleet_id() {
            let detail = "the node sent a record that is not its own";
            return Err(Problem::new(ProblemCode::Forbidden, detail));
        }
        Ok(record)
    }

    pub(crate) async fn find_vm(
        &self,
        vm: &VmRef,
        project: &Name,
    ) -> Result<Signed<VmRecord>, Problem> {
        let me = self.deps.node.id;
        let others = self.peers.others();
        let asked = others.iter().map(async |node| {
            let reply = self.ask_where(node, vm, project).await;
            (node, reply)
        });
        let (own, others) = tokio::join!(self.own_records(), join_all(asked));
        let mut found = Vec::new();
        let mut silent = Vec::new();
        let mut take =
            |node: &NodeRecord, signed: Signed<VmRecord>| match self.check_record(node, &signed) {
                Ok(record) if answers(&record, vm, project) => found.push((record, signed)),
                Ok(_) => {}
                Err(problem) => {
                    let detail = problem.detail;
                    tracing::warn!(node = %node.name, %detail, "ignored a record of a VM");
                }
            };
        if let Some(node) = self.replica.roster().node(&me) {
            let asked_for = |signed: &Signed<VmRecord>| {
                (signed.peek_unverified()).is_ok_and(|record| answers(&record, vm, project))
            };
            (own?.into_iter().filter(asked_for)).for_each(|signed| take(node, signed));
        }
        for (node, reply) in others {
            match reply {
                Ok(records) => records.into_iter().for_each(|signed| take(node, signed)),
                Err(error) => silent.push(format!("{} ({error})", node.name)),
            }
        }
        let records: Vec<_> = found.iter().map(|(record, _)| record.clone()).collect();
        if let Some((one, other)) = claimed_twice(&records) {
            let detail = format!("the nodes {} and {} both have {vm}", one.node, other.node);
            return Err(Problem::new(ProblemCode::ClaimedTwice, detail));
        }
        match found.into_iter().next() {
            Some((_, signed)) => Ok(signed),
            None if silent.is_empty() => Err(Problem::new(
                ProblemCode::NotFound,
                format!("there is no VM {vm}"),
            )),
            None => {
                let detail = format!(
                    "no node that answered has the VM {vm}; no answer from {}",
                    silent.join(", ")
                );
                Err(Problem::new(ProblemCode::Unreachable, detail))
            }
        }
    }

    pub(crate) async fn pass_on(&self, forward: ForwardRequest) -> Result<ForwardReply, Problem> {
        let node = self.peers.node(&forward.node)?;
        let until = Instant::now() + FORWARD;
        let digest = BodyDigest::of(&forward.body);
        let mut request = request(forward.method, &forward.path_and_query, forward.body)?;
        with_headers(&mut request, &forward.headers)?;
        let target = RequestTarget::Node(node.id);
        self.peers
            .sign(&mut request, target, digest, Some(forward.on_behalf))?;
        // A read has no effect that could be lost.
        let failed = |error: CallError| match error {
            CallError::Unanswered(why) if forward.method != Method::Get => {
                let detail = format!("{} did not answer: {why}", node.name);
                Problem::new(ProblemCode::OutcomeUnknown, detail)
            }
            error => {
                let problem = error.into_problem(ProblemCode::HostUnreachable);
                let detail = format!("{}: {}", node.name, problem.detail);
                Problem { detail, ..problem }
            }
        };
        let reply = if request.headers().contains_key(UPGRADE) {
            let opened_by = until.min(Instant::now() + UPGRADED);
            let io = self.peers.stream(&node, opened_by).await.map_err(failed)?;
            let reply = match timeout_at(opened_by, request_upgrade(io, request)).await {
                Ok(reply) => reply.map_err(|error| error.to_string()),
                Err(_) => Err("no answer in time".to_owned()),
            };
            match reply.map_err(|why| failed(CallError::Unanswered(why)))? {
                UpgradeReply::Accepted(io) => return Ok(ForwardReply::Upgraded(io)),
                UpgradeReply::Refused(reply) => reply,
            }
        } else {
            let reply = self.peers.exchange(&node, request, until).await;
            reply.map_err(failed)?
        };
        let headers = passed_on(reply.headers());
        let (status, body) = (self.peers.read(&node, reply, until).await).map_err(failed)?;
        Ok(ForwardReply::Response {
            status,
            headers,
            body,
        })
    }

    pub(crate) async fn ask_all(
        &self,
        path_and_query: &str,
        caller: &FanoutCaller,
    ) -> Result<Vec<FanoutReply>, Problem> {
        let nodes = self.peers.others();
        let asked = nodes.iter().map(async |node| FanoutReply {
            node: node.id,
            name: node.name.clone(),
            reply: self.ask_one(node, path_and_query, caller).await,
        });
        Ok(join_all(asked).await)
    }

    async fn ask_one(
        &self,
        node: &NodeRecord,
        path_and_query: &str,
        caller: &FanoutCaller,
    ) -> Result<serde_json::Value, Problem> {
        let until = Instant::now() + FANOUT;
        let mut request = request(Method::Get, path_and_query, Bytes::new())?;
        match caller {
            FanoutCaller::Proof { proof, headers } => {
                with_headers(&mut request, headers)?;
                attach(&mut request, proof)?;
            }
            FanoutCaller::Channel(caller) => {
                // Says that this node collects the answers, so the other one asks nobody.
                let target = RequestTarget::Fanout {
                    via: self.deps.node.id,
                };
                let body = BodyDigest::Empty;
                (self.peers).sign(&mut request, target, body, Some(caller.clone()))?;
            }
        }
        let answer = async {
            let reply = self.peers.exchange(node, request, until).await?;
            let (status, body) = self.peers.read(node, reply, until).await?;
            parse(status, &body)
        };
        (answer.await).map_err(|error| error.into_problem(ProblemCode::Unreachable))
    }

    pub(crate) async fn look_into(
        &self,
        ask: AskProject,
    ) -> Result<Vec<FanoutReply<ProjectContents>>, Problem> {
        let nodes = self.peers.others();
        let asked = nodes.iter().map(async |node| {
            let reply = (self.peers).call(node, &NODERPC_PROJECT, &NoPath {}, &ask, FANOUT);
            FanoutReply {
                node: node.id,
                name: node.name.clone(),
                reply: (reply.await).map_err(|error| error.into_problem(ProblemCode::Unreachable)),
            }
        });
        Ok(join_all(asked).await)
    }

    pub(crate) async fn fetch_image(
        &self,
        node: NodeId,
        digest: &Sha256,
        name: Option<&Name>,
    ) -> Result<ImageContent, Problem> {
        let node = self.peers.node(&node)?;
        let until = Instant::now() + IMAGE;
        let query = name
            .map(|name| format!("?image={name}"))
            .unwrap_or_default();
        let path = format!("/v1/images/by-digest/{digest}/content{query}");
        let mut request = request(Method::Get, &path, Bytes::new())?;
        let target = RequestTarget::Node(node.id);
        (self.peers).sign(&mut request, target, BodyDigest::Empty, None)?;
        let reply = self.peers.exchange(&node, request, until).await;
        let reply = reply.map_err(|error| error.into_problem(ProblemCode::Unreachable))?;
        if !reply.status().is_success() {
            let (status, body) = (self.peers.read(&node, reply, until).await)
                .map_err(|error| error.into_problem(ProblemCode::Unreachable))?;
            return Err(refusal(status, &body));
        }
        let facts = (reply.headers().get(IMAGE_FACTS_HEADER))
            .and_then(|facts| serde_json::from_slice::<ImageFacts>(facts.as_bytes()).ok())
            .filter(|facts| facts.digest == *digest);
        let facts = facts.ok_or_else(|| {
            let detail = format!("{} did not say what the image is", node.name);
            Problem::new(ProblemCode::Unreachable, detail)
        })?;
        let content = BodyDataStream::new(reply.into_body()).map_err(io::Error::other);
        Ok(ImageContent {
            facts,
            bytes: Box::pin(StreamReader::new(content)),
        })
    }
}
