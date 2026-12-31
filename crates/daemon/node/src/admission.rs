use std::collections::BTreeMap;

use async_trait::async_trait;
use roost_api::{
    CreateVm, DesiredPower, EventAction, ImageState, Problem, ProblemCode, Validate, VmCreated,
    Volume, ops,
};
use roost_auth::{
    BodyDigest, Denied, DenyCode, KeyDirectory, Lease, OwnerChain, Permit, PolicyKind, Principal,
    Privilege, Signed, SignerId, Target, VerifyError,
};
use roost_fleet_core::{
    AdvertFacts, CommitReply, NodeAdvert, OutcomeReply, PoolFacts, QuoteReply, QuoteRequest,
    RESERVATION_TTL, Refusal, RefusalClass, Reservation, ReserveReply, ReserveRequest, Roster,
    VmRecord, requirements,
};
use roost_node_core::{Demand, Held, LedgerError, LedgerState};
use roost_ops::VmOp;
use roost_service::{
    Admission, Ask, Needs, failpoint,
    projects::{check_project, hear_of_project, unknown},
    settings,
};
use roost_spec::{CompleteSpec, DiskSource, ImageRef, RunStrategy, VmSpec};
use roost_store::{Expect, StoreError, Tx};
use roost_types::{
    Blake3, Epoch, FleetId, GiB, Labels, Millis, Name, ReservationId, Sha256, UniqueName,
    UnixMillis, VmId, VolumeRef,
};

use crate::{
    Handle, Node, asked_by,
    definition::Existing,
    internal,
    limits::PartOf,
    operations::{Change, event},
    origin,
    records::{
        Base, Definition, OperationRow, Tombstone, VmRow, addresses, capacity, recorded_hash,
        wanted_ports,
    },
};

/// How far the time in the id of a new VM may be from this node's clock.
const FRESH: Millis = Millis(10 * 60 * 1_000);

/// A create that has its capacity and waits for the commit.
pub struct Pending {
    row: Box<VmRow>,
}

/// Who answers for a new VM, and where it belongs.
struct Ownership {
    chain: OwnerChain,
    /// None if nothing has the name.
    project: Option<UniqueName>,
    /// What the home node set aside, if a guest asks.
    lease: Option<Lease>,
}

/// Without a row if the same request is being stored already.
type NewHold = (ReservationId, Option<Box<VmRow>>);

/// What a new VM is to be, apart from what the ledger decides.
pub struct NewVm {
    pub id: VmId,
    pub name: Name,
    pub project: UniqueName,
    pub definition: Definition,
    pub asked_by: String,
    pub body: Blake3,
}

const STALE_ID: &str = "the id of a new VM has to be made at the time of the request";

pub fn sign<T: roost_auth::SignedPayload>(node: &Node, payload: &T) -> Result<Signed<T>, Problem> {
    Signed::sign(payload, &*node.deps.node.signer).map_err(|error| internal(error.to_string()))
}

fn initial_power(strategy: RunStrategy) -> DesiredPower {
    match strategy {
        RunStrategy::Always | RunStrategy::RerunOnFailure => DesiredPower::Running,
        RunStrategy::Manual | RunStrategy::Halted => DesiredPower::Stopped,
    }
}

fn refuse(class: RefusalClass, reason: impl Into<String>, field: Option<&str>) -> Refusal {
    Refusal {
        class,
        reason: reason.into(),
        field: field.map(str::to_owned),
        unsupported: Vec::new(),
    }
}

/// Another node may have another backend, so it is a refusal and no error.
fn unsupported(problem: Problem) -> Refusal {
    Refusal {
        unsupported: problem.fields,
        ..refuse(RefusalClass::Unsupported, problem.detail, None)
    }
}

/// What the caller signed.
///
/// The node that took the request has checked it. If this one finds a mistake, it is the older of
/// the two, and what it does not know is something that it cannot do.
fn asked_for(request: &ReserveRequest) -> Result<Result<CreateVm, Refusal>, Problem> {
    let body = &request.create.0;
    let proof = request.evidence.proof.peek_unverified()?;
    if proof.body != BodyDigest::Blake3(Blake3::of(body)) {
        return Err(VerifyError::Mismatch("body").into());
    }
    let create = serde_json::from_slice::<CreateVm>(body);
    let version = env!("CARGO_PKG_VERSION");
    let create = create.map_err(|error| {
        let reason = format!("roost {version} on this node does not know the request: {error}");
        refuse(RefusalClass::Unsupported, reason, None)
    });
    Ok(create.and_then(|create| match create.validate() {
        Ok(()) => Ok(create),
        Err(fields) => Err(unsupported(Problem::unsupported(fields))),
    }))
}

impl Node {
    /// The record of a VM for the fleet that the node is in now. It may have moved since, also to
    /// another fleet and back, and its project has another id there.
    pub fn signed(&self, row: &VmRow) -> Result<Signed<VmRecord>, Problem> {
        let fleet = self.fleet()?;
        let record = row.signed.peek_unverified()?;
        if record.fleet == fleet && record.project == row.project {
            return Ok(row.signed.clone());
        }
        let project = row.project.clone();
        sign(
            self,
            &VmRecord {
                fleet,
                project,
                ..record
            },
        )
    }
}

/// Whether an id is new here.
pub enum IdState {
    Known(Box<VmRow>),
    /// Of a VM that is gone.
    Buried,
    New,
}

impl Node {
    /// The node itself, for questions that no user asks.
    pub fn itself(&self) -> Principal {
        let node = self.deps.node.id;
        Principal::Node { node }
    }

    pub fn fleet(&self) -> Result<FleetId, Problem> {
        Ok(self.deps.late.fleet()?.roster().fleet_id())
    }

    pub async fn id_state(&self, vm: VmId) -> Result<IdState, Problem> {
        let key = vm.to_string();
        let state = self.deps.store.read(move |tx| {
            Ok(match tx.get::<VmRow>(&key)? {
                Some(stored) => IdState::Known(Box::new(stored.record)),
                None if roost_service::moving::current(tx, vm)?.is_some() => IdState::Buried,
                None if tx.get::<Tombstone>(&key)?.is_some() => IdState::Buried,
                None => IdState::New,
            })
        });
        Ok(state.await?)
    }

    /// Whether the same caller already made this VM with the same request. Any other use of a known
    /// id is refused, and so is a new id that was not made just now.
    pub async fn is_retry(&self, vm: VmId, asked_by: &str, body: Blake3) -> Result<bool, Problem> {
        match self.id_state(vm).await? {
            IdState::Known(row) if row.asked_by == asked_by && row.body == body => Ok(true),
            IdState::Known(_) | IdState::Buried => Err(StoreError::Exists.into()),
            IdState::New if self.is_fresh(vm) => Ok(false),
            IdState::New => Err(Problem::new(ProblemCode::Invalid, STALE_ID)),
        }
    }

    pub fn is_fresh(&self, vm: VmId) -> bool {
        vm.is_fresh(self.deps.clock.now(), FRESH)
    }

    /// A guest's VM belongs below the guest, in the project of the grant. Everybody else answers for
    /// it themselves.
    fn ownership(
        &self,
        permit: &Permit,
        request: &ReserveRequest,
        create: &CreateVm,
    ) -> Result<Ownership, Problem> {
        let me = self.deps.node.id;
        let fleet = self.deps.late.fleet()?;
        let principal = permit
            .principal()
            .ok_or_else(|| internal("nobody asks for this VM"))?;
        // The node of a guest fills in the id from the lease, after it refused one of the guest's own.
        if create.id.is_some_and(|id| id != request.vm) {
            let detail = "the request is for another VM";
            return Err(Problem::new(ProblemCode::Forbidden, detail));
        }
        let Principal::Workload(who) = principal else {
            if create.spec.delegate.is_some() {
                return Err(Problem::not_implemented(
                    "giving rights to a VM with its spec",
                ));
            }
            let creator = principal.creator(fleet.roster().policy());
            let creator = creator.ok_or_else(|| {
                Problem::new(ProblemCode::Forbidden, "nobody would answer for the VM")
            })?;
            return Ok(Ownership {
                chain: OwnerChain::new(creator, request.vm, me),
                project: (fleet.roster().policy()).unique(PolicyKind::Project, &create.project),
                lease: None,
            });
        };
        let lease = self.check_lease(request)?;
        if (&lease.chain, lease.child) != (&who.chain, request.vm) {
            return Err(VerifyError::Mismatch("lease").into());
        }
        let chain = lease.child_chain(me);
        Ok(Ownership {
            chain: chain
                .map_err(|error| Problem::new(ProblemCode::Forbidden, error.to_string()))?,
            project: Some(lease.project.clone()),
            lease: Some(lease),
        })
    }

    /// Whether the VM of a guest is no more than the home node set aside.
    async fn check_demand(
        &self,
        lease: &Lease,
        create: &CreateVm,
        spec: &CompleteSpec,
    ) -> Result<(), Problem> {
        let me = self.deps.node.id;
        let needs = Needs::of(&Ask {
            create,
            spec,
            me,
            nodes: &self.deps.late.fleet()?.node_facts(),
            candidates: &[me],
            image_sizes: &self.sizes_by_name(create).await?,
            volumes: &BTreeMap::new(),
        })?;
        lease.admits(&needs.demand, &me, self.deps.clock.now())?;
        Ok(())
    }

    fn check_lease(&self, request: &ReserveRequest) -> Result<Lease, Problem> {
        let roster = self.deps.late.fleet()?.roster();
        let lease = request.evidence.lease.as_ref();
        let lease = lease.ok_or(VerifyError::Mismatch("lease"))?;
        let home = roster.key(&SignerId::Node(roster.home()));
        let home = home.ok_or(VerifyError::UnknownSigner)?;
        let lease = lease.verify(&home.key)?.into_inner();
        if lease.fleet != roster.fleet_id() {
            return Err(VerifyError::WrongFleet.into());
        }
        // The grant may have been deleted since, and another one written under its name.
        let grant = roster.policy().find(PolicyKind::Grant, &lease.grant);
        grant.map_err(|error| Denied::new(DenyCode::NoGrant, error.to_string()))?;
        Ok(lease)
    }

    /// How large the images are that the request names, if they are here.
    async fn sizes_by_name(&self, create: &CreateVm) -> Result<BTreeMap<ImageRef, GiB>, Problem> {
        if create.spec.image_names().next().is_none() {
            return Ok(BTreeMap::new());
        }
        let images = self.image_sizes().await?;
        let names = create.spec.image_names();
        Ok(names
            .filter_map(|name| {
                let size = images.get(create.pins.get(name)?)?;
                Some((ImageRef::Name(name.clone()), *size))
            })
            .collect())
    }

    /// The volumes that a spec names, which nobody else may be using.
    pub async fn existing_volumes(
        &self,
        spec: &VmSpec,
        project: &UniqueName,
        user: Option<VmId>,
    ) -> Result<BTreeMap<Name, Existing>, Problem> {
        let named: Vec<_> = (spec.disks.iter())
            .filter_map(|(disk, spec)| match &spec.source {
                DiskSource::Volume(volume) => Some((disk, volume.clone())),
                _ => None,
            })
            .collect();
        if named.is_empty() {
            return Ok(BTreeMap::new());
        }
        let storage = self.deps.late.storage()?;
        let volumes = storage.volumes(&self.itself()).await?;
        let roster = self.deps.late.fleet()?.roster();
        let is_there = roster.policy().has(PolicyKind::Project, project);
        let mut found = BTreeMap::new();
        for (disk, name) in named {
            let mut volumes = volumes.iter();
            // The caller has the right to use the volume of the project that has the name now, which
            // says nothing about one that an earlier project left behind.
            let may_attach = |volume: &Volume| is_there || volume.status.attached_to == user;
            let volume = volumes.find(|volume| {
                let is_meant = (volume.metadata.project_id, &volume.metadata.name)
                    == (Some(project.id), &name);
                is_meant && may_attach(volume)
            });
            let volume = volume.ok_or_else(|| {
                let detail = format!("the disk {disk} needs the volume {name}, which is not here");
                Problem::new(ProblemCode::NotFound, detail)
            })?;
            if volume.status.attached_to.is_some() && volume.status.attached_to != user {
                let volume = VolumeRef::Name(name);
                let detail = format!("the volume {volume} belongs to another VM");
                return Err(Problem::new(ProblemCode::Conflict, detail));
            }
            let base = storage.volume_base(volume.status.id).await?;
            let existing = Existing {
                id: volume.status.id,
                size: volume.spec.size,
                base: base.map(|base| Base {
                    digest: base.digest,
                    format: Some(base.format),
                }),
            };
            found.insert(name, existing);
        }
        Ok(found)
    }

    /// Whether the pools really have the space, whatever the ledger thinks: other files use it too.
    pub async fn check_storage(&self, spec: &CompleteSpec) -> Result<Result<(), Refusal>, Problem> {
        self.check_pools(requirements(spec, &BTreeMap::new()).storage)
            .await
    }

    /// The same for volumes of these sizes.
    pub async fn check_pools(
        &self,
        wanted: BTreeMap<Name, GiB>,
    ) -> Result<Result<(), Refusal>, Problem> {
        let refusals = self.pool_refusals(wanted).await?;
        Ok(refusals.into_iter().next().map_or(Ok(()), Err))
    }

    pub async fn pool_refusals(
        &self,
        wanted: BTreeMap<Name, GiB>,
    ) -> Result<Vec<Refusal>, Problem> {
        let mut refusals = Vec::new();
        if wanted.is_empty() {
            return Ok(refusals);
        }
        let pools = self.storage().await?;
        for (pool, size) in wanted {
            let reason = match pools.get(&pool) {
                Some(Ok(free)) if *free >= size => continue,
                Some(Ok(free)) => {
                    format!("{free} GiB are free in the storage pool {pool}, and {size} are needed")
                }
                Some(Err(problem)) => {
                    let why = &problem.detail;
                    format!("the storage pool {pool} cannot be used now: {why}")
                }
                None => format!("there is no storage pool {pool}"),
            };
            refusals.push(refuse(RefusalClass::Capacity, reason, None));
        }
        Ok(refusals)
    }

    /// The answer to a request whose id was used before. It says nothing about the VM of somebody else.
    async fn used(
        &self,
        vm: VmId,
        asked_by: &str,
        body: Blake3,
    ) -> Result<Option<ReserveReply>, Problem> {
        Ok(match self.id_state(vm).await? {
            IdState::Known(row) if (row.asked_by.as_str(), row.body) == (asked_by, body) => {
                Some(ReserveReply::Existing(self.signed(&row)?))
            }
            IdState::Known(_) | IdState::Buried => Some(ReserveReply::Conflict),
            IdState::New => None,
        })
    }

    /// The answer to a commit if an earlier one of the same reservation has made the VM.
    async fn made(&self, vm: VmId) -> Result<Option<CommitReply>, Problem> {
        match self.id_state(vm).await? {
            IdState::Known(row) => Ok(Some(CommitReply::Committed(self.signed(&row)?))),
            // `Expired` or a refusal would say that nothing was made, and then another node could be
            // asked.
            IdState::Buried => Err(gone(vm)),
            IdState::New => Ok(None),
        }
    }

    /// What holds for new VMs may have changed since somebody decided whether the caller may have
    /// this one, and then it can be persistent now and was not then.
    pub fn check_persistent(
        &self,
        permit: &Permit,
        project: &Name,
        spec: &CompleteSpec,
    ) -> Result<(), Denied> {
        if spec.lifetime().is_ephemeral() {
            return Ok(());
        }
        let vm = Target::new_vm(project.clone(), self.deps.node.id);
        permit
            .require_use(Privilege::VmPersist, &vm)
            .map_err(|denied| {
                let detail = "a VM that stays until somebody deletes it takes vm.persist, and one that \
                              is deleted after a time does not";
                Denied::new(denied.code, detail)
            })
    }

    async fn hold_new(
        &self,
        permit: &Permit,
        request: ReserveRequest,
        create: CreateVm,
        owner: Ownership,
        asked_by: String,
    ) -> Result<ReserveReply, Problem> {
        let Ownership {
            chain,
            project,
            lease,
        } = owner;
        let vm = request.vm;
        let body = Blake3::of(&request.create.0);
        if !self.is_fresh(vm) {
            let refusal = refuse(RefusalClass::Invalid, STALE_ID, Some("id"));
            return Ok(ReserveReply::Refuse(refusal));
        }
        // The rights were checked for this one, and not for another that has the name after the news.
        let Some(project) = project else {
            let refusal = no_project(unknown(&create.project).into())?;
            return Ok(ReserveReply::Refuse(refusal));
        };
        hear_of_project(&self.deps, &project.name).await?;
        let (here, now) = (settings::Here::now(&self.deps)?, self.deps.clock.now());
        let asker = settings::asker(lease.as_ref(), request.manager.as_ref());
        // Once, so that the VM is the one that was compared with the lease.
        let levels = here.levels(&project.name);
        let completed = settings::complete_to_run(&create.spec, asker, &levels)?;
        if let Err(denied) = self.check_persistent(permit, &project.name, &completed.spec) {
            // Another node may have a limit under which the VM does not stay.
            let refusal = refuse(RefusalClass::Policy, denied.detail, Some("persistent"));
            return Ok(ReserveReply::Refuse(refusal));
        }
        let initial = initial_power(completed.spec.run_strategy());
        let completed = completed
            .for_image_host(self.platform.offers(), None)
            .unwrap_or(completed);
        if let Some(lease) = &lease {
            self.check_demand(lease, &create, &completed.spec).await?;
        }
        let (wanted, roster) = (project.clone(), here.roster.clone());
        let check = move |tx: &Tx<'_>| check_project(tx, roster.policy(), &wanted, now);
        if let Err(error) = self.deps.store.read(check).await {
            return no_project(error).map(ReserveReply::Refuse);
        }
        let is_named = |other: &VmRow| other.is_named(&project, &create.name);
        if self.rows().await?.iter().any(|row| is_named(&row.record)) {
            return Ok(ReserveReply::Conflict);
        }
        if let Err(refusal) = self.check_storage(&completed.spec).await? {
            return Ok(ReserveReply::Refuse(refusal));
        }
        let volumes = self.existing_volumes(&create.spec, &project, None).await?;
        let mut definition = self.define(completed, None, None, create.pins, &volumes)?;
        self.keep_cards(None, &mut definition).await?;
        let over = self.over_limit(None, &definition, &levels).await?;
        if !over.is_empty() {
            return Err(Problem::unsupported(over));
        }
        let part = self.part_of(&mut definition, &levels).await?;
        let new = NewVm {
            id: vm,
            name: create.name.clone(),
            project: project.clone(),
            definition,
            asked_by,
            body,
        };

        self.forget_lapsed();
        let named = |(other, pending): (&VmId, &Pending)| *other != vm && is_named(&pending.row);
        if self.state().pending.iter().any(named) {
            return Ok(ReserveReply::Conflict);
        }
        let (id, row) = match self.hold(new, chain, &part)? {
            Ok(held) => held,
            Err(LedgerError::Taken) => return Ok(ReserveReply::Conflict),
            Err(error) => return Ok(ReserveReply::Refuse(Refusal::from(error))),
        };
        if let Some(mut row) = row {
            // A host may need manual restarts even when the create asks for an initial boot.
            row.desired_power = initial;
            row.labels = create.labels;
            row.manager = request.manager;
            row.evidence = Some(request.evidence);
            self.state().pending.insert(vm, Pending { row });
        }
        failpoint!("create.after_reserve");
        let reservation = Reservation {
            fleet: self.fleet()?,
            id,
            vm,
            node: self.deps.node.id,
            epoch: Epoch(1),
            body,
            ttl: RESERVATION_TTL,
        };
        Ok(ReserveReply::Reserved(sign(self, &reservation)?))
    }

    /// Holds capacity and ports, and makes the record. Whoever stores it has to commit in the
    /// ledger as well.
    pub fn hold(
        &self,
        mut new: NewVm,
        chain: OwnerChain,
        part: &PartOf,
    ) -> Result<Result<NewHold, LedgerError>, Problem> {
        let (vm, definition) = (new.id, &new.definition);
        let abi = self.check_hardware(vm, &new.name, definition, None)?;
        let demand = Demand {
            capacity: capacity(&definition.spec, &definition.disks),
            ports: wanted_ports(&definition.spec),
            project: new.project.name.clone(),
            share: part.share,
            most: part.most,
        };
        new.definition.abi = Some(abi);
        let held = {
            let ledger = &mut self.state().ledger;
            self.follow_owner(ledger);
            ledger.reserve(
                vm,
                origin(&new.asked_by, &new.body),
                ReservationId::new(self.deps.clock.now(), rand::random()),
                &demand,
                self.deps.clock.monotonic(),
                RESERVATION_TTL,
            )
        };
        let Held { state, ports } = match held {
            Ok(held) => held,
            Err(error) => return Ok(Err(error)),
        };
        let id = match state {
            // Not the new id if the first answer to the same request got lost.
            LedgerState::Reserved { id, .. } => id,
            LedgerState::Committed => {
                // A commit is being stored. The caller finds out about it when it commits again.
                let id = self.state().ledger.reservation(&vm);
                return Ok(id.map(|id| (id, None)).ok_or(LedgerError::Taken));
            }
        };
        let ports = self.settle_ports(vm, &new.definition.spec, ports);
        let row = ports.and_then(|ports| {
            new.definition.forwards = addresses(&ports);
            self.new_row(new, chain, id)
        });
        match row {
            Ok(row) => Ok(Ok((id, Some(Box::new(row))))),
            Err(problem) => {
                self.state().ledger.release(&vm);
                Err(problem)
            }
        }
    }

    fn new_row(
        &self,
        new: NewVm,
        chain: OwnerChain,
        reservation: ReservationId,
    ) -> Result<VmRow, Problem> {
        let NewVm {
            id,
            name,
            project,
            definition,
            asked_by,
            body,
        } = new;
        let created_at = self.deps.clock.now();
        let digest_key = rand::random();
        let record = VmRecord {
            fleet: self.fleet()?,
            vm: id,
            node: self.deps.node.id,
            epoch: Epoch(1),
            name: name.clone(),
            project: project.clone(),
            spec_hash: recorded_hash(&digest_key, &definition.spec),
            chain: chain.clone(),
            reservation,
            at: created_at,
            hand_overs: Vec::new(),
        };
        Ok(VmRow {
            snapshots: BTreeMap::new(),
            id,
            name,
            project,
            labels: Labels::default(),
            manager: None,
            launches: definition.launch.0,
            running: None,
            desired_power: initial_power(definition.spec.run_strategy()),
            created_at,
            signed: sign(self, &record)?,
            chain,
            asked_by,
            body,
            digest_key,
            evidence: None,
            unused: Vec::new(),
            drop: Vec::new(),
            last_run: None,
            ran: None,
            last_stop: None,
            idled: None,
            inherited: None,
            had_agent: None,
            agent_user: None,
            must_claim: false,
            failure: None,
            lock: None,
            definition,
        })
    }

    /// What this node knows about its images, for others that look for one.
    async fn local_images(&self) -> BTreeMap<Name, Sha256> {
        let images = match self.deps.late.storage() {
            Ok(storage) => storage.images(&self.itself()).await.unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        let ready = images
            .into_iter()
            .filter(|image| image.status.state == ImageState::Ready);
        ready
            .map(|image| (image.metadata.name, image.spec.sha256))
            .collect()
    }
}

/// The refusal of a VM whose project is not there, or any other error.
fn no_project(error: StoreError) -> Result<Refusal, Problem> {
    let StoreError::Refused(problem) = error else {
        return Err(error.into());
    };
    // Another node may have heard already that the project is there, or that it stays.
    Ok(refuse(
        RefusalClass::Policy,
        problem.detail,
        Some("project"),
    ))
}

/// Fails if another VM of the project has the name, or if the project takes nothing new.
pub fn store_new(
    tx: &mut Tx<'_>,
    roster: &Roster,
    now: UnixMillis,
    row: &VmRow,
    operation: &OperationRow,
) -> Result<(), StoreError> {
    if roost_service::moving::current(tx, row.id)?.is_some() {
        return Err(StoreError::Exists);
    }
    check_project(tx, roster.policy(), &row.project, now)?;
    crate::moving::check_incoming(tx, row)?;
    let (others, _) = tx.list_readable::<VmRow>()?;
    if (others.iter()).any(|other| other.record.is_named(&row.project, &row.name)) {
        return Err(StoreError::Exists);
    }
    tx.put(row, Expect::Absent)?;
    tx.put(operation, Expect::Absent)?;
    tx.append_event(event(row, row.created_at, EventAction::Created, "created"))?;
    Ok(())
}

impl Node {
    /// Whether a VM that is about to be made here will have the name.
    pub fn is_promised(&self, project: &UniqueName, name: &Name) -> bool {
        let state = self.state();
        let mut pending = state.pending.values();
        pending.any(|pending| pending.row.is_named(project, name))
    }
}

#[async_trait]
impl Admission for Handle {
    async fn advert(&self) -> Result<Signed<NodeAdvert>, Problem> {
        let storage = self.storage().await?.into_iter();
        let mut storage: BTreeMap<_, _> = storage
            .filter_map(|(name, free)| Some((name, free.ok()?)))
            .collect();
        let image_names = self.local_images().await;
        let fleet = self.fleet()?;
        let max = self.memory_for_vms()?;
        let offers = self
            .platform
            .offers()
            .cloned()
            .map(|mut offer| {
                offer.limits.max_memory = offer.limits.max_memory.min(max);
                offer
            })
            .collect();
        let now = self.deps.clock.now();
        let advert = {
            let mut state = self.state();
            state.last_advert = now.0.max(state.last_advert + 1);
            self.follow_owner(&mut state.ledger);
            let mut free = state.ledger.free(self.deps.clock.monotonic());
            // The ledger knows how much VMs may still write, and the host how much others have written.
            if let Some(default) = storage.get_mut(&Name::default_storage()) {
                free.disk = free.disk.min(*default);
                *default = free.disk;
            }
            let pools = storage.into_iter();
            let facts = AdvertFacts {
                host_arch: Some(self.platform.arch),
                host_os: Some(std::env::consts::OS.to_owned()),
                version: env!("CARGO_PKG_VERSION").into(),
                capacity: state.ledger.capacity(),
                free,
                machine: Some(self.platform.machine),
                storage: pools
                    .map(|(name, free)| (name, PoolFacts { free }))
                    .collect(),
                images: image_names.values().copied().collect(),
                image_names,
                cpu: Some(self.platform.cpu.clone()),
                virtual_machine: self.platform.virtual_machine,
                offers,
                limits: self.deps.config.limits.clone(),
            };
            NodeAdvert {
                fleet,
                seq: state.last_advert,
                node: self.deps.node.id,
                at: now,
                facts_json: facts.to_json(),
            }
        };
        sign(self, &advert)
    }

    async fn quote(
        &self,
        caller: &Principal,
        request: QuoteRequest,
    ) -> Result<QuoteReply, Problem> {
        let caller = asked_by(caller)?;
        if let IdState::Known(row) = self.id_state(request.vm).await?
            && (&row.asked_by, row.body) == (&caller, request.create)
        {
            return Ok(QuoteReply::Existing(self.signed(&row)?));
        }
        let advert = self.advert().await?;
        Ok(QuoteReply::Offer { advert })
    }

    async fn reserve(
        &self,
        permit: &Permit,
        request: ReserveRequest,
    ) -> Result<ReserveReply, Problem> {
        permit.require(ops::VM_CREATE.spec.id)?;
        let vm = request.vm;
        let body = Blake3::of(&request.create.0);
        let create = match asked_for(&request)? {
            Ok(create) => create,
            Err(refusal) => return Ok(ReserveReply::Refuse(refusal)),
        };
        let owner = self.ownership(permit, &request, &create)?;
        let project = (owner.project.as_ref()).map_or(&create.project, |project| &project.name);
        if permit.target().project.as_ref() != Some(project) {
            return Err(internal("the permit is for another project"));
        }
        let principal = permit.principal();
        let asked_by = asked_by(principal.ok_or_else(|| internal("nobody asks for this VM"))?)?;

        if let Some(reply) = self.used(vm, &asked_by, body).await? {
            return Ok(reply);
        }
        let reply = self.hold_new(permit, request, create, owner, asked_by.clone());
        let reply = match reply.await {
            Err(problem) if problem.code == ProblemCode::Unsupported => {
                Ok(ReserveReply::Refuse(unsupported(problem)))
            }
            reply => reply,
        };
        if matches!(reply, Ok(ReserveReply::Reserved(_))) {
            return reply;
        }
        // A commit of the same request that was stored in between is in its own way.
        match self.used(vm, &asked_by, body).await? {
            Some(used) => Ok(used),
            None => reply,
        }
    }

    async fn commit(&self, reservation: Signed<Reservation>) -> Result<CommitReply, Problem> {
        let own_key = self.deps.node.signer.public();
        let reservation = reservation.verify(&own_key)?.into_inner();
        if reservation.fleet != self.fleet()? {
            return Err(VerifyError::WrongFleet.into());
        }
        let vm = reservation.vm;
        if let Some(reply) = self.made(vm).await? {
            return Ok(reply);
        }
        let taken = {
            let mut state = self.state();
            let now = self.deps.clock.monotonic();
            let held = state.ledger.commit(&vm, &reservation.id, now);
            // What waits here may be for a later reservation of the same VM.
            held.ok().map(|()| state.pending.remove(&vm))
        };
        let pending = match taken {
            Some(Some(pending)) => pending,
            Some(None) => return Ok(CommitReply::Pending),
            // Another commit of the reservation may have made the VM since the first look.
            None => return Ok(self.made(vm).await?.unwrap_or(CommitReply::Expired)),
        };
        let mut row = *pending.row;
        let op = VmOp::Create {
            vm,
            define: row.definition.since(None),
            start: row.desired_power == DesiredPower::Running,
        };
        let (operation, claim) = self.0.operation(&mut row, Change::from(op))?;
        let signed = row.signed.clone();
        let for_store = operation.clone();
        let (roster, now) = (self.deps.late.fleet()?.roster(), self.deps.clock.now());
        let stored = self
            .deps
            .store
            .write(move |tx| store_new(tx, &roster, now, &row, &for_store));
        if let Err(error) = stored.await {
            self.state().ledger.release(&vm);
            return match error {
                StoreError::Exists => {
                    let reason = "another VM has this name";
                    let refusal = refuse(RefusalClass::Invalid, reason, Some("name"));
                    Ok(CommitReply::Refuse(refusal))
                }
                error => no_project(error).map(CommitReply::Refuse),
            };
        }
        failpoint!("create.after_commit");
        self.0.clone().run(operation, claim);
        Ok(CommitReply::Committed(signed))
    }

    async fn release(&self, reservation: ReservationId, vm: VmId) -> Result<(), Problem> {
        let mut state = self.state();
        let held = state.ledger.state(&vm);
        if matches!(held, Some(LedgerState::Reserved { id, .. }) if id == reservation) {
            state.ledger.release(&vm);
            state.pending.remove(&vm);
        }
        Ok(())
    }

    async fn outcome(&self, vm: VmId) -> Result<OutcomeReply, Problem> {
        match self.id_state(vm).await? {
            IdState::Known(row) => return Ok(OutcomeReply::Committed(self.signed(&row)?)),
            IdState::Buried => return Ok(OutcomeReply::Released),
            IdState::New => {}
        }
        let state = self.state();
        Ok(match state.ledger.state(&vm) {
            Some(_) => OutcomeReply::Reserved,
            // It may have lapsed, so nobody can say that it was never here.
            None => OutcomeReply::Unknown,
        })
    }

    async fn created(&self, vm: VmId) -> Result<VmCreated, Problem> {
        self.0.created(vm).await
    }
}

impl Node {
    pub async fn created(&self, vm: VmId) -> Result<VmCreated, Problem> {
        // In this order, because a create that fails takes the VM with it.
        let stored = self.row(vm).await;
        let operations = self.readable::<OperationRow>().await?;
        let mut creates = operations.into_iter().map(|row| row.record);
        let create = creates.find(|row| row.op.vm() == vm && row.makes_vm());
        let stored = match (stored, &create) {
            (Ok(stored), _) => stored,
            (Err(problem), Some(create)) if problem.code == ProblemCode::NotFound => {
                let failed = create.leaves_no_vm();
                let why = create.operation.error.clone().filter(|_| failed);
                return Err(why.unwrap_or_else(|| gone(vm)));
            }
            (Err(problem), _) => return Err(problem),
        };
        let create = create.ok_or_else(|| internal("the VM has no create operation"))?;
        Ok(VmCreated {
            vm: self.view(stored, &self.units().await?).await?,
            operation: create.operation,
        })
    }
}

fn gone(vm: VmId) -> Problem {
    let detail = format!("the VM {vm} was created before, and is gone since");
    Problem::new(ProblemCode::AlreadyExists, detail)
}
