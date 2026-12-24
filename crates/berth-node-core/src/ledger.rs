use std::collections::BTreeMap;

use berth_fleet_core::{Capacity, Refusal};
use berth_types::{Millis, ReservationId, VmId};

/// The node's only record of promised capacity. Overcommit is refused, and every call is
/// idempotent on the VM's id.
#[derive(Clone, Debug)]
pub struct Ledger {
    capacity: Capacity,
    entries: BTreeMap<VmId, Entry>,
}

#[derive(Clone, Debug)]
struct Entry {
    amount: Capacity,
    state: LedgerState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LedgerState {
    /// Lapses at this point of the node's monotonic clock.
    Reserved {
        id: ReservationId,
        until: Millis,
    },
    Committed,
}

impl Ledger {
    pub fn new(capacity: Capacity) -> Self {
        Self {
            capacity,
            entries: BTreeMap::new(),
        }
    }

    pub fn capacity(&self) -> Capacity {
        self.capacity
    }

    pub fn state(&self, vm: &VmId) -> Option<LedgerState> {
        self.entries.get(vm).map(|entry| entry.state)
    }

    pub fn committed(&self) -> impl Iterator<Item = (&VmId, &Capacity)> {
        self.entries
            .iter()
            .filter(|(_, entry)| entry.state == LedgerState::Committed)
            .map(|(vm, entry)| (vm, &entry.amount))
    }

    pub fn free(&self, _now: Millis) -> Capacity {
        todo!()
    }

    pub fn reserve(
        &mut self,
        _vm: VmId,
        _id: ReservationId,
        _amount: Capacity,
        _now: Millis,
    ) -> Result<ReservationId, Refusal> {
        todo!()
    }

    /// Fails when the reservation lapsed or belongs to another VM.
    pub fn commit(&mut self, _vm: &VmId, _id: &ReservationId, _now: Millis) -> Result<(), Refusal> {
        todo!()
    }

    /// For VMs that already run when berthd starts. Never refused, even above capacity.
    pub fn adopt(&mut self, _vm: VmId, _amount: Capacity) {
        todo!()
    }

    pub fn resize(&mut self, _vm: &VmId, _amount: Capacity, _now: Millis) -> Result<(), Refusal> {
        todo!()
    }

    pub fn release(&mut self, vm: &VmId) -> bool {
        self.entries.remove(vm).is_some()
    }

    /// Drops lapsed reservations and names them.
    pub fn expire(&mut self, _now: Millis) -> Vec<VmId> {
        todo!()
    }
}
