//! New VMs. What a spec names decides what a caller needs besides `vm.create`.

use std::collections::BTreeMap;

use roost_api::{
    CreateVm, NoPath, NoQuery, PlanReply, PlanRequest, Problem, ProblemCode, VmCreated, ops,
};
use roost_auth::{
    BodyDigest, Denied, DenyCode, Lease, MAX_PROOF_LIFETIME, Permit, Privilege, RequestProof,
    RequestTarget, Signed, SignerId, Target, WorkloadId, grant_of, headers_digest,
};
use roost_fleet_core::{CallerEvidence, Decision};
use roost_service::{Ask, Needs, UNKNOWN_IMAGE, projects::unknown, settings};
use roost_spec::{CompleteSpec, Completed, DiskSource, ImageRef, PlacementTarget, VmSpec};
use roost_types::{Blake3, GiB, Labels, Name, NodeId, Sha256, UnixMillis, VmId, VolumeRef};

use super::{
    call::Call,
    routes::{Routes, invalid},
    vm::{internal, redacted},
};

pub fn add(routes: &mut Routes) {
    routes.add(&ops::VM_CREATE, |call, _, _, create| place(call, create));
    routes.add(&ops::PLACEMENT_PLAN, plan);
}

/// Capacity from a guest's grant, for the VM with this id and no other.
struct Borrowed {
    lease: Signed<Lease>,
    child: VmId,
}

impl Call {
    /// Every node on which the VM may run, before anybody asks whether it can.
    fn eligible(&self, spec: &VmSpec) -> Result<Vec<NodeId>, Problem> {
        let nodes = self.deps().late.fleet()?.node_facts();
        let reach = self.guest_reach()?;
        let within = nodes
            .values()
            .filter(|node| (reach.as_ref()).is_none_or(|nodes| nodes.contains(&node.id)));
        let wanted = within.filter(|node| match &spec.placement.target {
            PlacementTarget::Auto => true,
            PlacementTarget::Node(name) => node.name == *name,
            PlacementTarget::Pool(pool) => node.pools.contains(pool),
        });
        Ok(wanted.map(|node| node.id).collect())
    }

    /// The digests that the names mean for this caller. For a guest that is what they meant when its
    /// grant was written.
    fn known_pins(&self, spec: &VmSpec) -> Result<BTreeMap<Name, Sha256>, Problem> {
        let roster = self.roster()?;
        let granted = self.guest()?.and_then(|who| {
            let (_, grant) = grant_of(&self.context(&roster), who, None).ok()?;
            Some(grant.resolved.images.clone())
        });
        let granted = granted.unwrap_or_default();
        let digest = |name: &Name| granted.get(name).copied().unwrap_or(UNKNOWN_IMAGE);
        let names = spec.image_names();
        Ok(names.map(|name| (name.clone(), digest(name))).collect())
    }

    /// What the caller needs for a VM on one of `candidates`.
    pub async fn needs(
        &self,
        create: &CreateVm,
        spec: &CompleteSpec,
        candidates: &[NodeId],
    ) -> Result<Needs, Problem> {
        let storage = self.deps().late.storage()?;
        let disks = spec.disks.values();
        let mut images = BTreeMap::new();
        let mut volumes = BTreeMap::new();
        for disk in disks {
            match &disk.source {
                DiskSource::Blank => {}
                DiskSource::Image(image) => {
                    if disk.size.is_none() {
                        images.insert(image.clone(), GiB(0));
                    }
                }
                DiskSource::Volume(name) => {
                    let volume = VolumeRef::Name(name.clone());
                    match storage.volume_target(&volume, &create.project).await {
                        Ok(target) => {
                            volumes.insert(name.clone(), target);
                        }
                        // It needs the same right whether or not it exists.
                        Err(problem) if problem.code == ProblemCode::NotFound => {}
                        Err(problem) => return Err(problem),
                    }
                }
            }
        }
        if !images.is_empty() {
            for image in storage.images(self.principal()?).await? {
                let size = GiB(image.status.virtual_size.div_ceil(1 << 30));
                let digest = ImageRef::Digest(image.spec.sha256);
                for name in [ImageRef::Name(image.metadata.name), digest] {
                    images.entry(name).and_modify(|known| *known = size);
                }
            }
            let unknown = images.values().any(|size| *size == GiB(0));
            // Only a grant limits sizes. Everybody else is limited by what the node has.
            if unknown && self.guest()?.is_some() && self.may_use_images(spec)? {
                let detail = "this node does not know the image, so give the disk a size";
                return Err(Problem::new(ProblemCode::Unprocessable, detail));
            }
        }
        let nodes = self.deps().late.fleet()?.node_facts();
        Needs::of(&Ask {
            create,
            spec,
            me: self.me(),
            nodes: &nodes,
            candidates,
            image_sizes: &images,
            volumes: &volumes,
        })
    }

    /// Whether a guest's grant has all the images, so that it may hear about them.
    fn may_use_images(&self, spec: &VmSpec) -> Result<bool, Problem> {
        let roster = self.roster()?;
        let allowed = self.guest()?.and_then(|who| {
            let (_, grant) = grant_of(&self.context(&roster), who, None).ok()?;
            Some(&grant.entry.spec.ceilings.images)
        });
        Ok(allowed.is_some_and(|allowed| spec.image_names().all(|name| allowed.contains(name))))
    }

    pub(super) async fn completed(&self, create: &CreateVm) -> Result<Completed, Problem> {
        let (roster, by) = (self.roster()?, self.principal()?);
        let (context, spec, project) = (self.context(&roster), &create.spec, &create.project);
        let (placement, manager) = (self.deps().late.placement()?, self.manager()?);
        let is_made = async {
            match create.id {
                Some(vm) => placement.may_have_made(vm, project).await,
                None => Ok(false),
            }
        };
        settings::complete_or_find(&context, by, manager.as_ref(), spec, project, is_made).await
    }

    /// The same for a request to make the VM. Whoever repeats one wants to know what became of it, and
    /// another default can have been in force when it made its VM.
    async fn needs_to_make(
        &self,
        create: &CreateVm,
        completed: &Completed,
        candidates: &[NodeId],
    ) -> Result<Needs, Problem> {
        let mut needs = self.needs(create, &completed.spec, candidates).await?;
        let new = Target::new_vm(create.project.clone(), self.me());
        let Some(vm) = create.id.filter(|_| completed.stays_by_default()) else {
            return Ok(needs);
        };
        if self.guest()?.is_some() || self.has(Privilege::VmPersist, &new) {
            return Ok(needs);
        }
        let placement = self.deps().late.placement()?;
        // Most requests are new, so if nobody knows, the right is what the caller has to hear.
        if let Ok(true) = placement.may_have_made(vm, &create.project).await {
            needs.uses = needs.uses.if_made();
        }
        Ok(needs)
    }

    /// What the caller needs before anybody has said where the VM could run.
    async fn needs_anywhere(&self, create: &CreateVm) -> Result<Needs, Problem> {
        let mut unpinned = create.clone();
        for (name, digest) in self.known_pins(&create.spec)? {
            unpinned.pins.entry(name).or_insert(digest);
        }
        let completed = self.completed(create).await?;
        let candidates = self.eligible(&create.spec)?;
        self.needs_to_make(&unpinned, &completed, &candidates).await
    }

    /// Asks where the VM could run and what its images mean. That needs no more than the create
    /// itself, but it is an operation of its own.
    async fn plan_for(&self, create: &CreateVm) -> Result<PlanReply, Problem> {
        let needs = self.needs_anywhere(create).await?;
        let target = Target::new_vm(create.project.clone(), self.me());
        let spec = ops::PLACEMENT_PLAN.spec;
        let permit = self.permit_for(spec, &target, &needs).await?;
        let mut request = PlanRequest {
            id: create.id,
            project: create.project.clone(),
            spec: create.spec.clone(),
        };
        let placement = self.deps().late.placement()?;
        if self.guest()?.is_none() {
            return placement.plan(&permit, request, self.manager()?).await;
        }
        // Placement knows nothing of grants, and what it says must not tell a guest of other nodes.
        let eligible = self.eligible(&create.spec)?;
        if eligible.is_empty() {
            return Ok(PlanReply {
                decision: Decision::default(),
                pins: BTreeMap::new(),
                lifetime: None,
            });
        }
        let roster = self.roster()?;
        let others = roster.nodes().filter(|node| !eligible.contains(&node.id));
        let not_on = &mut request.spec.placement.require.not_on;
        not_on.extend(others.map(|node| node.name.clone()));
        let plan = placement.plan(&permit, request, None).await;
        let mut plan = plan.map_err(|problem| Problem {
            hint: None,
            ..problem
        })?;
        let rejected = &mut plan.decision.rejected;
        rejected.retain(|node| eligible.contains(&node.node));
        Ok(plan)
    }

    /// Sets capacity aside for a guest that wants a VM. Only the home node knows whether there is any
    /// and whether the guest's parent passed the grant on. Until it has agreed, no other node is
    /// asked, and the guest hears nothing about them.
    async fn borrow(&self, create: &CreateVm, who: &WorkloadId) -> Result<Borrowed, Problem> {
        let needs = self.needs_anywhere(create).await?;
        let target = Target::new_vm(create.project.clone(), self.me());
        self.screen_with(&target, &needs).await?;
        let workload = self.deps().late.workload()?;
        let lease = workload.lease(who, None, &needs.demand).await?;
        let child = lease.peek_unverified()?.child;
        Ok(Borrowed { lease, child })
    }

    /// For capacity that no VM will use. The home node also finds out by itself after a while.
    async fn give_back(&self, child: VmId) {
        let given = async { self.deps().late.workload()?.release(child).await };
        if let Err(problem) = given.await {
            tracing::warn!(vm = %child, detail = %problem.detail, "cannot give a lease back");
        }
    }

    /// Lets the node that will run the VM check who asked for it.
    fn evidence(
        &self,
        body: &[u8],
        nodes: Vec<NodeId>,
        lease: Option<Signed<Lease>>,
    ) -> Result<CallerEvidence, Problem> {
        let caller = self.caller()?;
        if let Some(proof) = caller.proof.clone() {
            return Ok(CallerEvidence {
                proof,
                headers: self.covered_headers()?,
                lease,
            });
        }
        let on_behalf = caller.channel();
        let on_behalf = on_behalf.ok_or_else(|| {
            let detail = "a service creates VMs only if the manifest of its node declares them";
            Problem::new(ProblemCode::Forbidden, detail)
        })?;
        let now = self.deps().clock.now();
        let headers = self.covered_headers()?;
        let covered: Vec<_> = (headers.iter())
            .map(|(name, value)| (name.as_str(), value.as_bytes()))
            .collect();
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
            headers: headers_digest(&covered),
            body: BodyDigest::Blake3(Blake3::of(body)),
            nonce: rand::random(),
            iat: now,
            exp: UnixMillis(now.0.saturating_add(MAX_PROOF_LIFETIME.0)),
        };
        let proof = Signed::sign(&proof, &*self.deps().node.signer)
            .map_err(|error| Problem::new(ProblemCode::Internal, error.to_string()))?;
        Ok(CallerEvidence {
            proof,
            headers,
            lease,
        })
    }
}

async fn place(call: Call, create: CreateVm) -> Result<VmCreated, Problem> {
    let target = Target::new_vm(create.project.clone(), call.me());
    let guest = call.guest()?.cloned();
    if guest.is_none() {
        call.screen(&target).await?;
    }
    let manager = call.manager()?;
    if guest.is_some() && manager.is_some() {
        // The name of a managed VM leads to that VM, whoever made it.
        return Err(invalid("a guest cannot be a manager"));
    }
    match &call.caller()?.allows {
        Some(allows) => place_signed(&call, create, allows, &target).await,
        None => place_unsigned(&call, create, guest.as_ref(), &target).await,
    }
}

impl Call {
    async fn create(
        &self,
        permit: &Permit,
        create: CreateVm,
        body: Vec<u8>,
        evidence: CallerEvidence,
    ) -> Result<VmCreated, Problem> {
        let target = permit.target();
        let project = target.project.as_ref();
        let roster = self.roster()?;
        let known = &roster.policy().projects;
        if let Some(project) = project.filter(|name| !known.contains_key(*name)) {
            return Err(unknown(project));
        }
        let asked = create.id.map(|id| id.to_string());
        let manager = self.manager()?;
        let placement = self.deps().late.placement()?;
        let (labels, spec) = (create.labels.clone(), create.spec.clone());
        let created = placement.create(permit, create, body, evidence, manager);
        let created = created.await?;
        if self.guest()?.is_some() {
            return Ok(created);
        }
        // A manager that asks again gets the VM that it made before.
        let is_new = asked.as_ref() == Some(&created.vm.metadata.id);
        if !is_new && !self.has(Privilege::VmRead, target) {
            let detail = "the manager has a VM of this name, which the caller may not read";
            let denied = Denied::new(DenyCode::NoRole, detail);
            return Err(self.deny(target, denied).await?);
        }
        Ok(self.made(target, created, labels, spec))
    }

    /// The answer to whoever made a VM. A repeated request gets the VM as it is by now, and nobody
    /// here can tell which request is the first, so each answer has only what the caller may read.
    pub fn made(
        &self,
        target: &Target,
        created: VmCreated,
        labels: Labels,
        spec: VmSpec,
    ) -> VmCreated {
        let VmCreated { vm, operation } = created;
        let vm = if self.has(Privilege::VmRead, target) {
            redacted(self, vm, target)
        } else {
            vm.as_asked(labels, spec)
        };
        VmCreated { vm, operation }
    }
}

/// The signature covers the body as it came, so nothing in it can be filled in here.
async fn place_signed(
    call: &Call,
    create: CreateVm,
    allows: &RequestTarget,
    target: &Target,
) -> Result<VmCreated, Problem> {
    if create.id.is_none() {
        return Err(invalid("a signed create has to choose the id of the VM"));
    }
    let RequestTarget::Place { nodes, .. } = allows else {
        return Err(invalid("the proof names no nodes that may run the VM"));
    };
    let completed = call.completed(&create).await?;
    let needs = call.needs_to_make(&create, &completed, nodes).await?;
    let permit = call.permit_with(target, &needs).await?;
    let evidence = call.evidence(&call.body, nodes.clone(), None)?;
    call.create(&permit, create, call.body.to_vec(), evidence)
        .await
}

/// This node signs for the caller, so it also does what a client would do first.
async fn place_unsigned(
    call: &Call,
    mut create: CreateVm,
    guest: Option<&WorkloadId>,
    target: &Target,
) -> Result<VmCreated, Problem> {
    let Some(who) = guest else {
        let vm = (create.id).unwrap_or_else(|| VmId::new(call.deps().clock.now(), rand::random()));
        let (permit, evidence, body) = signed_here(call, &mut create, vm, None, target).await?;
        return call.create(&permit, create, body, evidence).await;
    };
    if create.id.is_some() {
        return Err(invalid("a guest cannot choose the id of a VM"));
    }
    let Borrowed { lease, child } = call.borrow(&create, who).await?;
    match signed_here(call, &mut create, child, Some(lease), target).await {
        // Whoever places the VM gives the lease back if that fails.
        Ok((permit, evidence, body)) => call.create(&permit, create, body, evidence).await,
        Err(problem) => {
            call.give_back(child).await;
            Err(problem)
        }
    }
}

/// Finds nodes for the VM, and decides and signs for exactly those.
async fn signed_here(
    call: &Call,
    create: &mut CreateVm,
    vm: VmId,
    lease: Option<Signed<Lease>>,
    target: &Target,
) -> Result<(Permit, CallerEvidence, Vec<u8>), Problem> {
    let plan = call.plan_for(create).await?;
    if plan.decision.chosen.is_empty() {
        return Err(Problem::no_candidate(&plan.decision));
    }
    let candidates: Vec<_> = plan.decision.chosen.iter().map(|node| node.node).collect();
    // The caller may have fixed some of them.
    for (name, digest) in &plan.pins {
        create.pins.entry(name.clone()).or_insert(*digest);
    }
    create.id = Some(vm);
    let completed = call.completed(create).await?;
    let needs = call.needs_to_make(create, &completed, &candidates).await?;
    let permit = call.permit_with(target, &needs).await?;
    let body = serde_json::to_vec(create).map_err(internal)?;
    let evidence = call.evidence(&body, candidates, lease)?;
    Ok((permit, evidence, body))
}

async fn plan(
    call: Call,
    _: NoPath,
    _: NoQuery,
    request: PlanRequest,
) -> Result<PlanReply, Problem> {
    if call.guest()?.is_none() {
        // What is wrong with the spec can be a limit of the project.
        let target = Target::new_vm(request.project.clone(), call.me());
        call.screen(&target).await?;
    } else if request.id.is_some() {
        return Err(invalid("a guest cannot choose the id of a VM"));
    }
    let create = CreateVm {
        id: request.id,
        name: Name::root_disk(),
        project: request.project,
        labels: Labels::default(),
        spec: request.spec,
        pins: BTreeMap::new(),
    };
    let Some(who) = call.guest()? else {
        return call.plan_for(&create).await;
    };
    let Borrowed { child, .. } = call.borrow(&create, who).await?;
    let planned = call.plan_for(&create).await;
    call.give_back(child).await;
    planned
}
