use async_trait::async_trait;
use berth_api::{CreateVm, DesiredPower, EventAction, Problem, ProblemCode, Validate, VmCreated};
use berth_auth::{BodyDigest, OwnerChain, Permit, Principal, Signed, VerifyContext, VerifyError};
use berth_fleet_core::{
    CommitReply, EvidenceUse, NodeAdvert, OutcomeReply, QuoteReply, QuoteRequest, RESERVATION_TTL,
    Refusal, Reservation, ReserveReply, ReserveRequest, VmRecord, verify_evidence,
};
use berth_node_core::{HostPort, LedgerError, LedgerState};
use berth_ops::VmOp;
use berth_service::{Admission, failpoint};
use berth_spec::{RunStrategy, mint, spec_hash};
use berth_store::{Expect, StoreError, Tx, Versioned};
use berth_types::{Blake3, Epoch, FleetId, Generation, Name, ReservationId, VmId, VolumeId};

use crate::{
    Handle, Node, asked_by, internal,
    operations::event,
    origin,
    platform::free_disk,
    records::{OperationRow, VmRow, addresses, demand},
    render::check_supported,
};

/// A create that has its capacity and waits for the commit.
pub struct Pending {
    create: CreateVm,
    body: Blake3,
    asked_by: String,
    chain: OwnerChain,
    ports: Vec<HostPort>,
}

fn sign<T: berth_auth::SignedPayload>(node: &Node, payload: &T) -> Result<Signed<T>, Problem> {
    Signed::sign(payload, &*node.deps.node.signer).map_err(|error| internal(error.to_string()))
}

fn named<'a>(rows: &'a [Versioned<VmRow>], create: &CreateVm) -> Option<&'a VmRow> {
    let same = |row: &&VmRow| (&row.project, &row.name) == (&create.project, &create.name);
    rows.iter().map(|row| &row.record).find(same)
}

impl Node {
    fn fleet(&self) -> Result<FleetId, Problem> {
        Ok(self.deps.late.fleet()?.roster().fleet_id())
    }

    fn check_caller(&self, request: &QuoteRequest) -> Result<Principal, Problem> {
        let fleet = self.deps.late.fleet()?;
        let (me, roster) = (self.deps.node.id, fleet.roster());
        let context = VerifyContext {
            me,
            keys: &*roster,
            now: self.deps.clock.now(),
            started: self.started,
        };
        // Only this node's own coordinator can ask, until a quote says which node delivered it.
        let caller = verify_evidence(
            &request.evidence,
            request.create,
            me,
            &context,
            EvidenceUse::Quote,
        )?;
        Ok(caller.principal().clone())
    }

    fn reservation(
        &self,
        id: ReservationId,
        vm: VmId,
        body: Blake3,
    ) -> Result<Reservation, Problem> {
        Ok(Reservation {
            fleet: self.fleet()?,
            id,
            vm,
            node: self.deps.node.id,
            epoch: Epoch(1),
            body,
            ttl: RESERVATION_TTL,
        })
    }

    /// The records of a VM that nobody can take back any more.
    fn admit(&self, reservation: ReservationId, pending: Pending) -> Result<VmRow, Problem> {
        let Pending { create, body, .. } = pending;
        let vm = create
            .id
            .ok_or_else(|| internal("a create without an id"))?;
        let now = self.deps.clock.now();
        let volume = || VolumeId::new(now, rand::random());
        let identity = mint(None, &create.spec, &mut rand::rng());
        let record = VmRecord {
            fleet: self.fleet()?,
            vm,
            node: self.deps.node.id,
            epoch: Epoch(1),
            name: create.name.clone(),
            project: create.project.clone(),
            spec_hash: spec_hash(&create.spec),
            chain: pending.chain.clone(),
            reservation,
            at: now,
        };
        Ok(VmRow {
            id: vm,
            name: create.name,
            project: create.project,
            labels: create.labels,
            generation: Generation(1),
            desired_power: match create.spec.run_strategy {
                RunStrategy::Always | RunStrategy::RerunOnFailure => DesiredPower::Running,
                RunStrategy::Manual | RunStrategy::Halted => DesiredPower::Stopped,
            },
            created_at: now,
            chain: pending.chain,
            signed: sign(self, &record)?,
            asked_by: pending.asked_by,
            body,
            identity,
            nvram: volume(),
            disks: (create.spec.disks.keys())
                .map(|name| (name.clone(), volume()))
                .collect(),
            forwards: addresses(&pending.ports),
            abi: None,
            lock: None,
            spec: create.spec,
        })
    }
}

fn store_new(tx: &mut Tx<'_>, row: &VmRow, operation: &OperationRow) -> Result<(), StoreError> {
    let taken = tx
        .list::<VmRow>()?
        .into_iter()
        .any(|other| (&other.record.project, &other.record.name) == (&row.project, &row.name));
    if taken {
        return Err(StoreError::Exists);
    }
    tx.put(row, Expect::Absent)?;
    tx.put(operation, Expect::Absent)?;
    tx.append_event(event(row, row.created_at, EventAction::Created, "created"))?;
    Ok(())
}

#[async_trait]
impl Admission for Handle {
    async fn advert(&self) -> Result<Signed<NodeAdvert>, Problem> {
        let storage = Name::default_storage();
        let on_disk = free_disk(&self.deps, &storage).await?;
        let fleet = self.fleet()?;
        let now = self.deps.clock.now();
        let advert = {
            let mut state = self.state();
            state.last_advert = now.0.max(state.last_advert + 1);
            let mut free = state.ledger.free(self.deps.clock.monotonic());
            free.disk = free.disk.min(on_disk);
            NodeAdvert {
                fleet,
                seq: state.last_advert,
                node: self.deps.node.id,
                at: now,
                arch: self.platform.arch,
                capacity: state.ledger.capacity(),
                free,
                caps: self.platform.caps.clone(),
                images: [].into(),
                storage: [(storage, free.disk)].into(),
                version: env!("CARGO_PKG_VERSION").into(),
            }
        };
        sign(self, &advert)
    }

    async fn quote(&self, request: QuoteRequest) -> Result<QuoteReply, Problem> {
        let caller = asked_by(&self.check_caller(&request)?)?;
        let key = request.vm.to_string();
        let known = self.deps.store.read(move |tx| tx.get::<VmRow>(&key));
        if let Some(row) = known.await?.map(|stored| stored.record)
            && (row.asked_by, row.body) == (caller, request.create)
        {
            return Ok(QuoteReply::Existing(row.signed));
        }
        let advert = self.advert().await?;
        Ok(QuoteReply::Offer { advert })
    }

    async fn reserve(
        &self,
        permit: &Permit,
        request: ReserveRequest,
    ) -> Result<ReserveReply, Problem> {
        permit.require("vm.create")?;
        let vm = request.vm;
        let body = Blake3::of(&request.create.0);
        if request.evidence.proof.peek_unverified()?.body != BodyDigest::Blake3(body) {
            return Err(VerifyError::Mismatch("body").into());
        }
        let create: CreateVm = serde_json::from_slice(&request.create.0)
            .map_err(|error| Problem::new(ProblemCode::Invalid, error.to_string()))?;
        create.validate().map_err(Problem::unprocessable)?;
        if create.id != Some(vm) || permit.target().project.as_ref() != Some(&create.project) {
            return Err(internal("the permit is for another VM"));
        }
        check_supported(&create.spec)?;
        let principal = permit
            .principal()
            .ok_or_else(|| internal("nobody asks for this VM"))?;
        let nodes = self.deps.late.fleet()?.node_facts();
        let creator = principal
            .creator(&nodes)
            .ok_or_else(|| Problem::not_implemented("VMs that a guest creates"))?;
        let asked_by = asked_by(principal)?;

        let rows = self.deps.store.read(|tx| tx.list::<VmRow>()).await?;
        if let Some(row) = rows.iter().map(|row| &row.record).find(|row| row.id == vm) {
            let same = (&row.asked_by, row.body) == (&asked_by, body);
            return Ok(if same {
                ReserveReply::Existing(row.signed.clone())
            } else {
                ReserveReply::Conflict
            });
        }
        if named(&rows, &create).is_some() {
            return Ok(ReserveReply::Conflict);
        }

        let now = self.deps.clock.monotonic();
        let id = ReservationId::new(self.deps.clock.now(), rand::random());
        let held = {
            let mut state = self.state();
            let lapsed = state.ledger.expire(now);
            for vm in lapsed {
                state.pending.remove(&vm);
            }
            let rival = state.pending.iter().any(|(other, pending)| {
                let other_create = &pending.create;
                *other != vm
                    && (&other_create.project, &other_create.name)
                        == (&create.project, &create.name)
            });
            if rival {
                return Ok(ReserveReply::Conflict);
            }
            let wanted = demand(&create.spec);
            let origin = origin(&asked_by, &body);
            let held = state
                .ledger
                .reserve(vm, origin, id, &wanted, now, RESERVATION_TTL);
            let held = match held {
                Ok(held) => held,
                Err(LedgerError::Taken) => return Ok(ReserveReply::Conflict),
                Err(error) => return Ok(ReserveReply::Refuse(Refusal::from(error))),
            };
            let chain = OwnerChain::new(creator, vm, self.deps.node.id);
            state.pending.insert(
                vm,
                Pending {
                    create,
                    body,
                    asked_by,
                    chain,
                    ports: held.ports.clone(),
                },
            );
            held
        };
        let LedgerState::Reserved { id, .. } = held.state else {
            return Err(internal("a VM holds capacity without a record"));
        };
        failpoint!("create.after_reserve");
        let reservation = sign(self, &self.reservation(id, vm, body)?)?;
        Ok(ReserveReply::Reserved(reservation))
    }

    async fn commit(&self, reservation: Signed<Reservation>) -> Result<CommitReply, Problem> {
        let own_key = self.deps.node.signer.public();
        let reservation = reservation.verify(&own_key)?.into_inner();
        if reservation.fleet != self.fleet()? {
            return Err(VerifyError::WrongFleet.into());
        }
        let vm = reservation.vm;
        if let Ok(stored) = self.row(vm).await {
            return Ok(CommitReply::Committed(stored.record.signed));
        }
        let pending = {
            let mut state = self.state();
            let now = self.deps.clock.monotonic();
            let committed = state.ledger.commit(&vm, &reservation.id, now);
            let pending = state.pending.remove(&vm);
            match (committed, pending) {
                (Ok(()), Some(pending)) => pending,
                (Ok(()), None) => return Ok(CommitReply::Pending),
                _ => return Ok(CommitReply::Expired),
            }
        };
        let stored = async {
            let mut row = self.admit(reservation.id, pending)?;
            let op = VmOp::Create {
                vm,
                images: Vec::new(),
                volumes: row.own_volumes(),
                autostart: row.spec.autostart,
                start: row.desired_power == DesiredPower::Running,
            };
            let operation = self.operation(&mut row, op);
            let signed = row.signed.clone();
            let for_store = operation.clone();
            self.deps
                .store
                .write(move |tx| store_new(tx, &row, &for_store))
                .await?;
            Ok::<_, Problem>((signed, operation))
        }
        .await;
        match stored {
            Ok((signed, operation)) => {
                failpoint!("create.after_commit");
                self.0.clone().run(operation);
                Ok(CommitReply::Committed(signed))
            }
            Err(problem) => {
                self.state().ledger.release(&vm);
                Err(problem)
            }
        }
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
        match self.row(vm).await {
            Ok(stored) => return Ok(OutcomeReply::Committed(stored.record.signed)),
            Err(problem) if problem.code == ProblemCode::NotFound => {}
            Err(problem) => return Err(problem),
        }
        let state = self.state();
        Ok(match state.ledger.state(&vm) {
            Some(_) => OutcomeReply::Reserved,
            // It may have lapsed, so nobody can say that it was never here.
            None => OutcomeReply::Unknown,
        })
    }

    async fn created(&self, vm: VmId) -> Result<VmCreated, Problem> {
        let operations = self.deps.store.read(|tx| tx.list::<OperationRow>());
        let create = operations
            .await?
            .into_iter()
            .find(|row| row.record.op.vm() == vm && matches!(row.record.op, VmOp::Create { .. }));
        let operation = create.ok_or_else(|| internal("the VM has no create operation"))?;
        let operation = operation.record.operation;
        let stored = match self.row(vm).await {
            Ok(stored) => stored,
            // It failed already and took the VM with it.
            Err(problem) => return Err(self.failure(operation.id).await?.unwrap_or(problem)),
        };
        Ok(VmCreated {
            vm: self.view(stored, &self.units().await?).await?,
            operation,
        })
    }
}
