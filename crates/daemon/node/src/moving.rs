//! A reservation has a name, capacity and private volumes but no VM that can be started.

use std::collections::BTreeMap;

use async_trait::async_trait;
use roost_api::{DesiredPower, EventAction, Problem, ProblemCode, StopReason, StopRecord};
use roost_auth::Signed;
use roost_caps::Granted;
use roost_fleet_core::{HandOver, RESERVATION_TTL, Roster, VmRecord, unsuitable};
use roost_node_core::Ledger;
use roost_privd_proto::CoreRequest;
use roost_service::{
    moving::{
        Cancellation, Destination, Move, Moves, Phase, Ready, Stage, current, lookup,
        pending_release, released,
    },
    own_record,
    projects::{check_project, hear_of_project},
    settings,
    transfer::Volumes,
};
use roost_spec::{
    AbiPin, Asker, CompleteSpec, DiskSource, GuestIdentity, Level, PlacementTarget, limits_of_move,
    mint,
};
use roost_store::{Expect, Record, StoreError, Tx};
use roost_types::{
    Blake3, Generation, GiB, HowTaken, Labels, LoginName, Name, OperationId, Origins,
    ReservationId, Sha256, UnixMillis,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    Handle, Node,
    backups::how_left,
    conflict,
    definition::no_capacity,
    internal,
    limits::PartOf,
    operations::event,
    origin,
    platform::{ask, remove_volume},
    records::{
        AgentSetup, Definition, DiskRow, Inherited, Made, Ran, Tombstone, VmRow, addresses,
        holding_of, recorded_hash,
    },
};

// The old digest key and the evidence for the original create stay on the original node.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Portable {
    spec: CompleteSpec,
    generation: Generation,
    origins: Origins,
    identity: GuestIdentity,
    has: Granted,
    abi: AbiPin,
    disks: BTreeMap<Name, GiB>,
    seed: bool,
    agent: AgentSetup,
    pins: BTreeMap<Name, Sha256>,
    labels: Labels,
    created_at: UnixMillis,
    asked_by: String,
    body: Blake3,
    had_agent: Option<bool>,
    agent_user: Option<LoginName>,
    ran: Option<PreviousRun>,
    how: HowTaken,
    /// Whoever needs the VM again starts it if it was stopped because nobody used it. No other stop is
    /// here, because a node of an earlier version refuses a field that it does not know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idle_stop: Option<StopRecord>,
}

// Volume ids belong to one node. A system disk keeps what it knows of the
// guest's cards even after its content moves to a new volume.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PreviousRun {
    system: Option<Name>,
    knows_cards: bool,
    own_systems: BTreeMap<Name, GuestIdentity>,
    identity: GuestIdentity,
}

pub(crate) fn portable(row: &VmRow) -> Result<Value, Problem> {
    let definition = &row.definition;
    if row.manager.is_some() || definition.unchecked.is_some() {
        return Err(conflict(
            "only an unmanaged VM with settled hardware can move",
        ));
    }
    let mut disks = BTreeMap::new();
    for (name, disk) in &definition.disks {
        if disk.made == Made::Attached {
            return Err(conflict(format!(
                "disk {name} is attached to a volume that would stay here"
            )));
        }
        let size = disk
            .size
            .ok_or_else(|| conflict(format!("disk {name} has no known size")))?;
        disks.insert(name.clone(), size);
    }
    let ran = row.has_run().map(|ran| {
        let mut system = None;
        let mut own_systems = BTreeMap::new();
        for (name, disk) in &definition.disks {
            if ran.system == Some(disk.volume) {
                system = Some(name.clone());
            }
            if let Some(identity) = ran.own_systems.get(&disk.volume) {
                own_systems.insert(name.clone(), identity.clone());
            }
        }
        PreviousRun {
            system,
            knows_cards: ran.knows_cards,
            own_systems,
            identity: ran.identity,
        }
    });
    let data = Portable {
        spec: row.spec().clone(),
        generation: definition.generation,
        origins: definition.origins.clone(),
        identity: definition.identity.clone(),
        has: definition.has.clone(),
        abi: definition
            .abi
            .clone()
            .ok_or_else(|| conflict("the VM has no hardware pin"))?,
        disks,
        seed: definition.seed.is_some(),
        agent: definition.agent,
        pins: definition.pins.clone(),
        labels: row.labels.clone(),
        created_at: row.created_at,
        asked_by: row.asked_by.clone(),
        body: row.body,
        had_agent: row.had_agent,
        agent_user: row.agent_user.clone(),
        ran,
        how: how_left(row),
        idle_stop: (row.last_stop.clone()).filter(|stop| stop.reason == StopReason::Idle),
    };
    serde_json::to_value(data).map_err(|error| internal(error.to_string()))
}

// A freshly moved VM already has its disks even before its first launch on this host.
pub(crate) fn is_arrival(row: &VmRow) -> bool {
    row.definition.launch == Generation(1)
        && !row.definition.applied
        && row.last_run.is_none()
        && row.inherited.is_some()
        && row
            .signed
            .peek_unverified()
            .is_ok_and(|record| !record.hand_overs.is_empty())
}

fn decode(value: Value) -> Result<Portable, Problem> {
    serde_json::from_value(value).map_err(|_| {
        Problem::new(
            ProblemCode::Invalid,
            "cannot read the VM definition for this move",
        )
    })
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Incoming {
    operation: OperationId,
    reservation: ReservationId,
    fingerprint: Blake3,
    pub row: VmRow,
}

impl Record for Incoming {
    const KIND: &'static str = "vm_incoming";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.row.id.to_string()
    }
}

pub(crate) fn check_incoming(tx: &Tx<'_>, row: &VmRow) -> Result<(), StoreError> {
    for saved in tx.list::<Incoming>()? {
        let other = saved.record.row;
        if other.id == row.id || other.is_named(&row.project, &row.name) {
            return Err(conflict("a move to this node reserved this VM id or name").into());
        }
    }
    Ok(())
}

fn available(tx: &Tx<'_>, row: &VmRow, roster: &Roster, now: UnixMillis) -> Result<(), StoreError> {
    check_project(tx, roster.policy(), &row.project, now)?;
    check_incoming(tx, row)?;
    if tx.get::<Tombstone>(&row.key())?.is_some() {
        return Err(conflict("a VM with this id was deleted on this node").into());
    }
    for other in tx.list::<VmRow>()? {
        let other = other.record;
        if other.id == row.id || other.is_named(&row.project, &row.name) {
            return Err(conflict("another VM has this id or name on the destination").into());
        }
    }
    Ok(())
}

impl Incoming {
    fn load(tx: &Tx<'_>, plan: &Move) -> Result<Self, StoreError> {
        let saved = tx
            .get::<Self>(&plan.vm.to_string())?
            .ok_or(StoreError::Missing)?
            .record;
        if saved.operation != plan.operation
            || saved.row.id != plan.vm
            || saved.row.signed != plan.source
        {
            return Err(StoreError::Stale);
        }
        Ok(saved)
    }

    fn volumes(&self) -> Result<Volumes, Problem> {
        let definition = &self.row.definition;
        let mut disks = BTreeMap::new();
        for (name, disk) in &definition.disks {
            let size = disk
                .size
                .ok_or_else(|| conflict(format!("disk {name} has no known size")))?;
            disks.insert(name.clone(), (disk.volume, size));
        }
        Ok(Volumes {
            vm: self.row.id,
            disks,
            nvram: definition.nvram,
            fresh_efi_for: None,
        })
    }

    fn check_pin(&self, node: &Node) -> Result<(), Problem> {
        let row = &self.row;
        let abi = row.definition.abi.as_ref();
        let checked = node.check_hardware(row.id, &row.name, &row.definition, abi)?;
        if Some(&checked) != abi {
            return Err(Problem::new(
                ProblemCode::AbiChanged,
                "the staged launch would change the guest hardware",
            ));
        }
        Ok(())
    }

    async fn stage(
        &self,
        node: &Node,
        ready: Option<Signed<Ready>>,
        fresh_efi_for: Option<roost_caps::BackendId>,
    ) -> Result<Stage, Problem> {
        let mut volumes = self.volumes()?;
        if fresh_efi_for.is_some() {
            self.check_pin(node)?;
            volumes.fresh_efi_for = fresh_efi_for;
        }
        if ready.is_none() {
            let vm = volumes.vm;
            ask(&node.deps, CoreRequest::AllocateUid { vm }).await?;
            let definition = &self.row.definition;
            for op in definition.volume_ops(vm, &definition.volumes())? {
                ask(&node.deps, op).await?;
            }
        }
        Ok(Stage { volumes, ready })
    }

    fn fit(&mut self, node: &Node, mut ledger: Ledger, part: &PartOf) -> Result<(), Problem> {
        let row = &mut self.row;
        let vm = row.id;
        if ledger.state(&vm).is_some() {
            return Err(conflict("the VM already has a reservation on this node"));
        }
        node.follow_owner(&mut ledger);
        let held = ledger
            .reserve(
                vm,
                origin(&row.asked_by, &row.body),
                self.reservation,
                &row.demand(Some(part)),
                node.deps.clock.monotonic(),
                RESERVATION_TTL,
            )
            .map_err(no_capacity)?;
        let ports = Node::free_ports(row.spec(), held.ports, |port| {
            ledger.reassign_port(&vm, port)
        })?;
        row.definition.forwards = addresses(&ports);
        Ok(())
    }
}

impl Node {
    fn incoming(
        &self,
        plan: &Move,
        value: Value,
        fingerprint: Blake3,
        roster: &Roster,
    ) -> Result<Incoming, Problem> {
        let source = own_record(roster, &plan.source)?;
        if plan.from != source.node
            || plan.vm != source.vm
            || plan.to != self.deps.node.id
            || plan.from == plan.to
            || source.chain.is_child()
        {
            return Err(conflict(
                "the signed owner or destination does not match this move",
            ));
        }
        let data = decode(value)?;
        let spec = &data.spec;
        roost_spec::validate(spec).map_err(Problem::unprocessable)?;
        if spec.delegate.is_some() {
            return Err(conflict("a VM with delegated rights cannot move"));
        }
        if spec.disks.keys().ne(data.disks.keys())
            || mint(Some(&data.identity), spec, &mut rand::rng()) != data.identity
        {
            return Err(conflict(
                "the VM definition does not match its guest devices",
            ));
        }
        let mut disks = BTreeMap::new();
        for (name, size) in data.disks {
            let asked = &spec.disks[&name];
            if matches!(asked.source, DiskSource::Volume(_)) {
                return Err(conflict(format!(
                    "disk {name} uses a volume that would stay on its node"
                )));
            }
            if size.0 == 0
                || size.checked_bytes().is_none()
                || asked.size.is_some_and(|wanted| wanted > size)
            {
                return Err(conflict(format!(
                    "disk {name} needs its actual size before it can move"
                )));
            }
            disks.insert(
                name,
                DiskRow {
                    volume: self.new_volume(),
                    made: Made::ForTheVm,
                    size: Some(size),
                    base: None,
                },
            );
        }
        let ran = data.ran.map(|ran| Ran {
            system: ran
                .system
                .and_then(|name| disks.get(&name))
                .map(|disk| disk.volume),
            knows_cards: ran.knows_cards,
            own_systems: ran
                .own_systems
                .into_iter()
                .filter_map(|(name, identity)| Some((disks.get(&name)?.volume, identity)))
                .collect(),
            identity: ran.identity,
        });
        let definition = Definition {
            spec: data.spec,
            generation: data.generation,
            origins: data.origins,
            identity: data.identity,
            has: data.has,
            abi: Some(data.abi),
            disks,
            seed: data.seed.then(|| self.new_volume()),
            agent: data.agent,
            pins: data.pins,
            unchecked: None,
            nvram: self.new_volume(),
            nvram_from: None,
            launch: Generation(1),
            applied: false,
            runtime: self.platform.runtime,
            forwards: Vec::new(),
        };
        let row = VmRow {
            snapshots: BTreeMap::new(),
            id: plan.vm,
            name: source.name,
            project: source.project,
            chain: source.chain,
            signed: plan.source.clone(),
            definition,
            launches: 1,
            desired_power: DesiredPower::Stopped,
            created_at: data.created_at,
            labels: data.labels,
            manager: None,
            digest_key: rand::random(),
            evidence: None,
            asked_by: data.asked_by,
            body: data.body,
            running: None,
            unused: Vec::new(),
            drop: Vec::new(),
            last_run: None,
            last_stop: data.idle_stop,
            idled: None,
            ran,
            inherited: Some(Inherited {
                how: data.how,
                after: None,
            }),
            had_agent: data.had_agent,
            agent_user: data.agent_user,
            must_claim: false,
            failure: None,
            lock: None,
        };
        let reservation = ReservationId::new(self.deps.clock.now(), rand::random());
        Ok(Incoming {
            operation: plan.operation,
            reservation,
            fingerprint,
            row,
        })
    }

    async fn assess(
        &self,
        plan: &Move,
        value: Value,
        fingerprint: Blake3,
    ) -> Result<(Incoming, PartOf, Vec<Problem>), Problem> {
        let here = settings::Here::now(&self.deps)?;
        let mut incoming = self.incoming(plan, value, fingerprint, &here.roster)?;
        let target = here
            .roster
            .node(&plan.to)
            .ok_or_else(|| conflict("the destination is not in this fleet"))?;
        let mut problems = Vec::new();
        let row = &mut incoming.row;
        // A VM can inherit the CPU architecture of its original host without naming it in the spec.
        let source = here
            .roster
            .node(&plan.from)
            .ok_or_else(|| conflict("the source is not in this fleet"))?;
        if source.arch != target.arch {
            problems.push(conflict(format!(
                "incompatible CPU architectures: source {} and destination {}",
                source.arch, target.arch
            )));
        }
        if let Some(reason) = super::platform::transfer_blocker(
            &self.deps.backends,
            self.deps.host.supports_portable_archive(),
            plan.switch_backend.is_some(),
            false,
        ) {
            problems.push(conflict(reason));
        }
        if let Some(switch) = &plan.switch_backend {
            let hosts = [source.arch, target.arch, self.platform.arch];
            if let Err(problem) = super::switch::check_reset(row.spec(), hosts) {
                problems.push(problem);
            }
            super::switch::retarget(&mut row.definition, switch.to.clone())?;
        }
        let mut placement = row.spec().placement.clone();
        if !matches!(placement.target, PlacementTarget::Pool(_)) {
            placement.target = PlacementTarget::Node(target.name.clone());
        }
        problems.extend(unsuitable(&placement, target).into_iter().map(conflict));
        if row.is_over(self.deps.clock.now()) {
            problems.push(conflict("the time of this VM is over"));
        }
        let levels = here.levels_of(&row.project);
        let limits: Vec<_> = levels.iter().map(limits_of_move).collect();
        let levels: Vec<_> = (levels.iter().zip(&limits))
            .map(|(level, limits)| Level { limits, ..*level })
            .collect();
        if let Err(problem) = settings::complete_to_run(row.spec(), Asker::Person, &levels) {
            problems.push(problem);
        }
        let over = self.over_limit(None, &row.definition, &levels).await?;
        if !over.is_empty() {
            problems.push(Problem::unprocessable(over));
        }
        let part = self.part_of(&mut row.definition, &levels).await?;
        let required = row.definition.space_for_copy()?;
        for refusal in self.pool_refusals(required).await? {
            problems.push(Problem::new(ProblemCode::NoCapacity, refusal.reason));
        }
        if self.unit(row.id).await?.is_some() || self.launch_on_host(row.id).await?.is_some() {
            problems.push(conflict("the destination still has a launch for this VM"));
        }
        if self.is_promised(&row.project, &row.name) {
            problems.push(conflict("another VM has reserved this name"));
        }
        let copy = row.clone();
        let roster = here.roster.clone();
        let now = self.deps.clock.now();
        let checked = self
            .deps
            .store
            .read(move |tx| available(tx, &copy, &roster, now))
            .await;
        if let Err(error) = checked {
            problems.push(error.into());
        }
        if let Err(problem) = incoming.fit(self, self.state().ledger.clone(), &part) {
            problems.push(problem);
        }
        let row = &mut incoming.row;
        let abi = row.definition.abi.as_ref();
        match self.check_hardware(row.id, &row.name, &row.definition, abi) {
            Err(_)
                if let Some(pin) = abi
                    && self.platform.offer_for(&row.definition).is_err() =>
            {
                let offered = self
                    .platform
                    .offers()
                    .map(|offer| offer.backend.as_str())
                    .collect::<Vec<_>>();
                problems.push(Problem::new(
                    ProblemCode::AbiChanged,
                    format!(
                        "incompatible backends: the VM requires {} and the destination runs {}",
                        pin.backend,
                        offered.join(", ")
                    ),
                ));
            }
            Err(problem) => problems.push(problem),
            Ok(pin) if plan.switch_backend.is_some() => row.definition.abi = Some(pin),
            Ok(pin) if Some(&pin) != abi => problems.push(Problem::new(
                ProblemCode::AbiChanged,
                "the destination would change the virtual hardware of this VM",
            )),
            Ok(_) => {}
        }
        Ok((incoming, part, problems))
    }
}

fn digest(definition: &Value) -> Blake3 {
    Blake3::of(definition.to_string().as_bytes())
}

#[async_trait]
impl Destination for Handle {
    fn spec(&self, definition: &Value) -> Result<CompleteSpec, Problem> {
        Ok(decode(definition.clone())?.spec)
    }

    async fn check(&self, plan: Move, definition: Value) -> Result<Vec<Problem>, Problem> {
        let fingerprint = digest(&definition);
        match self.assess(&plan, definition, fingerprint).await {
            Ok((_, _, problems)) => Ok(problems),
            Err(problem) => Ok(vec![problem]),
        }
    }

    async fn reserve(&self, plan: Move, definition: Value) -> Result<Stage, Problem> {
        let fingerprint = digest(&definition);
        let operation = plan.operation;
        let fresh_efi_for = plan.switch_backend.as_ref().map(|switch| switch.to.clone());
        let previous = self
            .deps
            .store
            .read(move |tx| {
                let Some((known, phase)) = lookup(tx, operation)? else {
                    return Ok(None);
                };
                let saved = Incoming::load(tx, &known)?;
                if saved.fingerprint != fingerprint {
                    return Err(StoreError::Stale);
                }
                let ready = match phase {
                    Phase::Reserved(id) if saved.reservation == id => None,
                    Phase::Verified(ready) => Some(ready),
                    _ => return Err(StoreError::Stale),
                };
                Ok(Some((known, saved, ready)))
            })
            .await?;
        if let Some((known, saved, ready)) = previous {
            if known != plan {
                return Err(StoreError::Stale.into());
            }
            return saved.stage(self, ready, fresh_efi_for).await;
        }
        let project = own_record(self.deps.late.fleet()?.roster().as_ref(), &plan.source)?.project;
        hear_of_project(&self.deps, &project.name).await?;
        let (mut incoming, part, problems) = self.assess(&plan, definition, fingerprint).await?;
        if let Some(problem) = problems.into_iter().next() {
            return Err(problem);
        }
        let node = self.0.clone();
        let incoming = self
            .deps
            .store
            .write(move |tx| {
                let roster = node.deps.late.fleet()?.roster();
                available(tx, &incoming.row, &roster, node.deps.clock.now())?;
                let moves = Moves {
                    node: &node.deps.node,
                    roster: &roster,
                };
                moves.reserve(tx, plan, incoming.reservation)?;
                let mut state = node.state();
                incoming.fit(&node, state.ledger.clone(), &part)?;
                tx.put(&incoming, Expect::Absent)?;
                state
                    .ledger
                    .adopt(incoming.row.id, holding_of(tx, &incoming.row));
                Ok(incoming)
            })
            .await?;
        incoming.stage(self, None, fresh_efi_for).await
    }

    async fn verified(
        &self,
        operation: OperationId,
        content: Blake3,
    ) -> Result<Signed<Ready>, Problem> {
        let node = self.deps.node.clone();
        let roster = self.deps.late.fleet()?.roster();
        let local = self.0.clone();
        let ready = self
            .deps
            .store
            .write(move |tx| {
                let (plan, _) = lookup(tx, operation)?.ok_or(StoreError::Missing)?;
                let incoming = Incoming::load(tx, &plan)?;
                if plan.switch_backend.is_some() {
                    incoming.check_pin(&local)?;
                }
                let row = &incoming.row;
                let hash = recorded_hash(&row.digest_key, row.spec());
                let moves = Moves {
                    node: &node,
                    roster: &roster,
                };
                moves.verified(tx, operation, incoming.reservation, content, hash)?;
                let Some((_, Phase::Verified(ready))) = lookup(tx, operation)? else {
                    return Err(StoreError::Stale);
                };
                Ok(ready)
            })
            .await?;
        Ok(ready)
    }

    async fn activate(
        &self,
        operation: OperationId,
        step: Signed<HandOver>,
    ) -> Result<Signed<VmRecord>, Problem> {
        let node = self.0.clone();
        let (vm, receipt, release) = self
            .deps
            .store
            .write(move |tx| {
                let (plan, phase) = lookup(tx, operation)?.ok_or(StoreError::Missing)?;
                if let Phase::Active {
                    step: saved,
                    receipt,
                } = phase
                {
                    if saved != step {
                        return Err(StoreError::Stale);
                    }
                    // The source can lose its acknowledgement and ask again after
                    // this VM has left or even returned on another operation.
                    let mut release = None;
                    if let Some(id) = pending_release(tx, plan.vm)?
                        && matches!(current(tx,plan.vm)?, Some((active,_)) if active == plan)
                        && matches!(lookup(tx, id)?, Some((_, Phase::Surrendered { .. })))
                    {
                        release = Some(id);
                    }
                    return Ok((plan.vm, receipt, release));
                }
                let roster = node.deps.late.fleet()?.roster();
                let moves = Moves {
                    node: &node.deps.node,
                    roster: &roster,
                };
                let receipt = moves
                    .activate(tx, operation, step)?
                    .ok_or(StoreError::Stale)?;
                let incoming = Incoming::load(tx, &plan)?;
                let mut row = incoming.row;
                let owner = own_record(roster.as_ref(), &receipt)?;
                if owner.reservation != incoming.reservation
                    || owner.spec_hash != recorded_hash(&row.digest_key, row.spec())
                {
                    return Err(StoreError::Stale);
                }
                row.signed = receipt.clone();
                row.chain = owner.chain;
                tx.delete::<Incoming>(&row.key(), Expect::Any)?;
                tx.put(&row, Expect::Absent)?;
                tx.append_event(event(
                    &row,
                    node.deps.clock.now(),
                    EventAction::Created,
                    "moved here",
                ))?;
                Ok((plan.vm, receipt, pending_release(tx, plan.vm)?))
            })
            .await?;
        if let Some(operation) = release {
            ask(&self.deps, CoreRequest::ReleaseMove { vm, operation }).await?;
            self.deps
                .store
                .write(move |tx| released(tx, vm, operation))
                .await?;
        }
        self.changed.notify_one();
        Ok(receipt)
    }

    async fn discard(&self, plan: Move, cancelled: Signed<Cancellation>) -> Result<(), Problem> {
        let vm = plan.vm;
        let node = self.deps.node.clone();
        let roster = self.deps.late.fleet()?.roster();
        let remove = self
            .deps
            .store
            .write(move |tx| {
                let moves = Moves {
                    node: &node,
                    roster: &roster,
                };
                moves.discard(tx, plan.clone(), &cancelled)?;
                let saved = tx.get::<Incoming>(&vm.to_string())?;
                let Some(saved) = saved.filter(|saved| saved.record.operation == plan.operation)
                else {
                    return Ok(None);
                };
                let incoming = Incoming::load(tx, &plan)?;
                Ok(Some((
                    saved.version,
                    incoming.volumes()?,
                    current(tx, vm)?.is_none(),
                )))
            })
            .await?;
        let Some((version, volumes, forget)) = remove else {
            return Ok(());
        };
        for id in volumes
            .disks
            .values()
            .map(|(id, _)| *id)
            .chain([volumes.nvram])
        {
            remove_volume(&self.deps, id).await?;
        }
        if forget {
            ask(&self.deps, CoreRequest::Forget { vm }).await?;
        }
        self.deps
            .store
            .write(move |tx| {
                tx.delete::<Incoming>(&vm.to_string(), Expect::Version(version))?;
                Ok(())
            })
            .await?;
        self.state().ledger.release(&vm);
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/moving/destination.rs"]
mod tests;
