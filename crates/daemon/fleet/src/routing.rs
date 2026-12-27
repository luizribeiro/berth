//! Requests that another node has to answer.

use std::{io, time::Duration};

use berth_api::{
    AskProject, IMAGE_FACTS_HEADER, LocateRequest, Method, NoPath, Problem, ProblemCode,
    ProjectContents,
    ops::{NODERPC_LOCATE, NODERPC_PROJECT},
};
use berth_auth::{BodyDigest, Policy, Principal, RequestTarget, Signed, Target};
use berth_fleet_core::{ImageFacts, NodeRecord, VmRecord, claimed_twice};
use berth_service::{FanoutCaller, FanoutReply, ForwardReply, ForwardRequest, ImageContent};
use berth_transport::{UpgradeReply, request_upgrade};
use berth_types::{Name, NodeId, Sha256, VmId, VmRef};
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
/// Long enough for a list or a look at a node that is far away, and short enough that one slow node
/// does not spoil it.
pub(crate) const FANOUT: Duration = Duration::from_secs(5);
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

/// Whether the record answers the question. A node could send something else, or know an earlier
/// project of that name.
fn answers(policy: &Policy, record: &VmRecord, vm: &VmRef, project: &Name) -> bool {
    match vm {
        VmRef::Id(id) => record.vm == *id,
        VmRef::Name(name) => record.name == *name && policy.is_in(&record.project, project),
    }
}

/// A VM by the word of its node.
#[derive(Clone)]
pub(crate) struct Claim {
    pub node: NodeRecord,
    pub record: VmRecord,
    signed: Signed<VmRecord>,
}

impl Claim {
    pub(crate) fn target(&self) -> Target {
        let VmRecord {
            vm,
            node,
            project,
            chain,
            ..
        } = self.record.clone();
        Target::vm(vm, node, project, chain)
    }
}

/// Leaves out the nodes that gave the VM to another one that is here too.
pub(crate) fn drop_former(claims: &mut Vec<Claim>) {
    let records: Vec<_> = claims.iter().map(|claim| claim.record.clone()).collect();
    claims.retain(|claim| !claim.record.is_former(&records));
}

/// Two nodes that have a VM of one name or id. Nobody can tell which of them the caller means.
fn check_claims(vm: &VmRef, claims: &[Claim]) -> Result<(), Problem> {
    let records: Vec<_> = claims.iter().map(|claim| claim.record.clone()).collect();
    let Some((one, other)) = claimed_twice(&records) else {
        return Ok(());
    };
    let called = |record: &VmRecord| {
        let claim = claims.iter().find(|claim| claim.node.id == record.node);
        claim.map_or_else(String::new, |claim| claim.node.name.to_string())
    };
    let (first, second) = (called(one), called(other));
    let detail = format!("the nodes {first} and {second} both have a VM {vm}");
    let hint = if one.vm == other.vm {
        format!("choose one with `--via {first}` or `--via {second}`, and name it by its id")
    } else {
        let (one, other) = (one.vm, other.vm);
        format!("name it by its id, which is {one} on {first} and {other} on {second}")
    };
    Err(Problem::new(ProblemCode::ClaimedTwice, detail).with_hint(hint))
}

impl FleetNode {
    pub(crate) async fn own_claims(
        &self,
        vm: &VmRef,
        project: &Name,
    ) -> Result<Vec<Claim>, Problem> {
        let records = self.deps.late.vms()?.records().await?;
        let roster = self.replica.roster();
        let me = roster.node(&self.deps.node.id);
        Ok(me.map_or_else(Vec::new, |me| self.claims(me, records, vm, project)))
    }

    /// What another node says about VMs on it.
    pub(crate) async fn claims_of(
        &self,
        node: &NodeRecord,
        vm: &VmRef,
        project: &Name,
        within: Duration,
    ) -> Result<Vec<Claim>, CallError> {
        let ask = LocateRequest {
            vm: vm.clone(),
            project: project.clone(),
        };
        let reply = (self.peers).call(node, &NODERPC_LOCATE, &NoPath {}, &ask, within);
        Ok(self.claims(node, reply.await?.records, vm, project))
    }

    fn claims(
        &self,
        node: &NodeRecord,
        records: Vec<Signed<VmRecord>>,
        vm: &VmRef,
        project: &Name,
    ) -> Vec<Claim> {
        let roster = self.replica.roster();
        let claim = |signed: Signed<VmRecord>| match self.check_record(node, &signed) {
            Ok(record) if answers(roster.policy(), &record, vm, project) => Some(Claim {
                node: node.clone(),
                record,
                signed,
            }),
            Ok(_) => None,
            Err(problem) => {
                let detail = problem.detail;
                tracing::warn!(node = %node.name, %detail, "ignored a record of a VM");
                None
            }
        };
        records.into_iter().filter_map(claim).collect()
    }

    pub(crate) fn check_record(
        &self,
        node: &NodeRecord,
        signed: &Signed<VmRecord>,
    ) -> Result<VmRecord, Problem> {
        let record = signed.verify(&node.sign_key)?.into_inner();
        let fleet = self.replica.roster().fleet_id();
        if record.node != node.id || record.fleet != fleet || !record.is_consistent() {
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
        let others = self.peers.others();
        let asked = others.iter().map(async |node| {
            let reply = self.claims_of(node, vm, project, LOCATE).await;
            (node, reply)
        });
        let (own, others) = tokio::join!(self.own_claims(vm, project), join_all(asked));
        let mut found = own?;
        let mut silent = Vec::new();
        for (node, reply) in others {
            match reply {
                Ok(claims) => found.extend(claims),
                Err(error) => silent.push(format!("{} ({error})", node.name)),
            }
        }
        drop_former(&mut found);
        check_claims(vm, &found)?;
        match found.into_iter().next() {
            Some(claim) => Ok(claim.signed),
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

    /// The VMs that other nodes have of one of these names or ids. For a request that can do
    /// without the answer: it waits for no node that has just been silent, and not long for others.
    pub(crate) async fn elsewhere(&self, vms: &[VmRef], project: &Name) -> Vec<Claim> {
        let mut others = self.peers.others();
        others.retain(|node| !self.peers.seen(&node.id).is_silent);
        let asked = others.iter().flat_map(|node| {
            let ask = async move |vm| {
                let claims = self.claims_of(node, vm, project, self.quote_timeout());
                claims.await.unwrap_or_default()
            };
            vms.iter().map(ask)
        });
        join_all(asked).await.into_iter().flatten().collect()
    }

    /// Fails if this node has the VM and another one has one of the same name.
    pub(crate) async fn check_own_name(
        &self,
        vm: &VmRef,
        project: &Name,
        caller: &Principal,
    ) -> Result<(), Problem> {
        let mut claims = self.own_claims(vm, project).await?;
        let Some(own) = claims.first().map(|own| own.record.vm) else {
            return Ok(());
        };
        let elsewhere = self.elsewhere(std::slice::from_ref(vm), project).await;
        let is_hidden = |claim: &Claim| self.may_see(caller, &claim.target()).is_err();
        if elsewhere.iter().any(is_hidden) {
            let detail = format!("another node has a VM {vm} too");
            return Err(
                Problem::new(ProblemCode::ClaimedTwice, detail).with_hint(format!(
                    "name the one on this node by its id, which is {own}"
                )),
            );
        }
        claims.extend(elsewhere);
        drop_former(&mut claims);
        let has_it = |claim: &Claim| claim.node.id == self.deps.node.id;
        if !claims.iter().any(has_it)
            && let Some(Claim { node, .. }) = claims.first()
        {
            let detail = format!("this node gave the VM {vm} to {}", node.name);
            return Err(Problem::new(ProblemCode::ClaimedTwice, detail)
                .with_hint(format!("ask that node, with `--via {}`", node.name)));
        }
        check_claims(vm, &claims)
    }

    /// The node on which an earlier request made the VM. Nobody else may make it while a node that
    /// could have it does not answer: also one that this node cannot reach may have been the first to
    /// get the request.
    pub(crate) async fn holder_of(
        &self,
        vm: VmId,
        project: &Name,
    ) -> Result<Option<Claim>, Problem> {
        let id = VmRef::Id(vm);
        let others = self.peers.others();
        let asked = others.iter().map(async |node| {
            let reply = self.claims_of(node, &id, project, LOCATE).await;
            (node, reply)
        });
        let (own, others) = tokio::join!(self.own_claims(&id, project), join_all(asked));
        let mut found = own?;
        let mut silent = None;
        for (node, reply) in others {
            match reply {
                Ok(claims) => found.extend(claims),
                Err(error) => {
                    silent.get_or_insert((node, error));
                }
            }
        }
        drop_former(&mut found);
        check_claims(&id, &found)?;
        match (found.into_iter().next(), silent) {
            (Some(claim), _) => Ok(Some(claim)),
            (None, None) => Ok(None),
            (None, Some((node, error))) => {
                let detail = format!(
                    "the node {} may have the VM {vm} from an earlier request, and does not \
                     answer: {error}",
                    node.name
                );
                Err(Problem::new(ProblemCode::OutcomeUnknown, detail).with_hint(
                    "repeat this once the node is back or removed from the fleet, or create \
                     another VM without the id",
                ))
            }
        }
    }

    pub(crate) async fn open_move(&self, to: NodeId) -> Result<berth_transport::BoxIo, Problem> {
        let node = self.peers.node(&to)?;
        let until = Instant::now() + UPGRADED;
        let failed = |error: CallError| error.into_problem(ProblemCode::HostUnreachable);
        let io = self.peers.stream(&node, until).await.map_err(failed)?;
        let op = berth_api::ops::NODERPC_MOVE;
        let mut request = request(op.spec.method, &op.path(&NoPath {}), Bytes::new())?;
        request
            .headers_mut()
            .extend([berth_transport::UPGRADE_HEADER]);
        self.peers.sign(
            &mut request,
            RequestTarget::Node(to),
            BodyDigest::of(&[]),
            None,
        )?;
        let upgraded = timeout_at(until, request_upgrade(io, request))
            .await
            .map_err(|_| {
                Problem::new(
                    ProblemCode::HostUnreachable,
                    "the destination did not answer",
                )
            })?
            .map_err(|error| Problem::new(ProblemCode::HostUnreachable, error.to_string()))?;
        match upgraded {
            UpgradeReply::Accepted(io) => Ok(io),
            UpgradeReply::Refused(reply) => {
                let (status, body) = self.peers.read(&node, reply, until).await.map_err(failed)?;
                Err(refusal(status, &body))
            }
        }
    }

    pub(crate) async fn pass_on(&self, forward: ForwardRequest) -> Result<ForwardReply, Problem> {
        let node = self.peers.node(&forward.node)?;
        let path = forward.path_and_query.split('?').next().unwrap_or_default();
        let moving = forward.method == Method::Post
            && path.starts_with("/v1/vms/")
            && path.ends_with("/move");
        let until = Instant::now()
            + if moving {
                Duration::from_secs(3600)
            } else {
                FORWARD
            };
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
