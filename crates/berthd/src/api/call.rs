use std::sync::Arc;

use berth_api::{
    AuditRecord, AuthKind, MANAGER_HEADER, OpSpec, PeerKind, Problem, ProblemCode, Validate,
    Verdict,
};
use berth_auth::{
    AccessRequest, AllowReason, AuthContext, BodyDigest, ChannelPrincipal, Denied, DenyCode,
    MAX_PROOF_LIFETIME, Permit, PolicyKind, Principal, PrivilegeSet, RequestProof, RequestTarget,
    ScopePath, Signed, SignerId, Target, TargetKind, Use, UserVia, authorize, authorize_open,
    covered_headers, effective, effective_on, headers_digest,
};
use berth_fleet_core::{CallerEvidence, Roster};
use berth_service::{Deps, Needs};
use berth_types::{Blake3, Name, NodeId, UnixMillis, VmRef};
use bytes::Bytes;
use http::{header::IF_MATCH, request::Parts};
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::{Api, Params, authenticate::Caller, routes::invalid};

/// One request, on its way to the service that answers it.
pub struct Call {
    pub(super) api: Arc<Api>,
    pub(super) spec: &'static OpSpec,
    /// Absent only for what everybody may ask.
    pub(super) caller: Option<Caller>,
    pub(super) params: Params,
    pub(super) parts: Parts,
    pub(super) body: Bytes,
    pub(super) id: String,
}

impl Call {
    pub fn deps(&self) -> &Deps {
        &self.api.deps
    }

    pub fn me(&self) -> NodeId {
        self.api.deps.node.id
    }

    pub fn path<P: DeserializeOwned>(&self) -> Result<P, Problem> {
        let params = self.params.iter();
        let params = params.map(|(name, value)| ((*name).to_owned(), Value::from(value.as_str())));
        serde_json::from_value(Value::Object(params.collect())).map_err(invalid)
    }

    pub fn query<Q: DeserializeOwned>(&self) -> Result<Q, Problem> {
        serde_urlencoded::from_str(self.parts.uri.query().unwrap_or_default()).map_err(invalid)
    }

    fn header(&self, name: impl http::header::AsHeaderName) -> Result<Option<&str>, Problem> {
        let value = self.parts.headers.get(name);
        value
            .map(|value| value.to_str().map_err(invalid))
            .transpose()
    }

    pub fn manager(&self) -> Result<Option<Name>, Problem> {
        let manager = self.header(MANAGER_HEADER)?;
        manager
            .map(|manager| manager.parse().map_err(invalid))
            .transpose()
    }

    /// The version that the caller expects, without the quotes of an ETag.
    pub fn if_match(&self) -> Result<Option<String>, Problem> {
        let version = self.header(IF_MATCH)?.map(|tag| {
            let version = tag.strip_prefix('"').and_then(|tag| tag.strip_suffix('"'));
            version
                .map(str::to_owned)
                .ok_or_else(|| invalid("If-Match takes one version in double quotes"))
        });
        version.transpose()
    }

    fn caller(&self) -> Result<&Caller, Problem> {
        self.caller
            .as_ref()
            .ok_or_else(|| Problem::new(ProblemCode::Internal, "nobody was asked who calls"))
    }

    pub fn principal(&self) -> Result<&Principal, Problem> {
        Ok(&self.caller()?.principal)
    }

    /// Some operations are only for one kind of caller, whatever its privileges.
    pub(super) async fn check_kind(&self) -> Result<(), Problem> {
        let Some(caller) = &self.caller else {
            return Ok(());
        };
        let principal = &caller.principal;
        let (fits, who) = if self.spec.auth == AuthKind::LocalAdmin {
            let is_local = caller.proof.is_none() && caller.peer == PeerKind::LocalSocket;
            (
                is_local && matches!(principal, Principal::LocalAdmin { .. }),
                "an administrator of this node, on its own socket",
            )
        } else if self.spec.node_only {
            (
                matches!(principal, Principal::Node { .. }),
                "another node of the fleet",
            )
        } else if self.spec.target == TargetKind::Workload {
            (matches!(principal, Principal::Workload(_)), "a guest")
        } else {
            return Ok(());
        };
        if fits {
            return Ok(());
        }
        let code = DenyCode::NoRole;
        let kind = self.spec.target.to_string();
        self.audit(kind, Verdict::Deny { code }).await?;
        let detail = format!("only {who} may call {}", self.spec.id);
        Err(Problem::new(ProblemCode::Forbidden, detail))
    }

    fn roster(&self) -> Result<Arc<Roster>, Problem> {
        Ok(self.deps().late.fleet()?.roster())
    }

    fn context<'a>(&self, roster: &'a Roster) -> AuthContext<'a> {
        roster.auth(self.me(), self.deps().clock.now())
    }

    fn decide(&self, target: &Target, needs: Option<&Needs>) -> Result<Permit, Problem> {
        self.judge(target, needs)?.map_err(Problem::from)
    }

    fn judge(
        &self,
        target: &Target,
        needs: Option<&Needs>,
    ) -> Result<Result<Permit, Denied>, Problem> {
        let roster = self.roster()?;
        let context = self.context(&roster);
        let principal = self.principal()?;
        if self.spec.privilege.is_none() {
            return Ok(authorize_open(&context, self.spec.id, principal, target));
        }
        let privilege = self.spec.privilege_for(target.kind).ok_or_else(|| {
            let detail = format!("{} is not about a {}", self.spec.id, target.kind);
            Problem::new(ProblemCode::Internal, detail)
        })?;
        let uses = needs.map_or(&[][..], |needs| &needs.uses);
        let uses: Vec<_> = uses
            .iter()
            .map(|(privilege, target)| Use {
                privilege: *privilege,
                target,
            })
            .collect();
        let manager = self.manager()?;
        let request = AccessRequest {
            op: self.spec.id,
            privilege,
            guest: self.spec.guest,
            principal,
            target,
            uses: &uses,
            demand: needs.map(|needs| &needs.demand),
            grant: None,
            manager: manager.as_ref(),
        };
        Ok(authorize(&context, &request))
    }

    /// Decides, and has the decision in the audit log before anything can happen.
    pub async fn permit(&self, target: Target, needs: Option<&Needs>) -> Result<Permit, Problem> {
        let decision = self.judge(&target, needs)?;
        let verdict = match &decision {
            Ok(permit) => Verdict::Allow {
                reason: permit.reason().clone(),
            },
            Err(denied) => Verdict::Deny {
                code: denied.code.clone(),
            },
        };
        self.audit(target.own.to_string(), verdict).await?;
        Ok(decision?)
    }

    /// For an answer with many objects, each of which [`Self::may`] decides about.
    pub async fn audit_list(&self) -> Result<(), Problem> {
        let reason = AllowReason::AnyPrincipal;
        let kind = self.spec.target.to_string();
        self.audit(kind, Verdict::Allow { reason }).await
    }

    pub fn may(&self, target: &Target) -> bool {
        self.decide(target, None).is_ok()
    }

    pub fn privileges(&self, target: &Target) -> Result<PrivilegeSet, Problem> {
        let roster = self.roster()?;
        let context = self.context(&roster);
        Ok(effective_on(&context, self.principal()?, target))
    }

    pub fn privileges_at(&self, path: &ScopePath) -> Result<PrivilegeSet, Problem> {
        let roster = self.roster()?;
        Ok(effective(&self.context(&roster), self.principal()?, path))
    }

    pub fn is_signed(&self) -> Result<bool, Problem> {
        Ok(self.caller()?.proof.is_some())
    }

    async fn audit(&self, target: String, verdict: Verdict) -> Result<(), Problem> {
        let caller = self.caller()?;
        let record = AuditRecord {
            at: self.deps().clock.now(),
            node: self.me(),
            request_id: self.id.clone(),
            principal: Some(caller.principal.clone()),
            op: self.spec.id.to_owned(),
            target,
            verdict,
            peer: caller.peer,
            proof: caller.proof.as_ref().map(Signed::digest),
            count: 1,
        };
        self.deps().late.access()?.audit(record).await
    }

    /// Only a caller who may do this in the project learns that there is no such object.
    async fn hide(&self, missing: Problem, instead: Target) -> Problem {
        if missing.code != ProblemCode::NotFound {
            return missing;
        }
        match self.permit(instead, None).await {
            Ok(_) => missing,
            Err(denied) => denied,
        }
    }

    pub async fn vm(&self, vm: &VmRef, project: Option<Name>) -> Result<Target, Problem> {
        let project = project.unwrap_or_else(Name::default_project);
        match self.deps().late.vms()?.target(vm, &project).await {
            Ok(target) => Ok(target),
            Err(missing) => {
                let instead = Target::new_vm(project, self.me());
                Err(self.hide(missing, instead).await)
            }
        }
    }

    pub async fn operation(&self, id: berth_types::OperationId) -> Result<Target, Problem> {
        match self.deps().late.vms()?.operation_target(id).await {
            Ok(target) => Ok(target),
            Err(missing) => {
                let vm = Target::new_vm(Name::default_project(), self.me());
                Err(self.hide(missing, Target::operation(id, vm)).await)
            }
        }
    }

    /// What the path is about, for the operations that have no handler yet.
    pub(super) async fn target(&self) -> Result<Target, Problem> {
        let late = &self.deps().late;
        let me = self.me();
        let project = || {
            let query = self.parts.uri.query().unwrap_or_default();
            let pairs: Vec<(String, String)> =
                serde_urlencoded::from_str(query).unwrap_or_default();
            let project = pairs.into_iter().find(|(name, _)| name == "project");
            project
                .map(|(_, project)| project.parse().map_err(invalid))
                .transpose()
        };
        if let Some((name, value)) = self.params.first_key_value() {
            return match *name {
                "vm" => self.vm(&value.parse().map_err(invalid)?, project()?).await,
                "operation" => self.operation(value.parse().map_err(invalid)?).await,
                "node" => {
                    let node = value.parse().map_err(invalid)?;
                    let target = late.fleet()?.node_target(&node).await;
                    match target {
                        Ok(target) => Ok(target),
                        Err(missing) => {
                            let nodes = late.fleet()?.node_facts();
                            Err(self.hide(missing, Target::node(me, &nodes)).await)
                        }
                    }
                }
                "image" => {
                    let image = berth_spec::ImageRef::Name(value.parse().map_err(invalid)?);
                    late.storage()?.image_target(&image).await
                }
                "sha256" => {
                    let image = berth_spec::ImageRef::Digest(value.parse().map_err(invalid)?);
                    late.storage()?.image_target(&image).await
                }
                "volume" => {
                    let project = project()?.unwrap_or_else(Name::default_project);
                    let volume = value.parse().map_err(invalid)?;
                    late.storage()?.volume_target(&volume, &project).await
                }
                "pool" => {
                    let pool = value.parse().map_err(invalid)?;
                    late.storage()?.pool_target(&pool).await
                }
                "key" => {
                    let key = value.parse().map_err(invalid)?;
                    late.access()?.key_target(key).await
                }
                "invite" => {
                    let invite = value.parse().map_err(invalid)?;
                    late.fleet()?.invite_target(invite).await
                }
                "name" => {
                    let name = value.parse().map_err(invalid)?;
                    if self.spec.target == TargetKind::Relay {
                        return late.fleet()?.relay_target(&name).await;
                    }
                    let kind = PolicyKind::ALL
                        .iter()
                        .find(|kind| self.spec.id.split('.').next() == Some(kind.key()));
                    match kind {
                        Some(kind) => match late.access()?.target(*kind, &name).await {
                            Ok(target) => Ok(target),
                            Err(missing) => {
                                let instead = Target::grant(name, Name::default_project());
                                Err(self.hide(missing, instead).await)
                            }
                        },
                        None => Err(Problem::not_implemented(self.spec.id)),
                    }
                }
                _ => Err(Problem::not_implemented(self.spec.id)),
            };
        }
        match self.spec.target {
            TargetKind::Fleet => Ok(Target::fleet()),
            TargetKind::Audit | TargetKind::System => Ok(Target::of_node(self.spec.target, me)),
            TargetKind::Node if self.spec.node_only => {
                Ok(Target::node(me, &late.fleet()?.node_facts()))
            }
            // The target is in the body, or there is one for each item of a list.
            _ => Err(Problem::not_implemented(self.spec.id)),
        }
    }

    /// What another node needs to believe that this caller asks for a VM. The body is the one that
    /// the node which runs the VM will read.
    pub fn evidence(&self, body: &[u8], nodes: Vec<NodeId>) -> Result<CallerEvidence, Problem> {
        let caller = self.caller()?;
        let headers: Vec<_> = (self.parts.headers.iter())
            .map(|(name, value)| (name.as_str(), value.as_bytes()))
            .collect();
        let evidence = |proof| CallerEvidence {
            proof,
            headers: covered_headers(&headers),
            lease: None,
        };
        if let Some(proof) = caller.proof.clone() {
            return Ok(evidence(proof));
        }
        let on_behalf = match &caller.principal {
            Principal::LocalAdmin { uid, manifest, .. } => ChannelPrincipal::LocalAdmin {
                uid: *uid,
                manifest: manifest.clone(),
            },
            Principal::User {
                user,
                via: UserVia::LocalSocket { uid, .. },
            } => ChannelPrincipal::LocalUser {
                uid: *uid,
                user: user.clone(),
            },
            _ => return Err(Problem::not_implemented("VMs for this kind of caller")),
        };
        let now = self.deps().clock.now();
        let proof = RequestProof {
            fleet: self.roster()?.fleet_id(),
            signer: SignerId::Node(self.me()),
            on_behalf: Some(on_behalf),
            target: RequestTarget::Place {
                via: self.me(),
                nodes,
            },
            method: self.parts.method.to_string(),
            path_and_query: self.spec.path.to_owned(),
            headers: headers_digest(&headers),
            body: BodyDigest::Blake3(Blake3::of(body)),
            nonce: rand::random(),
            iat: now,
            exp: UnixMillis(now.0.saturating_add(MAX_PROOF_LIFETIME.0)),
            roster_head: None,
        };
        let proof = Signed::sign(&proof, &*self.deps().node.signer)
            .map_err(|error| Problem::new(ProblemCode::Internal, error.to_string()))?;
        Ok(evidence(proof))
    }

    /// The nodes that the caller's own proof allows, or else this one.
    pub fn candidates(&self) -> Result<Vec<NodeId>, Problem> {
        let Some(proof) = &self.caller()?.proof else {
            return Ok(vec![self.me()]);
        };
        match proof.peek_unverified()?.target {
            RequestTarget::Place { nodes, .. } => Ok(nodes),
            _ => Err(invalid("the proof names no nodes that may run the VM")),
        }
    }

    /// Lists come from this node alone, so a fleet with more nodes must not take one for complete.
    pub fn check_alone(&self, local: bool) -> Result<(), Problem> {
        if local || self.roster()?.facts().len() == 1 {
            return Ok(());
        }
        Err(Problem::not_implemented("asking every node of the fleet"))
    }
}

pub fn validated<T: Validate>(body: &T) -> Result<(), Problem> {
    body.validate().map_err(Problem::unprocessable)
}
