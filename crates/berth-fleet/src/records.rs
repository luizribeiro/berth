//! What berth-fleet stores.

use berth_auth::Signed;
use berth_fleet_core::{ChainStore, Change, Genesis, InviteGrant, Tombstone};
use berth_store::{Expect, Record, StoreError, Tx};
use berth_types::{FleetId, InviteId, UnixMillis};
use serde::{Deserialize, Serialize};

use crate::errors::internal;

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

/// What was stored of the chain. `None` if this node has never been in a fleet.
pub fn stored_chain(tx: &Tx<'_>) -> Result<Option<StoredChain>, StoreError> {
    let Some(genesis) = tx.get::<GenesisRecord>("genesis")? else {
        return Ok(None);
    };
    let changes = tx.list::<ChangeRecord>()?;
    let tombstones = tx.list::<TombstoneRecord>()?;
    Ok(Some(StoredChain {
        genesis: genesis.record.genesis,
        changes: changes.into_iter().map(|row| row.record.change).collect(),
        tombstones: (tombstones.into_iter())
            .map(|row| row.record.tombstone)
            .collect(),
    }))
}

pub struct StoredChain {
    pub genesis: Signed<Genesis>,
    pub changes: Vec<Signed<Change>>,
    pub tombstones: Vec<Signed<Tombstone>>,
}

/// Stores the difference between two states of one fleet. A removal whose authority was left behind
/// stays, or a crash before the new [`HighWater`] is written would look like an old copy.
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
