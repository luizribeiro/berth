//! What berth-fleet stores.

use std::collections::BTreeSet;

use berth_api::NodeSettings;
use berth_auth::{Principal, Signed};
use berth_fleet_core::{ChainStore, Change, Genesis, InviteGrant, Tombstone};
use berth_service::ManagedBinding;
use berth_store::{Expect, Record, StoreError, Tx};
use berth_types::{
    Blake3, Epoch, FleetId, Generation, InviteId, Manager, NodeId, ReservationId, UnixMillis, VmId,
};
use serde::{Deserialize, Serialize};

use crate::errors::internal;

/// The only key of a kind that has one record.
pub const ONLY: &str = "own";

macro_rules! record {
    ($type:ty, $kind:literal, |$record:ident| $key:expr) => {
        impl Record for $type {
            const KIND: &'static str = $kind;
            const SCHEMA: u16 = 1;

            fn key(&self) -> String {
                let $record = self;
                $key
            }
        }
    };
}

/// Deletes a record that may be gone already.
pub fn forget<R: Record>(tx: &mut Tx<'_>, key: &str) -> Result<(), StoreError> {
    match tx.delete::<R>(key, Expect::Any) {
        Err(StoreError::Missing) => Ok(()),
        done => done,
    }
}

/// The first link of the chain of the fleet that this node is in.
#[derive(Serialize, Deserialize)]
pub struct GenesisRecord {
    pub genesis: Signed<Genesis>,
}

record!(GenesisRecord, "fleet", |_record| "genesis".to_owned());

#[derive(Serialize, Deserialize)]
pub struct ChangeRecord {
    pub seq: u64,
    pub change: Signed<Change>,
}

// The digits keep the changes in their order.
record!(ChangeRecord, "rosterChange", |record| change_key(
    record.seq
));

fn change_key(seq: u64) -> String {
    format!("{seq:020}")
}

#[derive(Serialize, Deserialize)]
pub struct TombstoneRecord {
    pub tombstone: Signed<Tombstone>,
}

record!(TombstoneRecord, "rosterTombstone", |record| record
    .tombstone
    .digest()
    .to_string());

/// The newest state of the fleet that this node ever had. A copy of the database that is older than
/// this would bring revoked keys back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HighWater {
    pub fleet: FleetId,
    pub epoch: Epoch,
    pub seq: u64,
    /// The chain says nothing of a removal until the home node has written it down there.
    pub tombstones: BTreeSet<Blake3>,
}

impl HighWater {
    pub fn of(chain: &ChainStore) -> Self {
        let (epoch, seq, _) = chain.roster().head();
        Self {
            fleet: chain.roster().fleet_id(),
            epoch,
            seq,
            tombstones: chain.tombstones().map(Signed::digest).collect(),
        }
    }
}

/// The chain of a fleet that this node has left. It explains who allowed what before.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormerFleet {
    pub fleet: FleetId,
    pub left_at: UnixMillis,
    pub genesis: Signed<Genesis>,
    pub changes: Vec<Signed<Change>>,
    pub tombstones: Vec<Signed<Tombstone>>,
}

record!(FormerFleet, "formerFleet", |record| record
    .fleet
    .to_string());

/// An invite that was announced here. Its state is in the roster.
#[derive(Serialize, Deserialize)]
pub struct InviteRecord {
    pub id: InviteId,
    pub invite: Signed<InviteGrant>,
}

record!(InviteRecord, "invite", |record| record.id.to_string());

/// The invite with which this node joined its fleet. The token file may stay where it is.
#[derive(Serialize, Deserialize)]
pub struct UsedInvite {
    pub id: InviteId,
}

record!(UsedInvite, "usedInvite", |record| record.id.to_string());

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsRecord {
    pub settings: NodeSettings,
    pub generation: Generation,
    pub managed_by: Option<Manager>,
    pub created_at: UnixMillis,
}

record!(SettingsRecord, "nodeSettings", |_record| ONLY.to_owned());

/// How much of the relay's log is in the audit log.
#[derive(Serialize, Deserialize)]
pub struct RelayLogRecord {
    pub read: u64,
}

record!(RelayLogRecord, "relayLog", |_record| ONLY.to_owned());

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindingRecord(pub ManagedBinding);

record!(BindingRecord, "managedBinding", |record| {
    ManagedBinding::key(&record.0.manager, &record.0.project, &record.0.name)
});

/// A reservation that has to be given back. Kept until the node has it, or until it has lapsed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbortRecord {
    pub reservation: ReservationId,
    pub vm: VmId,
    pub node: NodeId,
    pub lapses_at: UnixMillis,
}

record!(AbortRecord, "abort", |record| record
    .reservation
    .to_string());

/// The node that was last told to commit to a VM. Written before it is told, so whoever repeats the
/// create after a crash asks that node, and there are never two of the VM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitRecord {
    pub vm: VmId,
    /// The request is repeated only if both of these are the same.
    pub create: Blake3,
    pub caller: Principal,
    pub node: NodeId,
    pub at: UnixMillis,
    pub state: CommitState,
    /// A guest asked, so the home node counts the VM and has to hear how this ended.
    pub leased: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CommitState {
    /// No answer is known.
    Sent,
    Placed,
}

record!(CommitRecord, "commit", |record| record.vm.to_string());

/// Proofs from before this moment may have been used here. See [`berth_auth::ReplayFloor`].
#[derive(Serialize, Deserialize)]
pub struct FloorRecord {
    pub floor: UnixMillis,
}

record!(FloorRecord, "evidenceFloor", |_record| ONLY.to_owned());

/// What was stored of the chain. `None` if this node has never been in a fleet.
pub fn stored_chain(tx: &Tx<'_>) -> Result<Option<StoredChain>, StoreError> {
    let Some(genesis) = tx.get::<GenesisRecord>("genesis")? else {
        return Ok(None);
    };
    let changes = tx.list::<ChangeRecord>()?;
    let tombstones = tx.list::<TombstoneRecord>()?;
    let former = tx.list::<FormerFleet>()?;
    Ok(Some(StoredChain {
        genesis: genesis.record.genesis,
        changes: changes.into_iter().map(|row| row.record.change).collect(),
        tombstones: (tombstones.into_iter())
            .map(|row| row.record.tombstone)
            .collect(),
        former: former.into_iter().map(|row| row.record.fleet).collect(),
    }))
}

pub struct StoredChain {
    pub genesis: Signed<Genesis>,
    pub changes: Vec<Signed<Change>>,
    pub tombstones: Vec<Signed<Tombstone>>,
    /// The fleets that this node was in before.
    pub former: Vec<FleetId>,
}

/// Stores the difference between two states of one fleet. A removal whose authority was left behind
/// stays, or a crash before the new [`HighWater`] is written would look like an old copy. After that
/// it has to go, see [`drop_forgotten`].
pub fn store_chain(
    tx: &mut Tx<'_>,
    before: &ChainStore,
    after: &ChainStore,
) -> Result<(), StoreError> {
    let same = (before.changes().iter().zip(after.changes()))
        .take_while(|(old, new)| old.digest() == new.digest())
        .count();
    for seq in same..before.changes().len() {
        tx.delete::<ChangeRecord>(&change_key(seq as u64 + 1), Expect::Any)?;
    }
    for (at, change) in after.changes().iter().enumerate().skip(same) {
        let record = ChangeRecord {
            seq: at as u64 + 1,
            change: change.clone(),
        };
        // Whatever is there already was not in memory, so memory is wrong and must not win.
        tx.put(&record, Expect::Absent)?;
    }
    for tombstone in after.tombstones() {
        let record = TombstoneRecord {
            tombstone: tombstone.clone(),
        };
        if tx.get::<TombstoneRecord>(&record.key())?.is_none() {
            tx.put(&record, Expect::Absent)?;
        }
    }
    Ok(())
}

/// Drops the removals that `chain` has forgotten. Their authority may be added again, and would then
/// have removed all of that once more.
pub fn drop_forgotten(tx: &mut Tx<'_>, chain: &ChainStore) -> Result<(), StoreError> {
    let known: BTreeSet<_> = chain.tombstones().map(|one| one.digest()).collect();
    for stored in tx.list::<TombstoneRecord>()? {
        if !known.contains(&stored.record.tombstone.digest()) {
            tx.delete::<TombstoneRecord>(&stored.record.key(), Expect::Any)?;
        }
    }
    Ok(())
}

/// Leaves one fleet for another. The chain of the old one is kept apart.
pub fn replace_chain(
    tx: &mut Tx<'_>,
    before: &ChainStore,
    after: &ChainStore,
    now: UnixMillis,
) -> Result<(), StoreError> {
    let former = FormerFleet {
        fleet: before.roster().fleet_id(),
        left_at: now,
        genesis: before.genesis().clone(),
        changes: before.changes().to_vec(),
        tombstones: before.tombstones().cloned().collect(),
    };
    tx.put(&former, Expect::Any)?;
    for seq in 1..=before.changes().len() as u64 {
        tx.delete::<ChangeRecord>(&change_key(seq), Expect::Any)?;
    }
    for old in tx.list::<TombstoneRecord>()? {
        tx.delete::<TombstoneRecord>(&old.record.key(), Expect::Any)?;
    }
    let genesis = GenesisRecord {
        genesis: after.genesis().clone(),
    };
    tx.put(&genesis, Expect::Any)?;
    let empty =
        ChainStore::new(after.genesis().clone()).map_err(|error| internal(error.to_string()))?;
    store_chain(tx, &empty, after)
}

#[cfg(test)]
mod tests {
    use berth_forms::{Sample, again, forms};

    use super::*;

    #[test]
    fn rows_of_every_version_can_be_read() {
        berth_forms::check_rows!(
            GenesisRecord,
            ChangeRecord,
            TombstoneRecord,
            FormerFleet,
            InviteRecord,
            UsedInvite,
            SettingsRecord,
            RelayLogRecord,
            BindingRecord,
            AbortRecord,
            CommitRecord,
            FloorRecord
        );
    }

    #[test]
    fn a_high_water_mark_of_any_version_can_be_read() {
        let high = HighWater {
            fleet: FleetId::new([7; 16]),
            epoch: Epoch(1),
            seq: 300,
            tombstones: [Blake3::of(b"removal")].into(),
        };
        let samples = [Sample::new(
            "high-water",
            serde_json::to_value(high).unwrap(),
        )];
        forms!("high-water").check(&samples, again::<HighWater>);
    }
}
