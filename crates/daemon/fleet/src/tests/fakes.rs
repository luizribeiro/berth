//! The other services of a node, as far as the fleet needs them.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use async_trait::async_trait;
use roost_api::*;
use roost_auth::{
    Demand, KeyDirectory, Lease, OwnerChain, OwnerLink, Permit, Policy, PolicyKind, PolicySpec,
    Principal, Signed, SignerId, Target, WorkloadId,
};
use roost_caps::{Cap, Limits, Offer};
use roost_fleet_core::{
    AdvertFacts, Capacity, CommitReply, ImageFacts, KeyBinding, NodeAdvert, OutcomeReply,
    PoolFacts, QuoteReply, QuoteRequest, RESERVATION_TTL, Refusal, RefusalClass, Reservation,
    ReserveReply, ReserveRequest, Roster, VmRecord,
};
use roost_service::{projects::ProjectsAfterJoin, *};
use roost_spec::{CompleteSpec, GuestIdentity, ImageRef, VmPhase, spec_hash};
use roost_store::{StoreError, Tx};
use roost_transport::BoxIo;
use roost_types::{
    Blake3, Epoch, Generation, GiB, Incarnation, Labels, Manager, Millis, Name, OperationId,
    Origins, ReservationId, Sha256, UniqueName, VmId, VmRef, VolumeId, VolumeRef,
};
use tokio::sync::mpsc;

fn unused<T>() -> Result<T, Problem> {
    Err(Problem::not_implemented("this part of the fake"))
}

/// The project of the name that is there now.
fn in_project(roster: &Roster, project: &Name) -> UniqueName {
    let found = roster.policy().unique(PolicyKind::Project, project);
    found.unwrap()
}

fn target(record: &VmRecord) -> Target {
    let (project, chain) = (record.project.clone(), record.chain.clone());
    Target::vm(record.vm, record.node, project, chain)
}

fn complete(create: &CreateVm) -> CompleteSpec {
    CompleteSpec::built_in(create.spec.clone())
}

#[derive(Clone)]
pub struct Guest {
    pub create: CreateVm,
    pub body: Blake3,
    pub by: Principal,
    pub manager: Option<Manager>,
    pub signed: Signed<VmRecord>,
}

fn offer() -> Offer {
    Offer {
        accelerator: None,
        vmm_version: None,
        backend: "fake".parse().unwrap(),
        arch: roost_types::Arch::X86_64,
        caps: Cap::ALL.iter().copied().collect(),
        lacking: [].into(),
        conflicts: Vec::new(),
        limits: Limits {
            max_vcpus: 64,
            max_memory: roost_types::MiB(1 << 20),
            max_disks: 16,
            max_nics: 1,
        },
        cpu_models: [].into(),
        nested_cpu_models: [].into(),
        blocked: Vec::new(),
    }
}

pub struct State {
    /// Another release of roost says other things about its node.
    pub speaks: Option<fn(&mut serde_json::Value)>,
    /// How far the clock of the node was set back before its roostd started.
    pub set_back: Millis,
    pub capacity: Capacity,
    pub vms: BTreeMap<VmId, Guest>,
    pub held: BTreeMap<VmId, (ReservationId, Guest)>,
    pub deleted: BTreeSet<VmId>,
    /// The creates that failed and took their VM with them.
    pub failed: Vec<(Operation, Target)>,
    pub released: Vec<ReservationId>,
    pub images: Vec<(Name, ImageFacts)>,
    pub audit: Vec<AuditRecord>,
    pub settled: Vec<VmId>,
    /// The home node cannot be told about this VM.
    pub unsettled: Option<VmId>,
    pub returned: Vec<VmId>,
    /// The next answer of this kind takes this long.
    pub slow: BTreeMap<&'static str, Duration>,
    /// Every answer of this kind is an error.
    pub broken: Option<(&'static str, ProblemCode)>,
    /// What a hostile node says about VMs, next to the truth.
    pub forged: Vec<Signed<VmRecord>>,
    pub volumes: Vec<(Name, UniqueName)>,
    /// What the project of each VM and volume was and became when the node joined another fleet.
    pub moved: Vec<(UniqueName, UniqueName)>,
}

pub struct Fake {
    deps: Deps,
    state: Mutex<State>,
}

impl Fake {
    pub fn new(deps: Deps) -> Arc<Self> {
        Arc::new(Self {
            deps,
            state: Mutex::new(State {
                speaks: None,
                set_back: Millis(0),
                capacity: Capacity {
                    vcpus: 64,
                    memory: roost_types::MiB(8 << 10),
                    disk: GiB(100),
                },
                vms: BTreeMap::new(),
                held: BTreeMap::new(),
                deleted: BTreeSet::new(),
                failed: Vec::new(),
                released: Vec::new(),
                images: Vec::new(),
                audit: Vec::new(),
                settled: Vec::new(),
                unsettled: None,
                returned: Vec::new(),
                slow: BTreeMap::new(),
                broken: None,
                forged: Vec::new(),
                volumes: Vec::new(),
                moved: Vec::new(),
            }),
        })
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn fault(&self, kind: &'static str) -> Result<(), Problem> {
        let (slow, broken) = {
            let mut state = self.state();
            let broken = state.broken.filter(|(broken, _)| *broken == kind);
            (state.slow.remove(kind), broken)
        };
        if let Some(slow) = slow {
            tokio::time::sleep(slow).await;
        }
        match broken {
            Some((_, code)) => Err(Problem::new(code, format!("no {kind}"))),
            None => Ok(()),
        }
    }

    fn create_of(&self, vm: VmId) -> Operation {
        let now = self.deps.clock.now();
        Operation {
            backup: None,
            id: OperationId::new(now, rand::random()),
            node: self.deps.node.id,
            vm: Some(vm),
            kind: OpKind::Create,
            state: OpState::Running,
            error: None,
            steps: Vec::new(),
            created_at: now,
            finished_at: None,
        }
    }

    /// The create of the VM fails after all, and the VM goes with it.
    pub fn fail_create(&self, vm: VmId, why: Problem) {
        let create = Operation {
            state: OpState::Failed,
            error: Some(why),
            ..self.create_of(vm)
        };
        let mut state = self.state();
        let guest = state.vms.remove(&vm).unwrap();
        let of_vm = target(&guest.signed.peek_unverified().unwrap());
        state.failed.push((create, of_vm));
        state.deleted.insert(vm);
    }

    fn sign<T: roost_auth::SignedPayload>(&self, payload: &T) -> Signed<T> {
        Signed::sign(payload, &*self.deps.node.signer).unwrap()
    }

    fn fleet(&self) -> roost_types::FleetId {
        self.deps.late.fleet().unwrap().roster().fleet_id()
    }

    fn free(&self) -> Capacity {
        let state = self.state();
        let taken = |create: &CreateVm| {
            let spec = complete(create);
            (spec.vcpus(), spec.memory())
        };
        let used = (state.vms.values())
            .chain(state.held.values().map(|(_, guest)| guest))
            .map(|guest| taken(&guest.create));
        let mut free = state.capacity;
        for (vcpus, memory) in used {
            free.vcpus = free.vcpus.saturating_sub(vcpus.into());
            free.memory.0 = free.memory.0.saturating_sub(memory.0);
        }
        free
    }

    pub fn record(&self, create: &CreateVm, vm: VmId, by: &Principal) -> VmRecord {
        let (me, now) = (self.deps.node.id, self.deps.clock.now());
        let roster = self.deps.late.fleet().unwrap().roster();
        let chain = match by {
            Principal::Workload(who) => {
                let grant = "ci".parse().unwrap();
                let link = OwnerLink {
                    vm,
                    node: me,
                    grant: roster.policy().unique(PolicyKind::Grant, &grant),
                    privileges: Default::default(),
                };
                who.chain.child(link).unwrap()
            }
            by => OwnerChain::new(by.creator(roster.policy()).unwrap(), vm, me),
        };
        VmRecord {
            fleet: self.fleet(),
            vm,
            node: me,
            epoch: Epoch(1),
            name: create.name.clone(),
            project: in_project(&roster, &create.project),
            spec_hash: spec_hash(&complete(create)),
            chain,
            reservation: ReservationId::new(now, rand::random()),
            at: now,
            hand_overs: Vec::new(),
        }
    }

    /// Has the VM from now on, without a placement.
    pub fn run(&self, create: &CreateVm, by: &Principal) -> Guest {
        let vm = create.id.unwrap();
        let guest = Guest {
            create: create.clone(),
            body: Blake3::of(&serde_json::to_vec(create).unwrap()),
            by: by.clone(),
            manager: None,
            signed: self.sign(&self.record(create, vm, by)),
        };
        self.state().vms.insert(vm, guest.clone());
        guest
    }

    fn view(&self, vm: VmId, guest: &Guest) -> Vm {
        let now = self.deps.clock.now();
        Resource {
            kind: Kind::Vm,
            metadata: Metadata {
                id: vm.to_string(),
                name: guest.create.name.clone(),
                project: Some(guest.create.project.clone()),
                project_id: None,
                labels: guest.create.labels.clone(),
                generation: Generation(1),
                resource_version: "1".into(),
                managed_by: guest.manager.clone(),
                created_at: now,
                owner: None,
                partial: false,
            },
            spec: (*complete(&guest.create)).clone(),
            status: VmStatus {
                phase: VmPhase::Running,
                desired_power: DesiredPower::Running,
                node: NodeSummary {
                    id: self.deps.node.id,
                    name: self.deps.node.name.clone(),
                },
                observed_generation: Generation(1),
                incarnation: None,
                last_stop: None,
                restart_at: None,
                agent: AgentStatus::default(),
                disks: Vec::new(),
                nics: Vec::new(),
                forwards: Vec::new(),
                pending_restart: Vec::new(),
                expires_at: None,
                lock: None,
                conditions: Vec::new(),
                missing: Vec::new(),
                cpu: None,
                origins: Origins::default(),
                user_data_digest: None,
                abi: None,
            },
        }
    }
}

#[async_trait]
impl Admission for Fake {
    async fn advert(&self) -> Result<Signed<NodeAdvert>, Problem> {
        self.fault("advert").await?;
        let (now, free) = (self.deps.clock.now(), self.free());
        let state = self.state();
        let pool = PoolFacts { free: free.disk };
        let facts = AdvertFacts {
            version: "test".into(),
            capacity: state.capacity,
            free,
            storage: [(Name::default_storage(), pool)].into(),
            images: state.images.iter().map(|(_, facts)| facts.digest).collect(),
            image_names: (state.images.iter())
                .map(|(name, facts)| (name.clone(), facts.digest))
                .collect(),
            offers: vec![offer()],
            ..AdvertFacts::default()
        };
        let mut facts = serde_json::to_value(facts).unwrap();
        if let Some(speak) = state.speaks {
            speak(&mut facts);
        }
        Ok(self.sign(&NodeAdvert {
            fleet: self.fleet(),
            seq: now.0 - state.set_back.0,
            node: self.deps.node.id,
            at: now,
            facts_json: facts.to_string().into_bytes(),
        }))
    }

    async fn quote(
        &self,
        caller: &Principal,
        request: QuoteRequest,
    ) -> Result<QuoteReply, Problem> {
        if let Some(guest) = self.state().vms.get(&request.vm)
            && (&guest.by, guest.body) == (caller, request.create)
        {
            return Ok(QuoteReply::Existing(guest.signed.clone()));
        }
        Ok(QuoteReply::Offer {
            advert: self.advert().await?,
        })
    }

    async fn reserve(
        &self,
        permit: &Permit,
        request: ReserveRequest,
    ) -> Result<ReserveReply, Problem> {
        permit.require("vm.create")?;
        self.fault("reserve").await?;
        let create: CreateVm = serde_json::from_slice(&request.create.0).unwrap();
        let body = Blake3::of(&request.create.0);
        let by = permit.principal().unwrap().clone();
        let record = self.record(&create, request.vm, &by);
        let free = self.free();
        let mut state = self.state();
        if let Some(guest) = state.vms.get(&request.vm) {
            return Ok(if (&guest.by, guest.body) == (&by, body) {
                ReserveReply::Existing(guest.signed.clone())
            } else {
                ReserveReply::Conflict
            });
        }
        let same_name = |guest: &Guest| {
            (&guest.create.project, &guest.create.name) == (&create.project, &create.name)
        };
        if state.vms.values().any(same_name) {
            return Ok(ReserveReply::Conflict);
        }
        if free.memory < complete(&create).memory() {
            return Ok(ReserveReply::Refuse(Refusal {
                class: RefusalClass::Capacity,
                reason: "no memory left".into(),
                field: None,
                unsupported: Vec::new(),
            }));
        }
        let id = record.reservation;
        let guest = Guest {
            signed: self.sign(&record),
            create,
            body,
            by,
            manager: request.manager,
        };
        state.held.insert(request.vm, (id, guest));
        Ok(ReserveReply::Reserved(self.sign(&Reservation {
            fleet: record.fleet,
            id,
            vm: request.vm,
            node: self.deps.node.id,
            epoch: Epoch(1),
            body,
            ttl: RESERVATION_TTL,
        })))
    }

    async fn commit(&self, reservation: Signed<Reservation>) -> Result<CommitReply, Problem> {
        let reservation = reservation.verify(&self.deps.node.signer.public())?;
        let mut state = self.state();
        if let Some(guest) = state.vms.get(&reservation.vm) {
            return Ok(CommitReply::Committed(guest.signed.clone()));
        }
        if state.deleted.contains(&reservation.vm) {
            return Err(Problem::new(ProblemCode::AlreadyExists, "it is gone"));
        }
        match state.held.remove(&reservation.vm) {
            Some((id, guest)) if id == reservation.id => {
                let signed = guest.signed.clone();
                state.vms.insert(reservation.vm, guest);
                Ok(CommitReply::Committed(signed))
            }
            _ => Ok(CommitReply::Expired),
        }
    }

    async fn release(&self, reservation: ReservationId, vm: VmId) -> Result<(), Problem> {
        self.fault("release").await?;
        let mut state = self.state();
        state.held.remove(&vm);
        state.released.push(reservation);
        Ok(())
    }

    async fn outcome(&self, vm: VmId) -> Result<OutcomeReply, Problem> {
        self.fault("outcome").await?;
        let state = self.state();
        Ok(match (state.vms.get(&vm), state.held.get(&vm)) {
            (Some(guest), _) => OutcomeReply::Committed(guest.signed.clone()),
            _ if state.deleted.contains(&vm) => OutcomeReply::Released,
            (None, Some(_)) => OutcomeReply::Reserved,
            (None, None) => OutcomeReply::Unknown,
        })
    }

    async fn created(&self, vm: VmId) -> Result<VmCreated, Problem> {
        let state = self.state();
        let Some(guest) = state.vms.get(&vm).cloned() else {
            let mut failed = state
                .failed
                .iter()
                .filter(|(create, _)| create.vm == Some(vm));
            let why = failed.next().and_then(|(create, _)| create.error.clone());
            return Err(why.unwrap_or_else(|| {
                if state.deleted.contains(&vm) {
                    return Problem::new(ProblemCode::AlreadyExists, "it is gone");
                }
                Problem::new(ProblemCode::NotFound, "there is no such VM")
            }));
        };
        drop(state);
        Ok(VmCreated {
            vm: self.view(vm, &guest),
            operation: self.create_of(vm),
        })
    }
}

#[async_trait]
impl VmService for Fake {
    fn join_fleet(
        &self,
        _: &mut Tx<'_>,
        projects: &mut ProjectsAfterJoin<'_>,
    ) -> Result<(), StoreError> {
        let mut state = self.state();
        for guest in state.vms.clone().into_values() {
            let VmRecord { name, project, .. } = guest.signed.peek_unverified().unwrap();
            let after = projects.of("VM", &name, &project);
            state.moved.push((project, after));
        }
        Ok(())
    }

    async fn list(&self, _principal: &Principal) -> Result<Vec<Vm>, Problem> {
        unused()
    }

    async fn target(&self, vm: &VmRef, _project: &Name) -> Result<Target, Problem> {
        let VmRef::Id(id) = vm else { return unused() };
        let guest = self.state().vms.get(id).cloned();
        let guest =
            guest.ok_or_else(|| Problem::new(ProblemCode::NotFound, "there is no such VM"))?;
        Ok(target(&guest.signed.peek_unverified()?))
    }

    async fn targets(&self) -> Result<BTreeMap<VmId, Target>, Problem> {
        unused()
    }

    async fn get(&self, _permit: &Permit) -> Result<Vm, Problem> {
        unused()
    }

    async fn put(
        &self,
        _permit: &Permit,
        _vm: PutVm,
        _options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem> {
        unused()
    }

    async fn patch(
        &self,
        _permit: &Permit,
        _patch: PatchVm,
        _options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem> {
        unused()
    }

    async fn delete(
        &self,
        _permit: &Permit,
        _options: DeleteOptions,
    ) -> Result<Operation, Problem> {
        unused()
    }

    async fn power(
        &self,
        _permit: &Permit,
        _verb: PowerVerb,
        _options: PowerOptions,
    ) -> Result<Operation, Problem> {
        unused()
    }

    async fn set_paused(&self, _permit: &Permit, _paused: bool) -> Result<Operation, Problem> {
        unused()
    }
    async fn unlock(&self, _permit: &Permit) -> Result<Vm, Problem> {
        unused()
    }

    async fn rename(&self, _: &Permit, _: Name) -> Result<Vm, Problem> {
        unused()
    }

    async fn clone_vm(&self, _: &Permit, _: CloneVm, _: &str) -> Result<VmCreated, Problem> {
        unused()
    }

    async fn back_up(&self, _: &Permit, _: BackupVm) -> Result<Operation, Problem> {
        unused()
    }

    async fn restore_over(
        &self,
        _: &Permit,
        _: &Permit,
        _: BackupAccess,
    ) -> Result<Operation, Problem> {
        unused()
    }

    async fn restore_beside(&self, _: &Permit, _: RestoreBackup) -> Result<VmCreated, Problem> {
        unused()
    }

    async fn stream(&self, _permit: &Permit, _request: StreamRequest) -> Result<VmStream, Problem> {
        unused()
    }

    async fn processes(&self, _: &Permit) -> Result<roost_api::VmProcesses, Problem> {
        unused()
    }

    async fn log(&self, _: &Permit, _: bool) -> Result<VmLog, Problem> {
        unused()
    }

    async fn grow_volume(&self, _: Growth, _: bool) -> Result<(), Problem> {
        unused()
    }

    async fn operations(&self, _principal: &Principal) -> Result<Vec<Operation>, Problem> {
        let state = self.state();
        Ok((state.failed.iter())
            .map(|(create, _)| create.clone())
            .collect())
    }

    async fn operation_target(&self, operation: OperationId) -> Result<Target, Problem> {
        let state = self.state();
        let mut failed = state
            .failed
            .iter()
            .filter(|(create, _)| create.id == operation);
        Ok(failed.next().unwrap().1.clone())
    }

    async fn operation(&self, _permit: &Permit) -> Result<Operation, Problem> {
        unused()
    }

    async fn events(
        &self,
        _principal: &Principal,
        _query: EventQuery,
    ) -> Result<mpsc::Receiver<Event>, Problem> {
        unused()
    }

    async fn records(&self) -> Result<Vec<Signed<VmRecord>>, Problem> {
        // A node that has joined another fleet signs its records for that one.
        let guests: Vec<_> = self.state().vms.values().cloned().collect();
        let renewed = guests.iter().map(|guest| {
            let record = guest.signed.peek_unverified().unwrap();
            self.sign(&VmRecord {
                fleet: self.fleet(),
                ..record
            })
        });
        Ok(renewed.collect())
    }

    async fn held(&self, permit: &Permit, request: LocateRequest) -> Result<LocateReply, Problem> {
        permit.require("noderpc.locate")?;
        let roster = self.deps.late.fleet()?.roster();
        let mut records = self.records().await?;
        records.extend(self.state().forged.iter().cloned());
        records.retain(|record| {
            let record = record.peek_unverified().unwrap();
            match &request.vm {
                VmRef::Id(id) => record.vm == *id,
                VmRef::Name(name) => {
                    record.name == *name && record.project == in_project(&roster, &request.project)
                }
            }
        });
        Ok(LocateReply { records })
    }
}

#[async_trait]
impl StorageService for Fake {
    fn join_fleet(
        &self,
        _: &mut Tx<'_>,
        projects: &mut ProjectsAfterJoin<'_>,
    ) -> Result<(), StoreError> {
        let mut state = self.state();
        for (name, project) in state.volumes.clone() {
            let after = projects.of("volume", &name, &project);
            state.moved.push((project, after));
        }
        Ok(())
    }

    async fn image_target(&self, _image: &ImageRef) -> Result<Target, Problem> {
        unused()
    }

    async fn images(&self, _principal: &Principal) -> Result<Vec<Image>, Problem> {
        let images = self.state().images.clone();
        let now = self.deps.clock.now();
        let view = images.into_iter().map(|(name, facts)| Resource {
            kind: Kind::Image,
            metadata: Metadata {
                id: name.to_string(),
                name,
                project: None,
                project_id: None,
                labels: Labels::default(),
                generation: Generation(1),
                resource_version: "1".into(),
                managed_by: None,
                created_at: now,
                owner: None,
                partial: false,
            },
            spec: ImageSpec {
                url: None,
                sha256: facts.digest,
                format: facts.format,
                arch: facts.arch,
                storage: Name::default_storage(),
            },
            status: ImageStatus {
                state: ImageState::Ready,
                node: self.deps.node.id,
                size: facts.size,
                virtual_size: facts.virtual_size,
                imported_at: Some(now),
                used_by: Vec::new(),
            },
        });
        Ok(view.collect())
    }

    async fn image(&self, _permit: &Permit) -> Result<Image, Problem> {
        unused()
    }

    async fn put_image(
        &self,
        _permit: &Permit,
        _image: PutRequest<ImageSpec>,
        _options: WriteOptions,
    ) -> Result<Applied<Image>, Problem> {
        unused()
    }

    async fn import_image(
        &self,
        _permit: &Permit,
        _import: ImportImage,
        _bytes: BoxRead,
        _options: WriteOptions,
    ) -> Result<Image, Problem> {
        unused()
    }

    async fn delete_image(&self, _permit: &Permit, _options: WriteOptions) -> Result<(), Problem> {
        unused()
    }

    async fn pin_images(&self, names: &BTreeSet<Name>) -> Result<BTreeMap<Name, Sha256>, Problem> {
        let images = self.state().images.clone();
        let pin = |name: &Name| {
            let found = images.iter().find(|(known, _)| known == name);
            let missing = || Problem::new(ProblemCode::NotFound, format!("no image {name}"));
            Ok((name.clone(), found.ok_or_else(missing)?.1.digest))
        };
        names.iter().map(pin).collect()
    }

    async fn ensure_image(
        &self,
        _image: &ImageRef,
        _pin: Sha256,
        _storage: &Name,
        _sources: &[ImageSource],
    ) -> Result<ImageFacts, Problem> {
        unused()
    }

    async fn open_content(
        &self,
        permit: &Permit,
        digest: &Sha256,
        name: Option<&Name>,
    ) -> Result<ImageContent, Problem> {
        permit.require("image.content")?;
        let images = self.state().images.clone();
        let found = images.into_iter().find(|(known, facts)| {
            facts.digest == *digest && name.is_none_or(|name| name == known)
        });
        let (_, facts) =
            found.ok_or_else(|| Problem::new(ProblemCode::NotFound, "no such image"))?;
        Ok(ImageContent {
            facts,
            bytes: Box::pin(&b"content"[..]),
        })
    }

    async fn volume_target(&self, volume: &VolumeRef, _project: &Name) -> Result<Target, Problem> {
        Err(Problem::new(
            ProblemCode::NotFound,
            format!("there is no volume {volume}"),
        ))
    }

    async fn volumes(&self, _principal: &Principal) -> Result<Vec<Volume>, Problem> {
        unused()
    }

    async fn volume(&self, _permit: &Permit) -> Result<Volume, Problem> {
        unused()
    }

    async fn put_volume(
        &self,
        _permit: &Permit,
        _volume: PutRequest<VolumeSpec>,
        _options: WriteOptions,
    ) -> Result<Applied<Volume>, Problem> {
        unused()
    }

    async fn delete_volume(&self, _permit: &Permit, _options: WriteOptions) -> Result<(), Problem> {
        unused()
    }

    fn remember(&self, _: &mut Tx<'_>, _: VolumeId, _: GuestIdentity) -> Result<(), StoreError> {
        Ok(unused()?)
    }

    async fn remembered(&self, _volume: VolumeId) -> Result<Option<GuestIdentity>, Problem> {
        unused()
    }

    async fn pool_target(&self, _pool: &Name) -> Result<Target, Problem> {
        unused()
    }

    async fn pools(&self, _principal: &Principal) -> Result<Vec<StoragePool>, Problem> {
        unused()
    }

    async fn pool(&self, _permit: &Permit) -> Result<StoragePool, Problem> {
        unused()
    }

    async fn put_pool(
        &self,
        _permit: &Permit,
        _pool: PutRequest<StoragePoolSpec>,
        _options: WriteOptions,
    ) -> Result<Applied<StoragePool>, Problem> {
        unused()
    }

    async fn delete_pool(&self, _permit: &Permit, _options: WriteOptions) -> Result<(), Problem> {
        unused()
    }

    async fn build_seed(
        &self,
        _metadata: &roost_types::GuestMetadata,
        _cloud_init: &roost_spec::CloudInitSpec,
        _agent: Option<&std::path::Path>,
    ) -> Result<Vec<u8>, Problem> {
        unused()
    }
}

#[async_trait]
impl AccessService for Fake {
    fn policy(&self) -> Arc<Policy> {
        Arc::new(self.deps.late.fleet().unwrap().roster().policy().clone())
    }

    fn directory(&self) -> Arc<dyn KeyDirectory> {
        self.deps.late.fleet().unwrap().roster()
    }

    async fn local_principal(&self, _peer: UnixPeer) -> Result<Principal, Problem> {
        unused()
    }

    async fn target(&self, _kind: PolicyKind, _name: &Name) -> Result<Target, Problem> {
        unused()
    }

    async fn key_target(&self, _key: SignerId) -> Result<Target, Problem> {
        unused()
    }

    async fn list(
        &self,
        _principal: &Principal,
        _kind: PolicyKind,
    ) -> Result<Vec<NamedPolicy>, Problem> {
        unused()
    }

    async fn get(&self, _permit: &Permit) -> Result<NamedPolicy, Problem> {
        unused()
    }

    async fn put(
        &self,
        _permit: &Permit,
        _labels: Labels,
        _spec: PolicySpec,
        _binding: Option<Signed<KeyBinding>>,
        _options: WriteOptions,
    ) -> Result<Applied<NamedPolicy>, Problem> {
        unused()
    }

    async fn delete(&self, _permit: &Permit, _options: WriteOptions) -> Result<(), Problem> {
        unused()
    }

    async fn revoke_key(
        &self,
        _permit: &Permit,
        _query: RevokeQuery,
    ) -> Result<Applied<RevokedKey>, Problem> {
        unused()
    }

    async fn backup_keys(&self, _: &Principal) -> Result<Vec<BackupKey>, Problem> {
        unused()
    }

    async fn put_backup_key(
        &self,
        _: &Permit,
        _: Name,
        _: PutRequest<BackupKeySpec>,
        _: WriteOptions,
    ) -> Result<Applied<BackupKey>, Problem> {
        unused()
    }

    async fn delete_backup_key(
        &self,
        _: &Permit,
        _: &Name,
        _: WriteOptions,
    ) -> Result<(), Problem> {
        unused()
    }

    async fn answer_project(
        &self,
        permit: &Permit,
        ask: AskProject,
    ) -> Result<ProjectContents, Problem> {
        permit.require("noderpc.project")?;
        let state = self.state();
        let vms = state.vms.values();
        let vms = vms.filter(|guest| guest.create.project == ask.project.name);
        Ok(ProjectContents {
            vms: vms.count() as u64,
            volumes: 0,
        })
    }

    async fn audit(&self, record: AuditRecord) -> Result<(), Problem> {
        self.state().audit.push(record);
        Ok(())
    }

    async fn audit_list(
        &self,
        _permit: &Permit,
        _query: AuditQuery,
    ) -> Result<Vec<AuditRecord>, Problem> {
        unused()
    }
}

#[async_trait]
impl WorkloadService for Fake {
    async fn attach(&self, _vm: VmId, _incarnation: Incarnation, _conn: BoxIo) {}

    async fn identity(&self, _vm: VmId, _incarnation: Incarnation) -> Result<WorkloadId, Problem> {
        unused()
    }

    async fn refused(&self, _refusals: GuestRefusals) -> Result<(), Problem> {
        unused()
    }

    async fn self_info(&self, _permit: &Permit) -> Result<SelfInfo, Problem> {
        unused()
    }

    async fn metadata(&self, _permit: &Permit) -> Result<SelfMetadata, Problem> {
        unused()
    }

    async fn quota(&self, _permit: &Permit) -> Result<Quota, Problem> {
        unused()
    }

    async fn ready(&self, _permit: &Permit) -> Result<(), Problem> {
        unused()
    }

    async fn delete_self(&self, _permit: &Permit) -> Result<Operation, Problem> {
        unused()
    }

    async fn lease(
        &self,
        _who: &WorkloadId,
        _grant: Option<&Name>,
        _demand: &Demand,
    ) -> Result<Signed<Lease>, Problem> {
        unused()
    }

    async fn settle(&self, record: Signed<VmRecord>) -> Result<(), Problem> {
        let vm = record.peek_unverified()?.vm;
        let mut state = self.state();
        if state.unsettled == Some(vm) {
            return Err(Problem::new(ProblemCode::HomeUnreachable, "a test"));
        }
        state.settled.push(vm);
        Ok(())
    }

    async fn release(&self, vm: VmId) -> Result<(), Problem> {
        self.state().returned.push(vm);
        Ok(())
    }

    async fn grant_lease(
        &self,
        _permit: &Permit,
        _request: LeaseRequest,
    ) -> Result<LeaseReply, Problem> {
        unused()
    }

    async fn settle_lease(&self, _permit: &Permit, _request: SettleRequest) -> Result<(), Problem> {
        unused()
    }

    async fn end_lease(&self, _permit: &Permit, _request: UnleaseRequest) -> Result<(), Problem> {
        unused()
    }
}
