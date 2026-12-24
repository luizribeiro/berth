use std::collections::BTreeMap;

use berth_auth::Signed;
use berth_types::{Blake3, Epoch, NodeId, UnixMillis};

use crate::{
    Change, Genesis, Origin, Removed, Roster, RosterError, RosterOp, Tombstone, state::State,
};

/// The signed records behind a [`Roster`], in the form in which nodes store and exchange them.
#[derive(Clone, Debug)]
pub struct ChainStore {
    genesis: Signed<Genesis>,
    changes: Vec<Signed<Change>>,
    tombstones: BTreeMap<Removed, Signed<Tombstone>>,
    roster: Roster,
}

impl ChainStore {
    pub fn new(genesis: Signed<Genesis>) -> Result<Self, RosterError> {
        Ok(Self {
            roster: Roster::genesis(&genesis)?,
            genesis,
            changes: Vec::new(),
            tombstones: BTreeMap::new(),
        })
    }

    /// Verifies everything again. `high` is the highest head that this node ever had, stored apart
    /// from the chain, so that a restored backup cannot bring back a revoked key.
    pub fn load(
        genesis: Signed<Genesis>,
        changes: Vec<Signed<Change>>,
        tombstones: impl IntoIterator<Item = Signed<Tombstone>>,
        high: Option<(Epoch, u64)>,
    ) -> Result<Self, RosterError> {
        let state = State::replay(&genesis, &changes)?;
        if high.is_some_and(|high| (state.epoch, state.seq) < high) {
            return Err(RosterError::RolledBack);
        }
        let tombstones = (tombstones.into_iter())
            .map(|tombstone| Ok((state.removal(&tombstone, true)?, tombstone)))
            .collect::<Result<BTreeMap<_, _>, RosterError>>()?;
        Ok(Self {
            roster: Roster::new(state, tombstones.keys().copied().collect()),
            genesis,
            changes,
            tombstones,
        })
    }

    pub fn roster(&self) -> &Roster {
        &self.roster
    }

    pub fn genesis(&self) -> &Signed<Genesis> {
        &self.genesis
    }

    pub fn changes(&self) -> &[Signed<Change>] {
        &self.changes
    }

    pub fn tombstones(&self) -> impl Iterator<Item = &Signed<Tombstone>> {
        self.tombstones.values()
    }

    /// Every change after the one with the number `seq`.
    pub fn after(&self, seq: u64) -> &[Signed<Change>] {
        let from = usize::try_from(seq).unwrap_or(usize::MAX);
        self.changes.get(from..).unwrap_or_default()
    }

    pub fn append(&mut self, change: Signed<Change>) -> Result<(), RosterError> {
        self.roster.apply(&change)?;
        self.changes.push(change);
        Ok(())
    }

    /// Returns whether the removal is new, so that it is passed on only once.
    pub fn bury(&mut self, tombstone: Signed<Tombstone>) -> Result<bool, RosterError> {
        let what = self.roster.state().removal(&tombstone, false)?;
        let new = self.roster.bury(&tombstone)?;
        if new {
            self.tombstones.insert(what, tombstone);
        }
        Ok(new)
    }

    /// The change with which an authority makes `node` the home and drops everything after the
    /// change with the number `last_good`.
    pub fn transfer_home(&self, node: NodeId, last_good: u64, at: UnixMillis) -> Change {
        let last_good = last_good.min(self.changes.len() as u64);
        Change {
            seq: last_good + 1,
            prev: self.digest_at(last_good),
            ..(self.roster).next(RosterOp::TransferHome { node }, at, Origin::Authority)
        }
    }

    /// The digest that a change after number `seq` must name as the one before it.
    fn digest_at(&self, seq: u64) -> Blake3 {
        let before = usize::try_from(seq).ok().and_then(|seq| seq.checked_sub(1));
        (before.and_then(|at| self.changes.get(at)))
            .map_or_else(|| self.genesis.digest(), Signed::digest)
    }
}

#[cfg(test)]
mod tests {
    use berth_auth::{KeyDirectory as _, SignerId, VerifyError};
    use berth_types::TokenId;

    use super::*;
    use crate::testing::{ATTIC, CI, HOME, Lab, ROOT, name, node, public, put_user};

    fn ci() -> SignerId {
        SignerId::Token(TokenId::from_digest(&public(CI).digest()))
    }

    fn same(left: &ChainStore, right: &ChainStore) -> bool {
        left.changes == right.changes && left.roster == right.roster
    }

    #[test]
    fn a_stored_chain_is_checked_again() {
        let mut lab = Lab::new();
        lab.bury(Removed::Key(ci()));
        let store = &lab.0;
        let (epoch, seq, _) = store.roster().head();
        let load = |changes: &[Signed<Change>], high| {
            let stones = store.tombstones().cloned();
            ChainStore::load(store.genesis().clone(), changes.to_vec(), stones, high)
        };
        let loaded = load(store.changes(), Some((epoch, seq))).unwrap();
        assert!(same(&loaded, store));

        let shorter = &store.changes()[..store.changes().len() - 1];
        let error = load(shorter, Some((epoch, seq))).unwrap_err();
        assert_eq!(error, RosterError::RolledBack);
        load(shorter, None).unwrap();
        let mut swapped = store.changes().to_vec();
        swapped.swap(2, 3);
        assert!(matches!(
            load(&swapped, None).unwrap_err(),
            RosterError::OutOfOrder { .. }
        ));
    }

    #[test]
    fn a_burial_outlives_the_authority_that_signed_it() {
        let mut lab = Lab::new();
        let add = RosterOp::AddAuthority {
            key: public(11),
            name: name("spare"),
            assurance: crate::Assurance::Hardware,
        };
        lab.push(ROOT, add);
        let stone = lab.tombstone(11, Removed::Key(ci()));
        lab.0.bury(stone.clone()).unwrap();
        lab.push(ROOT, RosterOp::RemoveAuthority { key: public(11) });
        let store = &lab.0;
        let stones = store.tombstones().cloned();
        let changes = store.changes().to_vec();
        let loaded = ChainStore::load(store.genesis().clone(), changes, stones, None).unwrap();
        assert!(same(&loaded, store));
        assert!(loaded.roster().key(&ci()).unwrap().revoked);

        let late = lab.tombstone(11, Removed::Node(node(ATTIC)));
        assert_eq!(lab.0.bury(late), Err(RosterError::NotAllowed));
    }

    #[test]
    fn any_changed_bit_in_a_chain_is_noticed() {
        let mut lab = Lab::new();
        let old = lab.clone();
        lab.push(HOME, put_user("carol"));
        let good = lab.0.after(old.roster().head().1)[0].to_token();
        for at in (0..good.len()).step_by(7) {
            let mut bent = good.clone().into_bytes();
            bent[at] = if bent[at] == b'A' { b'B' } else { b'A' };
            let bent = String::from_utf8(bent).unwrap();
            let Ok(bent) = Signed::<Change>::from_token(&bent) else {
                continue;
            };
            let mut store = old.0.clone();
            store.append(bent).unwrap_err();
            assert!(same(&store, &old.0));
        }
        let garbage = Signed::<Change>::from_token("AAAA").unwrap_err();
        assert!(matches!(garbage, VerifyError::Malformed), "{garbage}");
    }
}
