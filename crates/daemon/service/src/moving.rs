//! Durable decisions for moving a stopped VM. The caller holds the VM lock and checks its
//! local row in the same transaction. Only send a signed reply after the write commits.
//! An operation keeps its receipts even when a later move takes its place.

mod destination;

pub use destination::{Destination, Stage};

use roost_api::{Problem, ProblemCode};
use roost_auth::{Signed, SignedPayload};
use roost_fleet_core::{HandOver, MoveReservation, Roster, VmRecord};
use roost_store::{Expect, Record, StoreError, Tx};
use roost_types::{Blake3, Epoch, NodeId, OperationId, ReservationId, UnixMillis, VmId};
use serde::{Deserialize, Serialize};

use crate::{NodeIdentity, own_record};

pub mod depart;

type Result<T> = std::result::Result<T, StoreError>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Move {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch_backend: Option<roost_api::SwitchBackend>,
    pub operation: OperationId,
    pub vm: VmId,
    pub from: NodeId,
    pub to: NodeId,
    pub source: Signed<VmRecord>,
}

/// Only the target knows the hash of the spec under its local digest key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ready {
    operation: OperationId,
    source: Blake3,
    reservation: ReservationId,
    content: Blake3,
    spec_hash: Blake3,
}

impl SignedPayload for Ready {
    const DOMAIN: &'static str = "roost/move-ready/v1";
    const MAX_LEN: usize = 512;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cancellation {
    operation: OperationId,
    source: Blake3,
    to: NodeId,
}

impl SignedPayload for Cancellation {
    const DOMAIN: &'static str = "roost/move-cancel/v1";
    const MAX_LEN: usize = 512;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    Intent,
    Blocked,
    Surrendered {
        ready: Signed<Ready>,
        step: Signed<HandOver>,
        /// Retention of the old disks starts here, even if the reply is late.
        confirmed: Option<UnixMillis>,
    },
    Cancelled(Signed<Cancellation>),
    Reserved(ReservationId),
    Verified(Signed<Ready>),
    Active {
        step: Signed<HandOver>,
        receipt: Signed<VmRecord>,
    },
    Discarded,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Journal {
    plan: Move,
    phase: Phase,
    // Cancelling a return trip must restore the earlier surrender, including the host fence.
    previous: Option<OperationId>,
}

impl Record for Journal {
    const KIND: &'static str = "vm_move";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.plan.operation.to_string()
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Current {
    vm: VmId,
    operation: OperationId,
}

impl Record for Current {
    const KIND: &'static str = "vm_move_current";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.vm.to_string()
    }
}

// HandOver binds a reservation, not the operation. A spent id must stay spent after cancellation.
#[derive(Serialize, Deserialize)]
pub(crate) struct Issued {
    id: ReservationId,
}

impl Record for Issued {
    const KIND: &'static str = "vm_move_reservation";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.id.to_string()
    }
}

// A crash between the database commit and host release must leave the exact fence to remove.
#[derive(Serialize, Deserialize)]
pub(crate) struct Release {
    vm: VmId,
    operation: OperationId,
}

impl Record for Release {
    const KIND: &'static str = "vm_move_release";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.vm.to_string()
    }
}

fn get<R: Record>(tx: &Tx<'_>, key: &str) -> Result<Option<R>> {
    let Some(row) = tx.get::<R>(key)? else {
        return Ok(None);
    };
    if row.record.key() != key {
        return Err(StoreError::Corrupt(format!("wrong {} for {key}", R::KIND)));
    }
    Ok(Some(row.record))
}

pub fn pending_release(tx: &Tx<'_>, vm: VmId) -> Result<Option<OperationId>> {
    Ok(get::<Release>(tx, &vm.to_string())?.map(|row| row.operation))
}

/// Acknowledge the host's durable release while still holding the VM lock.
pub fn released(tx: &mut Tx<'_>, vm: VmId, operation: OperationId) -> Result<()> {
    if let Some(expected) = pending_release(tx, vm)? {
        if expected != operation {
            return Err(StoreError::Stale);
        }
        tx.delete::<Release>(&vm.to_string(), Expect::Any)?;
    }
    Ok(())
}

fn conflict(detail: &str) -> StoreError {
    Problem::new(ProblemCode::Conflict, detail).into()
}

fn load(tx: &Tx<'_>, operation: OperationId) -> Result<Option<Journal>> {
    get(tx, &operation.to_string())
}

/// For replaying replies, including after the VM was reconfigured or moved again.
pub fn lookup(tx: &Tx<'_>, operation: OperationId) -> Result<Option<(Move, Phase)>> {
    Ok(load(tx, operation)?.map(|row| (row.plan, row.phase)))
}

fn current_id(tx: &Tx<'_>, vm: VmId) -> Result<Option<OperationId>> {
    Ok(get::<Current>(tx, &vm.to_string())?.map(|row| row.operation))
}

/// Only this operation can authorize a start or change ownership.
pub fn current(tx: &Tx<'_>, vm: VmId) -> Result<Option<(Move, Phase)>> {
    let Some(operation) = current_id(tx, vm)? else {
        return Ok(None);
    };
    let (plan, phase) = lookup(tx, operation)?.ok_or(StoreError::Missing)?;
    if plan.vm != vm {
        return Err(StoreError::Corrupt("wrong move for this VM".into()));
    }
    Ok(Some((plan, phase)))
}

impl Journal {
    fn pending(tx: &Tx<'_>, operation: OperationId) -> Result<Self> {
        let row = load(tx, operation)?.ok_or(StoreError::Missing)?;
        if current_id(tx, row.plan.vm)? != Some(operation) {
            return Err(StoreError::Stale);
        }
        Ok(row)
    }

    fn begin(tx: &mut Tx<'_>, plan: Move, phase: Phase) -> Result<()> {
        if pending_release(tx, plan.vm)?.is_some() {
            return Err(conflict("the host must release the last move first"));
        }
        let previous = current_id(tx, plan.vm)?;
        let here = Current {
            vm: plan.vm,
            operation: plan.operation,
        };
        tx.put(
            &Self {
                plan,
                phase,
                previous,
            },
            Expect::Absent,
        )?;
        tx.put(&here, Expect::Any)?;
        Ok(())
    }

    fn set(mut self, tx: &mut Tx<'_>, phase: Phase) -> Result<()> {
        self.phase = phase;
        tx.put(&self, Expect::Any)?;
        Ok(())
    }

    fn cancel(self, tx: &mut Tx<'_>, phase: Phase) -> Result<()> {
        let vm = self.plan.vm;
        if let Some(operation) = self.previous {
            tx.put(&Current { vm, operation }, Expect::Any)?;
        } else {
            tx.delete::<Current>(&vm.to_string(), Expect::Any)?;
        }
        self.set(tx, phase)
    }
}

impl Move {
    fn check(&self, roster: &Roster) -> Result<VmRecord> {
        let record = own_record(roster, &self.source)?;
        if self
            .switch_backend
            .as_ref()
            .is_some_and(|switch| !switch.reset_efi)
        {
            return Err(conflict(
                "switching backends requires confirmation to replace the EFI variables",
            ));
        }
        if (record.vm, record.node) != (self.vm, self.from)
            || self.from == self.to
            || roster.node(&self.to).is_none()
            || record.chain.is_child()
        {
            return Err(conflict("invalid source or destination of this move"));
        }
        Ok(record)
    }

    fn cancellation(&self) -> Cancellation {
        Cancellation {
            operation: self.operation,
            source: self.source.digest(),
            to: self.to,
        }
    }

    fn ticket(&self, ready: &Ready) -> Result<MoveReservation> {
        if (ready.operation, ready.source) != (self.operation, self.source.digest()) {
            return Err(conflict("the target verified a different move"));
        }
        Ok(MoveReservation {
            id: ready.reservation,
            vm: self.vm,
            from: self.from,
            to: self.to,
            content: ready.content,
        })
    }
}

/// The identity of the node that owns this store and the current fleet.
pub struct Moves<'a> {
    pub node: &'a NodeIdentity,
    pub roster: &'a Roster,
}

impl Moves<'_> {
    fn require(&self, node: NodeId) -> Result<()> {
        if self.node.id != node || NodeId::from_digest(&self.node.signer.public().digest()) != node
        {
            return Err(conflict("this move belongs on another node"));
        }
        Ok(())
    }

    fn sign<T: SignedPayload>(&self, value: &T) -> Result<Signed<T>> {
        Signed::sign(value, &*self.node.signer)
            .map_err(|error| Problem::new(ProblemCode::Internal, error.to_string()).into())
    }

    /// Check the VM row read from this transaction, including on automatic startup.
    pub fn may_start(&self, tx: &Tx<'_>, signed: &Signed<VmRecord>) -> Result<()> {
        let record = own_record(self.roster, signed)?;
        self.require(record.node)?;
        if pending_release(tx, record.vm)?.is_some() {
            return Err(conflict("the host has not released the VM yet"));
        }
        let allowed = match current(tx, record.vm)? {
            None => record.epoch == Epoch(1) && record.hand_overs.is_empty(),
            Some((_, Phase::Active { receipt, .. })) => {
                let owner = own_record(self.roster, &receipt)?;
                // A reconfiguration changes its spec hash while the same node owns it.
                owner.node == record.node
                    && owner.vm == record.vm
                    && owner.epoch == record.epoch
                    && owner.reservation == record.reservation
                    && owner.hand_overs == record.hand_overs
            }
            _ => false,
        };
        if !allowed {
            return Err(conflict("this node may not start the VM"));
        }
        Ok(())
    }

    /// The caller has checked that the local VM is stopped and still has this exact record.
    pub fn begin(&self, tx: &mut Tx<'_>, plan: Move) -> Result<()> {
        self.require(plan.from)?;
        plan.check(self.roster)?;
        if let Some(row) = load(tx, plan.operation)? {
            if row.plan == plan && matches!(row.phase, Phase::Intent | Phase::Blocked) {
                return Ok(());
            }
            return Err(StoreError::Stale);
        }
        self.may_start(tx, &plan.source)?;
        Journal::begin(tx, plan, Phase::Intent)
    }

    /// Acknowledge the durable host block for this VM and operation only.
    pub fn blocked(&self, tx: &mut Tx<'_>, vm: VmId, operation: OperationId) -> Result<()> {
        let row = Journal::pending(tx, operation)?;
        self.require(row.plan.from)?;
        if row.plan.vm != vm {
            return Err(StoreError::Stale);
        }
        match row.phase {
            Phase::Intent => row.set(tx, Phase::Blocked),
            Phase::Blocked => Ok(()),
            _ => Err(StoreError::Stale),
        }
    }

    /// The target has ruled out local conflicts and allocated a fresh reservation.
    pub fn reserve(&self, tx: &mut Tx<'_>, plan: Move, id: ReservationId) -> Result<()> {
        self.require(plan.to)?;
        let source = plan.check(self.roster)?;
        if let Some(row) = load(tx, plan.operation)? {
            if row.plan == plan && row.phase == Phase::Reserved(id) {
                return Ok(());
            }
            return Err(StoreError::Stale);
        }
        self.check_return(tx, plan.vm, &source)?;
        tx.put(&Issued { id }, Expect::Absent)?;
        Journal::begin(tx, plan, Phase::Reserved(id))
    }

    pub fn check_return(&self, tx: &Tx<'_>, vm: VmId, source: &VmRecord) -> Result<()> {
        if pending_release(tx, vm)?.is_some() {
            return Err(conflict("the host must finish releasing the previous move"));
        }
        if let Some((_, phase)) = current(tx, vm)? {
            let Phase::Surrendered {
                step,
                confirmed: Some(_),
                ..
            } = phase
            else {
                return Err(conflict("another move or owner exists here"));
            };
            if !source.hand_overs.contains(&step) {
                return Err(conflict("the VM did not return from its last move"));
            }
        }
        Ok(())
    }

    /// Call only after syncing and verifying the definition, firmware and disks on the target.
    pub fn verified(
        &self,
        tx: &mut Tx<'_>,
        operation: OperationId,
        id: ReservationId,
        content: Blake3,
        spec_hash: Blake3,
    ) -> Result<()> {
        let row = Journal::pending(tx, operation)?;
        self.require(row.plan.to)?;
        let ready = Ready {
            operation,
            source: row.plan.source.digest(),
            reservation: id,
            content,
            spec_hash,
        };
        match &row.phase {
            Phase::Reserved(reserved) if *reserved == id => {
                row.plan
                    .ticket(&ready)?
                    .hand_over(self.roster, &row.plan.source, UnixMillis(0))
                    .map_err(Problem::from)?;
                row.set(tx, Phase::Verified(self.sign(&ready)?))
            }
            Phase::Verified(saved)
                if *saved
                    .verify(&self.node.signer.public())
                    .map_err(Problem::from)?
                    == ready =>
            {
                Ok(())
            }
            _ => Err(StoreError::Stale),
        }
    }

    /// The source must compare its own transfer digest before surrendering the VM.
    pub fn surrender(
        &self,
        tx: &mut Tx<'_>,
        operation: OperationId,
        content: Blake3,
        ready: Signed<Ready>,
        at: UnixMillis,
    ) -> Result<()> {
        let row = Journal::pending(tx, operation)?;
        self.require(row.plan.from)?;
        let target = self.roster.node(&row.plan.to).ok_or(StoreError::Stale)?;
        let checked = ready.verify(&target.sign_key).map_err(Problem::from)?;
        if checked.content != content {
            return Err(conflict("the target has a different copy"));
        }
        match &row.phase {
            Phase::Blocked => {
                let ticket = row.plan.ticket(&checked)?;
                let step = ticket
                    .hand_over(self.roster, &row.plan.source, at)
                    .map_err(Problem::from)?;
                row.set(
                    tx,
                    Phase::Surrendered {
                        ready,
                        step: self.sign(&step)?,
                        confirmed: None,
                    },
                )
            }
            Phase::Surrendered { ready: saved, .. } if *saved == ready => Ok(()),
            _ => Err(StoreError::Stale),
        }
    }

    /// Publish the returned record in this transaction. A retry returns None so later
    /// changes to the VM survive. Replay the original receipt with [lookup].
    pub fn activate(
        &self,
        tx: &mut Tx<'_>,
        operation: OperationId,
        step: Signed<HandOver>,
    ) -> Result<Option<Signed<VmRecord>>> {
        let row = Journal::pending(tx, operation)?;
        self.require(row.plan.to)?;
        match &row.phase {
            Phase::Verified(ready) => {
                let ready = ready
                    .verify(&self.node.signer.public())
                    .map_err(Problem::from)?;
                let ticket = row.plan.ticket(&ready)?;
                let record = ticket
                    .accept(self.roster, &row.plan.source, step.clone(), ready.spec_hash)
                    .map_err(Problem::from)?;
                let receipt = self.sign(&record)?;
                if let Some(operation) = row.previous {
                    tx.put(
                        &Release {
                            vm: row.plan.vm,
                            operation,
                        },
                        Expect::Absent,
                    )?;
                }
                row.set(
                    tx,
                    Phase::Active {
                        step,
                        receipt: receipt.clone(),
                    },
                )?;
                Ok(Some(receipt))
            }
            Phase::Active { step: saved, .. } if *saved == step => Ok(None),
            _ => Err(StoreError::Stale),
        }
    }

    pub fn confirm(
        &self,
        tx: &mut Tx<'_>,
        operation: OperationId,
        receipt: &Signed<VmRecord>,
        now: UnixMillis,
    ) -> Result<()> {
        let mut row = load(tx, operation)?.ok_or(StoreError::Missing)?;
        self.require(row.plan.from)?;
        let Phase::Surrendered {
            ready,
            step,
            confirmed,
        } = &mut row.phase
        else {
            return Err(StoreError::Stale);
        };
        let target = self.roster.node(&row.plan.to).ok_or(StoreError::Stale)?;
        let ready = ready.verify(&target.sign_key).map_err(Problem::from)?;
        let ticket = row.plan.ticket(&ready)?;
        let expected = ticket
            .accept(self.roster, &row.plan.source, step.clone(), ready.spec_hash)
            .map_err(Problem::from)?;
        if own_record(self.roster, receipt)? != expected {
            return Err(conflict("the target confirmed another move"));
        }
        if confirmed.is_none() {
            *confirmed = Some(now);
            tx.put(&row, Expect::Any)?;
        }
        Ok(())
    }

    /// Only the source can cancel. Release its host block after this transaction commits.
    pub fn cancel(&self, tx: &mut Tx<'_>, operation: OperationId) -> Result<()> {
        let row = load(tx, operation)?.ok_or(StoreError::Missing)?;
        self.require(row.plan.from)?;
        match row.phase {
            Phase::Cancelled(_) => Ok(()),
            Phase::Intent | Phase::Blocked => {
                let cancelled = self.sign(&row.plan.cancellation())?;
                // The host may have blocked it before the acknowledgement reached the store.
                tx.put(
                    &Release {
                        vm: row.plan.vm,
                        operation,
                    },
                    Expect::Absent,
                )?;
                Journal::pending(tx, operation)?.cancel(tx, Phase::Cancelled(cancelled))
            }
            _ => Err(StoreError::Stale),
        }
    }

    pub fn discard(
        &self,
        tx: &mut Tx<'_>,
        plan: Move,
        cancelled: &Signed<Cancellation>,
    ) -> Result<()> {
        self.require(plan.to)?;
        plan.check(self.roster)?;
        if *cancelled
            .verify(plan.source.claimed_key())
            .map_err(Problem::from)?
            != plan.cancellation()
        {
            return Err(StoreError::Stale);
        }
        match load(tx, plan.operation)? {
            Some(row) if row.plan != plan => Err(StoreError::Stale),
            Some(row) => match row.phase {
                Phase::Reserved(_) | Phase::Verified(_) => {
                    Journal::pending(tx, plan.operation)?.cancel(tx, Phase::Discarded)
                }
                Phase::Discarded => Ok(()),
                _ => Err(StoreError::Stale),
            },
            None => {
                // Cancellation can overtake the request to reserve space.
                tx.put(
                    &Journal {
                        plan,
                        phase: Phase::Discarded,
                        previous: None,
                    },
                    Expect::Absent,
                )?;
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests;
