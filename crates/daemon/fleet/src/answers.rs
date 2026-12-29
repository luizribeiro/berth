//! What this node answers when another one places a VM here. The other node may be hostile, so
//! nothing it says counts but the request that the caller signed.

use std::{
    collections::BTreeMap,
    sync::{PoisonError, atomic::Ordering},
};

use roost_api::{
    AuditRecord, CreateVm, OpKind, PeerKind, Problem, ProblemCode, Validate as _, Verdict,
    VmCreated,
};
use roost_auth::{
    AccessRequest, Denied, GuestExposure, OwnerChain, Permit, Principal, Privilege, Target, Use,
    VerifyContext, VerifyError, authorize,
};
use roost_fleet_core::{
    CallerEvidence, EvidenceUse, ImageFacts, QuoteReply, QuoteRequest, Refusal, RefusalClass,
    ReserveReply, ReserveRequest, VerifiedCaller, verify_evidence,
};
use roost_service::{Ask, Needs, failpoint, settings};
use roost_spec::{DiskSource, ImageRef, VmSpec};
use roost_store::Expect;
use roost_types::{Blake3, GiB, Name, NodeId, Sha256, VmId, VmRef, VolumeRef};

use crate::{FleetNode, peers::asking, placement::deleted, records::FloorRecord};

/// Why a request of another node got no VM.
enum Rejected {
    /// The caller may not have it.
    Denied(Denied),
    Failed(Problem),
}

impl From<Problem> for Rejected {
    fn from(problem: Problem) -> Self {
        Self::Failed(problem)
    }
}

impl From<Denied> for Rejected {
    fn from(denied: Denied) -> Self {
        Self::Denied(denied)
    }
}

/// The VM that the caller signed for.
///
/// The node that took the request has checked it. A mistake in it is something that a later version
/// of roost knows and this one cannot do.
pub(crate) fn parse_create(body: &[u8]) -> Result<CreateVm, Problem> {
    let create: CreateVm = serde_json::from_slice(body).map_err(|error| {
        let version = env!("CARGO_PKG_VERSION");
        let detail = format!("roost {version} on this node does not know the request: {error}");
        Problem::new(ProblemCode::Unsupported, detail)
    })?;
    create.validate().map_err(Problem::unsupported)?;
    Ok(create)
}

impl FleetNode {
    fn verify_caller(
        &self,
        from: NodeId,
        evidence: &CallerEvidence,
        create: Blake3,
        used_for: EvidenceUse<'_>,
    ) -> Result<VerifiedCaller, Problem> {
        let roster = self.replica.roster();
        let context = VerifyContext {
            me: self.deps.node.id,
            keys: &*roster,
            now: self.deps.clock.now(),
            started: self.started,
        };
        let caller = verify_evidence(evidence, create, from, &context, used_for);
        caller.map_err(|error| {
            let problem = Problem::from(error);
            match problem.code {
                // The other node would sign its request again, and this is the proof of its caller.
                ProblemCode::ProofStale => {
                    Problem::new(ProblemCode::Unauthenticated, problem.detail)
                }
                _ => problem,
            }
        })
    }

    /// Has it in the audit log if a node came with evidence that is not good for what it asked. The
    /// refusal stands even if nobody can write it down.
    async fn note_forged(
        &self,
        from: NodeId,
        op: &str,
        evidence: &CallerEvidence,
        checked: Result<VerifiedCaller, Problem>,
    ) -> Result<VerifiedCaller, Problem> {
        if let Err(problem) = &checked {
            let record = AuditRecord {
                at: self.deps.clock.now(),
                node: self.deps.node.id,
                request_id: self.request_id(),
                principal: Some(Principal::Node { node: from }),
                op: op.to_owned(),
                target: String::new(),
                verdict: Verdict::Unauthenticated {
                    reason: problem.detail.clone(),
                },
                peer: PeerKind::Fleet,
                proof: Some(evidence.proof.digest()),
                count: 1,
            };
            let written = async { self.deps.late.access()?.audit(record).await };
            if let Err(error) = written.await {
                tracing::error!(op, %from, error = error.detail, "a refusal is not in the audit log");
            }
        }
        checked
    }

    fn request_id(&self) -> String {
        format!("reserve-{}", self.requests.fetch_add(1, Ordering::Relaxed))
    }

    /// Notes that this proof was used, if a new start would not refuse it for its age.
    async fn outlive(&self, evidence: &CallerEvidence) -> Result<(), Problem> {
        let signed_at = evidence.proof.peek_unverified()?.iat;
        let mut floor = self.floor.lock().await;
        if let Some(new) = floor.raise(signed_at, self.deps.clock.now()) {
            let record = FloorRecord { floor: new };
            (self.deps.store)
                .write(move |tx| tx.put(&record, Expect::Any).map(drop))
                .await?;
            floor.stored(new);
        }
        Ok(())
    }

    pub(crate) async fn quote_for(
        &self,
        permit: &Permit,
        request: QuoteRequest,
    ) -> Result<QuoteReply, Problem> {
        let from = asking(permit)?;
        let evidence = &request.evidence;
        let checked = self.verify_caller(from, evidence, request.create, EvidenceUse::Quote);
        let caller = self.note_forged(from, "noderpc.quote", evidence, checked);
        let caller = caller.await?;
        let admission = self.deps.late.admission()?;
        admission.quote(caller.principal(), request).await
    }

    /// Authorizes the caller by this node's own policy, whatever the other node has found out.
    pub(crate) async fn reserve_for(
        &self,
        permit: &Permit,
        request: ReserveRequest,
    ) -> Result<ReserveReply, Problem> {
        let from = asking(permit)?;
        let body = Blake3::of(&request.create.0);
        let checked = {
            let mut replay = self.replay.lock().unwrap_or_else(PoisonError::into_inner);
            let used_for = EvidenceUse::Reserve {
                vm: request.vm,
                replay: &mut replay,
            };
            let caller = self.verify_caller(from, &request.evidence, body, used_for);
            caller.and_then(|caller| {
                if caller.manager() != request.manager.as_ref() {
                    return Err(VerifyError::Mismatch("headers").into());
                }
                Ok(caller)
            })
        };
        let caller = self.note_forged(from, "noderpc.reserve", &request.evidence, checked);
        let caller = caller.await?;
        self.outlive(&request.evidence).await?;
        let create = parse_create(&request.create.0)?;
        let decided = self.may_create(from, &caller, &create, &request).await;
        let verdict = match &decided {
            Ok(allowed) => Verdict::Allow {
                reason: allowed.reason().clone(),
            },
            Err(Rejected::Denied(denied)) => Verdict::Deny {
                code: denied.code.clone(),
            },
            Err(Rejected::Failed(problem)) => Verdict::Refused {
                reason: problem.detail.clone(),
            },
        };
        self.audit_create(&caller, &create, &request, verdict)
            .await?;
        let refuse = |class, reason| {
            Ok(ReserveReply::Refuse(Refusal {
                class,
                reason,
                field: None,
                unsupported: Vec::new(),
            }))
        };
        match decided {
            Ok(allowed) => {
                let admission = self.deps.late.admission()?;
                let reply = admission.reserve(&allowed, request).await?;
                failpoint!("noderpc.after_reserve");
                Ok(reply)
            }
            // Another node may have other pools and volumes, so this ends nothing.
            Err(Rejected::Denied(denied)) => refuse(RefusalClass::Policy, denied.detail),
            Err(Rejected::Failed(problem)) if problem.code == ProblemCode::NotFound => {
                // Whoever may not read the image must not learn whether it is here.
                refuse(
                    RefusalClass::Policy,
                    "it does not know everything that the VM needs".to_owned(),
                )
            }
            Err(Rejected::Failed(problem)) => Err(problem),
        }
    }

    async fn may_create(
        &self,
        from: NodeId,
        caller: &VerifiedCaller,
        create: &CreateVm,
        request: &ReserveRequest,
    ) -> Result<Permit, Rejected> {
        let me = self.deps.node.id;
        let known = (self.image_facts(&create.spec, &create.pins, caller.principal())).await?;
        let mut sizes: BTreeMap<_, _> = (known.iter())
            .map(|(image, facts)| (image.clone(), facts.disk_size()))
            .collect();
        self.ask_sizes(from, create, &mut sizes).await;
        let volumes = self.volumes(create).await?;
        let live = self.replica.now();
        let asker = settings::asker(caller.lease());
        let here = settings::Here::now(&self.deps)?;
        let levels = here.levels(&create.project);
        let completed = settings::complete_to_run(&create.spec, asker, &levels)?;
        let needs = Needs::of(&Ask {
            create,
            spec: &completed.spec,
            me,
            nodes: &live.facts,
            candidates: &[me],
            image_sizes: &sizes,
            volumes: &volumes,
        })?;
        let now = self.deps.clock.now();
        if let Some(lease) = caller.lease() {
            lease.admits(&needs.demand, &me, now)?;
        }
        let uses: Vec<_> = (needs.uses.iter())
            .map(|(used, target)| Use {
                privilege: used.privilege(),
                target,
            })
            .collect();
        let target = Target::new_vm(create.project.clone(), me);
        let access = AccessRequest {
            op: "vm.create",
            privilege: Privilege::VmCreate,
            guest: GuestExposure::Granted,
            principal: caller.principal(),
            target: &target,
            uses: &uses,
            demand: Some(&needs.demand),
            grant: caller.lease().map(|lease| &lease.grant.name),
            manager: request.manager.as_ref(),
        };
        Ok(authorize(&live.roster.auth(me, now), &access)?)
    }

    async fn audit_create(
        &self,
        caller: &VerifiedCaller,
        create: &CreateVm,
        request: &ReserveRequest,
        verdict: Verdict,
    ) -> Result<(), Problem> {
        let record = AuditRecord {
            at: self.deps.clock.now(),
            node: self.deps.node.id,
            request_id: self.request_id(),
            principal: Some(caller.principal().clone()),
            op: "vm.create".to_owned(),
            target: format!("{} {}/{}", request.vm, create.project, create.name),
            verdict,
            peer: PeerKind::Fleet,
            proof: Some(request.evidence.proof.digest()),
            count: 1,
        };
        self.deps.late.access()?.audit(record).await
    }

    /// The facts of the images that are on this node, by what the spec calls them. A pin says which
    /// content a name stands for, and without one the name counts as it is here.
    pub(crate) async fn image_facts(
        &self,
        spec: &VmSpec,
        pins: &BTreeMap<Name, Sha256>,
        principal: &Principal,
    ) -> Result<BTreeMap<ImageRef, ImageFacts>, Problem> {
        let wanted: Vec<_> = images_of(spec).collect();
        if wanted.is_empty() {
            return Ok(BTreeMap::new());
        }
        let here = self.deps.late.storage()?.images(principal).await?;
        let facts = wanted.into_iter().filter_map(|wanted| {
            let digest = match wanted {
                ImageRef::Name(name) => pins.get(name),
                ImageRef::Digest(digest) => Some(digest),
            };
            let image = here.iter().find(|image| match (digest, wanted) {
                (None, ImageRef::Name(name)) => image.metadata.name == *name,
                (digest, _) => Some(&image.spec.sha256) == digest,
            })?;
            // Nothing is known of an image that is still on its way.
            (image.status.virtual_size > 0).then(|| {
                let facts = ImageFacts {
                    digest: image.spec.sha256,
                    format: image.spec.format,
                    arch: image.spec.arch,
                    size: image.status.size,
                    virtual_size: image.status.virtual_size,
                };
                (wanted.clone(), facts)
            })
        });
        Ok(facts.collect())
    }

    /// Asks the node that got the request about images that are not here.
    async fn ask_sizes(
        &self,
        from: NodeId,
        create: &CreateVm,
        sizes: &mut BTreeMap<ImageRef, GiB>,
    ) {
        for image in images_of(&create.spec) {
            if sizes.contains_key(image) {
                continue;
            }
            let (digest, name) = match image {
                ImageRef::Name(name) => (create.pins.get(name), Some(name)),
                ImageRef::Digest(digest) => (Some(digest), None),
            };
            let Some(digest) = digest else { continue };
            // Only what is said about the content is used, and the content follows after the commit.
            if let Ok(content) = self.fetch_image(from, digest, name).await {
                sizes.insert(image.clone(), content.facts.disk_size());
            }
        }
    }

    async fn volumes(&self, create: &CreateVm) -> Result<BTreeMap<Name, Target>, Problem> {
        let mut volumes = BTreeMap::new();
        for disk in create.spec.disks.values() {
            if let DiskSource::Volume(name) = &disk.source {
                let volume = VolumeRef::Name(name.clone());
                let storage = self.deps.late.storage()?;
                let target = storage.volume_target(&volume, &create.project).await?;
                volumes.insert(name.clone(), target);
            }
        }
        Ok(volumes)
    }

    /// Shows a VM to the node that placed it, for the caller that it acts for.
    pub(crate) async fn created_for(
        &self,
        permit: &Permit,
        request: ReserveRequest,
    ) -> Result<VmCreated, Problem> {
        let from = asking(permit)?;
        let body = Blake3::of(&request.create.0);
        let checked = self.verify_caller(from, &request.evidence, body, EvidenceUse::Quote);
        let caller = self.note_forged(from, "noderpc.created", &request.evidence, checked);
        let caller = caller.await?;
        let create = parse_create(&request.create.0)?;
        let same = QuoteRequest {
            vm: request.vm,
            create: body,
            evidence: request.evidence,
        };
        self.tell_created(caller.principal(), same, &create.project)
            .await
    }

    /// What this node made of a request, for whoever sent it. Others have to be allowed to look at
    /// the VM. If it is gone, the error says why.
    pub(crate) async fn tell_created(
        &self,
        caller: &Principal,
        same: QuoteRequest,
        project: &Name,
    ) -> Result<VmCreated, Problem> {
        let (vm, admission) = (same.vm, self.deps.late.admission()?);
        let reply = admission.quote(caller, same).await?;
        if matches!(reply, QuoteReply::Existing(_)) {
            return admission.created(vm).await;
        }
        let vms = self.deps.late.vms()?;
        match vms.target(&VmRef::Id(vm), project).await {
            Err(no_vm) if no_vm.code == ProblemCode::NotFound => {
                // Nobody asks this before a commit, so there was a VM even if it is forgotten.
                let Some(of_vm) = self.target_of_create(caller, vm).await? else {
                    return Err(deleted(vm));
                };
                if !self.is_creator(caller, &of_vm) && self.may_see(caller, &of_vm).is_err() {
                    return Err(deleted(vm));
                }
            }
            target => self.may_see(caller, &target?)?,
        }
        admission.created(vm).await
    }

    fn is_creator(&self, caller: &Principal, of_vm: &Target) -> bool {
        let Some(chain) = &of_vm.chain else {
            return false;
        };
        let own = chain.this().clone();
        let expected = match caller {
            Principal::Workload(parent) => parent.chain.child(own).ok(),
            caller => (caller.creator(self.replica.roster().policy()))
                .map(|creator| OwnerChain::new(creator, own.vm, own.node)),
        };
        expected.as_ref() == Some(chain)
    }

    /// Whom the VM belonged to when it was made. It may be gone.
    async fn target_of_create(
        &self,
        caller: &Principal,
        vm: VmId,
    ) -> Result<Option<Target>, Problem> {
        let vms = self.deps.late.vms()?;
        let operations = vms.operations(caller).await?;
        let mut creates = (operations.iter())
            .filter(|op| op.vm == Some(vm) && matches!(op.kind, OpKind::Create | OpKind::Clone));
        match creates.next() {
            Some(create) => vms.operation_target(create.id).await.map(Some),
            None => Ok(None),
        }
    }

    /// For what an answer says about a VM that the caller has not made with this request.
    pub(crate) fn may_see(&self, caller: &Principal, target: &Target) -> Result<(), Problem> {
        let (me, live) = (self.deps.node.id, self.replica.now());
        let access = AccessRequest {
            op: "vm.get",
            privilege: Privilege::VmRead,
            guest: GuestExposure::Granted,
            principal: caller,
            target,
            uses: &[],
            demand: None,
            grant: None,
            manager: None,
        };
        authorize(&live.roster.auth(me, self.deps.clock.now()), &access)?;
        Ok(())
    }
}

fn images_of(spec: &VmSpec) -> impl Iterator<Item = &ImageRef> {
    spec.disks.values().filter_map(|disk| match &disk.source {
        DiskSource::Image(image) => Some(image),
        _ => None,
    })
}
