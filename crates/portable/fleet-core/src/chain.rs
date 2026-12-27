use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
};

use berth_auth::{KeyDirectory as _, PublicKey, Signed, SignerId};
use berth_types::{Blake3, DeviceId, Epoch, NodeId, UnixMillis};

use crate::{
    Change, Genesis, KeyEvidence, Origin, Removed, Roster, RosterError, RosterOp, Tombstone,
    state::State,
};

/// Two authorities may sign the same removal. Each copy is kept, because a new epoch can leave one of
/// the authorities behind.
type Burials = BTreeMap<(Removed, PublicKey), Signed<Tombstone>>;

/// The signed records behind a [`Roster`], in the form in which nodes store and exchange them.
#[derive(Clone, Debug)]
pub struct ChainStore {
    genesis: Signed<Genesis>,
    changes: Vec<Signed<Change>>,
    tombstones: Burials,
    roster: Roster,
}

/// What [`follow`] made of the changes that another node sent.
#[derive(Clone, Debug)]
pub struct Followed {
    pub chain: ChainStore,
    /// How many of the last changes in `chain` are new.
    pub added: usize,
    /// Changes that a new epoch left behind. [`RosterOp::removal`] says which keys come back with
    /// them, unless an authority buries those.
    pub dropped: Vec<Signed<Change>>,
    /// Removals that nobody can check any more, because a new epoch left the change behind that
    /// added their authority. What they removed is back.
    pub forgotten: Vec<Removed>,
    /// Why the rest of the incoming changes was not taken.
    pub stopped: Option<RosterError>,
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
        Self::with(genesis, changes, tombstones, state)
    }

    /// Leaves out the removals of authorities that the chain does not know.
    fn with(
        genesis: Signed<Genesis>,
        changes: Vec<Signed<Change>>,
        signed: impl IntoIterator<Item = Signed<Tombstone>>,
        state: State,
    ) -> Result<Self, RosterError> {
        let mut tombstones = Burials::new();
        for tombstone in signed {
            match state.removal(&tombstone, true) {
                Ok(what) => drop(tombstones.insert((what, *tombstone.claimed_key()), tombstone)),
                Err(RosterError::NotAllowed) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(Self {
            roster: Roster::new(state, tombstones.keys().map(|(what, _)| *what).collect()),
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

    /// Whether the change with this number is the one with this digest. Number 0 is the genesis.
    pub fn has(&self, seq: u64, digest: &Blake3) -> bool {
        seq <= self.changes.len() as u64 && self.digest_at(seq) == *digest
    }

    pub fn append(&mut self, change: Signed<Change>) -> Result<(), RosterError> {
        self.roster.apply(&change)?;
        self.changes.push(change);
        Ok(())
    }

    /// Returns whether this authority's word for the removal is new, so that it is passed on only
    /// once.
    pub fn bury(&mut self, tombstone: Signed<Tombstone>) -> Result<bool, RosterError> {
        let what = self.roster.state().removal(&tombstone, false)?;
        self.roster.bury(&tombstone)?;
        let signed = self.tombstones.entry((what, *tombstone.claimed_key()));
        let new = matches!(signed, Entry::Vacant(_));
        signed.or_insert(tombstone);
        Ok(new)
    }

    /// The keys that are in the fleet only by the word of the device, or of others that it let in.
    /// They outlive it: the device may have been lost long after its owner approved them.
    pub fn approved_by(&self, removed: &Removed) -> BTreeSet<SignerId> {
        let device = match removed {
            Removed::Key(id) => Some(*id),
            Removed::Invite(id) => self.roster.joined_with(id),
            Removed::Node(_) => None,
        };
        let mut approved = BTreeSet::new();
        let ops = (self.changes.iter()).filter_map(|change| change.peek_unverified().ok());
        for op in ops.map(|change| change.op) {
            let RosterOp::AddKey { key, evidence } = op else {
                continue;
            };
            let by = match &evidence {
                KeyEvidence::Invite { invite, .. } => Some(invite.claimed_key()),
                KeyEvidence::Binding(binding) => Some(binding.claimed_key()),
                KeyEvidence::HomeAuthority => None,
            };
            let by = by.map(|key| SignerId::Device(DeviceId::from_digest(&key.digest())));
            // An authority may have approved the key again.
            if by.is_some_and(|by| Some(by) == device || approved.contains(&by)) {
                approved.insert(key.id());
            } else {
                approved.remove(&key.id());
            }
        }
        let is_gone = |id: &SignerId| self.roster.key(id).is_none_or(|key| key.revoked);
        approved.retain(|id| Some(*id) != device && !is_gone(id));
        approved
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

/// Decides which changes to follow when another node sends some. `incoming` is a run of changes in
/// order, the first of which follows genesis or a change that this node has. It must reach the other
/// node's head, because a run that ends before the change of epoch looks like a fork.
///
/// The highest epoch wins, because only an authority can open one. If two were opened with the same
/// number, the opening with the smaller digest wins, so every node decides alike. Within an epoch
/// there is one home node and no choice: a fork there is refused.
///
/// Changes are dropped only for an authority that this node still knows as one. A key could otherwise
/// go back to before its own removal.
pub fn follow(chain: &ChainStore, incoming: &[Signed<Change>]) -> Result<Followed, RosterError> {
    let unchanged = |stopped| Followed {
        chain: chain.clone(),
        added: 0,
        dropped: Vec::new(),
        forgotten: Vec::new(),
        stopped,
    };
    let Some(first) = incoming.first() else {
        return Ok(unchanged(None));
    };
    let known = chain.changes.len() as u64;
    // Its signature is checked below, against the state that it follows.
    let base = match first.peek_unverified() {
        Ok(first) => {
            let base = first.seq.checked_sub(1).filter(|base| *base <= known);
            let base = base.ok_or(RosterError::OutOfOrder {
                expected: known + 1,
                got: first.seq,
            })?;
            if first.prev != chain.digest_at(base) {
                return Err(RosterError::Fork);
            }
            base
        }
        // One that this version cannot read is the next one, because all others are here.
        Err(_) => known,
    };
    let after = chain.after(base);
    let same = (after.iter().zip(incoming))
        .take_while(|(own, other)| own.digest() == other.digest())
        .count();
    let (dropped, incoming) = (&after[same..], &incoming[same..]);
    let kept = &chain.changes[..chain.changes.len() - dropped.len()];
    if incoming.is_empty() {
        return Ok(unchanged(None));
    }

    let ours = chain.roster.state();
    let mut state = if dropped.is_empty() {
        ours.clone()
    } else {
        State::replay(&chain.genesis, kept)?
    };
    let (mut verified, mut vouched) = (0, 0);
    let mut stopped = None;
    let mut opener = None;
    // Whoever was the home once can go on signing on a branch of its own.
    let mut is_told = dropped.is_empty();
    for change in incoming {
        // An authority that signs a change has seen the ones before it. What a buried home signed
        // after the last such change has nobody else's word for it.
        let has_word = state.authorities.contains_key(change.claimed_key())
            || !state.is_buried(&state.home, chain.roster.buried());
        if let Err(error) = state.advance(change) {
            is_told |= ours.authorities.contains_key(change.claimed_key());
            stopped = Some(if has_word {
                error
            } else {
                RosterError::NotAllowed
            });
            break;
        }
        verified += 1;
        if state.opening == state.head {
            opener.get_or_insert(change.claimed_key());
        }
        if has_word {
            vouched = verified;
        }
    }
    if vouched < verified {
        stopped.get_or_insert(RosterError::NotAllowed);
    }
    let left_aside = |stopped| match stopped {
        Some(RosterError::Outdated) if !is_told => unchanged(Some(RosterError::Fork)),
        stopped => unchanged(stopped),
    };
    if vouched == 0 {
        return Ok(left_aside(stopped));
    }
    let changes = [kept, &incoming[..vouched]].concat();
    if vouched < incoming.len() {
        state = State::replay(&chain.genesis, &changes)?;
    }
    if !dropped.is_empty() {
        if opener.is_some_and(|key| !ours.authorities.contains_key(key)) {
            return Err(RosterError::NotAllowed);
        }
        let wins = match state.epoch.cmp(&ours.epoch) {
            Ordering::Equal if state.opening == ours.opening => return Err(RosterError::Fork),
            Ordering::Equal => state.opening < ours.opening,
            other => other.is_gt(),
        };
        if !wins {
            return Ok(left_aside(stopped));
        }
    }
    let tombstones = chain.tombstones().cloned();
    let followed = ChainStore::with(chain.genesis.clone(), changes, tombstones, state)?;
    let forgotten = (chain.roster.buried()).difference(followed.roster.buried());
    Ok(Followed {
        added: vouched,
        dropped: dropped.to_vec(),
        forgotten: forgotten.copied().collect(),
        stopped,
        chain: followed,
    })
}

#[cfg(test)]
mod tests {
    use berth_auth::VerifyError;
    use berth_types::TokenId;
    use proptest::prelude::*;

    use super::*;
    use crate::testing::{
        ALICE, ATTIC, CELLAR, CI, HOME, Lab, NOW, ROOT, add_key, device, name, newer, node, public,
        put_user, sign,
    };

    fn ci() -> SignerId {
        SignerId::Token(TokenId::from_digest(&public(CI).digest()))
    }

    /// An authority moves the home and drops everything after the change `last_good`.
    fn moved(lab: &Lab, to: u8, last_good: u64) -> Lab {
        let transfer = sign(ROOT, &lab.0.transfer_home(node(to), last_good, NOW));
        let followed = follow(&lab.0, &[transfer]).unwrap();
        assert_eq!((followed.added, followed.stopped), (1, None));
        Lab(followed.chain)
    }

    fn same(left: &ChainStore, right: &ChainStore) -> bool {
        left.changes == right.changes && left.roster == right.roster
    }

    /// As a node has it after a restart.
    fn loaded(chain: &ChainStore) -> ChainStore {
        let (epoch, seq, _) = chain.roster().head();
        let stones = chain.tombstones().cloned();
        let changes = chain.changes().to_vec();
        ChainStore::load(chain.genesis().clone(), changes, stones, Some((epoch, seq))).unwrap()
    }

    /// Adds the authority with the key 11.
    fn spare() -> RosterOp {
        RosterOp::AddAuthority {
            key: public(11),
            name: name("spare"),
            assurance: crate::Assurance::Hardware,
        }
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
    fn a_chain_knows_which_heads_it_had() {
        let mut lab = Lab::new();
        let (_, seq, head) = lab.roster().head();
        lab.push(HOME, put_user("carol"));
        assert!(lab.0.has(seq, &head));
        assert!(lab.0.has(0, &lab.0.genesis().digest()));
        assert!(!lab.0.has(seq + 1, &head));
        let (_, seq, head) = lab.roster().head();
        assert!(!moved(&lab, ATTIC, seq - 1).0.has(seq, &head));
        assert!(!lab.0.has(u64::MAX, &head));
    }

    #[test]
    fn a_burial_outlives_the_authority_that_signed_it() {
        let mut lab = Lab::new();
        lab.push(ROOT, spare());
        let stone = lab.tombstone(11, Removed::Key(ci()));
        lab.0.bury(stone.clone()).unwrap();
        lab.push(ROOT, RosterOp::RemoveAuthority { key: public(11) });
        let loaded = loaded(&lab.0);
        assert!(same(&loaded, &lab.0));
        assert!(loaded.roster().key(&ci()).unwrap().revoked);

        let late = lab.tombstone(11, Removed::Node(node(ATTIC)));
        assert_eq!(lab.0.bury(late), Err(RosterError::NotAllowed));
    }

    #[test]
    fn a_burial_ends_with_an_authority_that_a_new_epoch_leaves_behind() {
        let mut lab = Lab::new();
        let seq = lab.roster().head().1;
        lab.push(ROOT, spare());
        let what = Removed::Key(ci());
        assert!(lab.0.bury(lab.tombstone(11, what)).unwrap());
        let transfer = sign(ROOT, &lab.0.transfer_home(node(ATTIC), seq, NOW));
        let followed = follow(&lab.0, std::slice::from_ref(&transfer)).unwrap();
        assert_eq!(followed.forgotten, [what]);
        assert!(!followed.chain.roster().key(&ci()).unwrap().revoked);
        assert!(same(&loaded(&followed.chain), &followed.chain));

        // The word of an authority that stays keeps it.
        assert!(lab.bury(what));
        assert!(!lab.bury(what));
        let followed = follow(&lab.0, &[transfer]).unwrap();
        assert_eq!(followed.forgotten, []);
        assert!(followed.chain.roster().key(&ci()).unwrap().revoked);
        assert!(same(&loaded(&followed.chain), &followed.chain));
    }

    #[test]
    fn what_a_stolen_device_let_in_is_known() {
        let mut lab = Lab::new();
        let id = |n: u8| SignerId::Device(DeviceId::from_digest(&public(n).digest()));
        let laptop = Removed::Key(id(ALICE));
        assert_eq!(lab.0.approved_by(&laptop), [].into());
        let approve = |lab: &mut Lab, by: u8, called: &str, n: u8| {
            let grant = device("alice", called, n);
            let binding = lab.binding(by, &grant);
            lab.push(HOME, add_key(&grant, binding));
        };
        approve(&mut lab, ALICE, "phone", 30);
        approve(&mut lab, 30, "tablet", 31);
        approve(&mut lab, ROOT, "desk", 32);
        approve(&mut lab, 32, "watch", 33);
        assert_eq!(lab.0.approved_by(&laptop), [id(30), id(31)].into());
        assert_eq!(lab.0.approved_by(&Removed::Node(node(ATTIC))), [].into());
        lab.bury(laptop);
        assert_eq!(lab.0.approved_by(&laptop), [id(30), id(31)].into());
        lab.push(HOME, RosterOp::RevokeKey { id: id(30) });
        assert_eq!(lab.0.approved_by(&laptop), [id(31)].into());
    }

    #[test]
    fn a_node_that_was_away_catches_up() {
        let mut lab = Lab::new();
        let old = lab.clone();
        for user in ["carol", "dave"] {
            lab.push(HOME, put_user(user));
        }
        let seq = old.roster().head().1;
        // Overlapping with what the node has is fine.
        for (from, added) in [(seq, 2), (seq - 3, 2), (0, 2)] {
            let followed = follow(&old.0, lab.0.after(from)).unwrap();
            assert_eq!((followed.added, followed.stopped), (added, None));
            assert!(followed.dropped.is_empty());
            assert!(same(&followed.chain, &lab.0));
        }
        let followed = follow(&lab.0, old.0.changes()).unwrap();
        assert_eq!(followed.added, 0);
        assert!(same(&followed.chain, &lab.0));
        assert_eq!(follow(&lab.0, &[]).unwrap().added, 0);

        let gap = follow(&old.0, lab.0.after(seq + 1)).unwrap_err();
        let expected = RosterError::OutOfOrder {
            expected: seq + 1,
            got: seq + 2,
        };
        assert_eq!(gap, expected);
    }

    #[test]
    fn a_fork_within_an_epoch_is_refused() {
        let base = Lab::new();
        let (mut left, mut right) = (base.clone(), base.clone());
        left.push(HOME, put_user("carol"));
        right.push(HOME, put_user("dave"));
        right.push(HOME, put_user("erin"));
        let seq = base.roster().head().1;
        for (own, other) in [(&left, &right), (&right, &left)] {
            let error = follow(&own.0, other.0.after(seq)).unwrap_err();
            assert_eq!(error, RosterError::Fork);
        }
        let error = follow(&left.0, right.0.after(seq + 1)).unwrap_err();
        assert_eq!(error, RosterError::Fork);
    }

    #[test]
    fn the_changes_before_a_bad_one_are_kept() {
        let mut lab = Lab::new();
        let old = lab.clone();
        lab.push(HOME, put_user("carol"));
        let good = lab.0.after(old.roster().head().1)[0].clone();
        let forged = sign(ATTIC, &lab.change(put_user("dave")));
        let followed = follow(&old.0, &[good, forged]).unwrap();
        assert_eq!(followed.added, 1);
        assert_eq!(followed.stopped, Some(RosterError::NotAllowed));
        assert!(same(&followed.chain, &lab.0));
    }

    #[test]
    fn a_change_that_nobody_here_can_read_is_no_mistake_of_the_sender() {
        let mut lab = Lab::new();
        let newer = |lab: &Lab, by| newer(by, lab.change(put_user("carol")));
        for by in [HOME, ROOT] {
            let last = [newer(&lab, by)];
            for incoming in [last.to_vec(), [lab.0.changes(), &last].concat()] {
                let followed = follow(&lab.0, &incoming).unwrap();
                assert_eq!(followed.stopped, Some(RosterError::Outdated));
                assert!(same(&followed.chain, &lab.0));
            }
        }
        let mut bent = newer(&lab, HOME).to_token().into_bytes();
        let last = bent.len() - 2;
        bent[last] = if bent[last] == b'A' { b'B' } else { b'A' };
        let bent = Signed::from_token(&String::from_utf8(bent).unwrap()).unwrap();
        let stopped = |lab: &Lab, last| follow(&lab.0, &[last]).unwrap().stopped.unwrap();
        assert!(matches!(stopped(&lab, bent), RosterError::Signature(_)));
        let stranger = newer(&lab, ATTIC);
        assert_eq!(stopped(&lab, stranger), RosterError::NotAllowed);

        // A home that was replaced convinces nobody, wherever its branch begins.
        let seq = lab.roster().head().1;
        let after = moved(&lab, ATTIC, seq);
        let mut old = lab.clone();
        for _ in 0..2 {
            let branch = [old.0.changes(), &[newer(&old, HOME)]].concat();
            let followed = follow(&after.0, &branch).unwrap();
            assert_eq!(followed.stopped, Some(RosterError::Fork));
            old.push(HOME, put_user("mallory"));
        }
        let branch = [after.0.changes(), &[newer(&after, ATTIC)]].concat();
        let followed = follow(&lab.0, &branch).unwrap();
        let outdated = Some(RosterError::Outdated);
        assert_eq!((followed.added, followed.stopped), (1, outdated));

        lab.bury(Removed::Node(node(HOME)));
        let last = newer(&lab, HOME);
        assert_eq!(stopped(&lab, last), RosterError::NotAllowed);
    }

    #[test]
    fn a_new_epoch_drops_what_a_stolen_home_signed() {
        let good = Lab::new();
        let last_good = good.roster().head().1;
        let mut stolen = good.clone();
        stolen.push(HOME, RosterOp::RevokeKey { id: ci() });
        stolen.push(HOME, put_user("mallory"));
        let after = moved(&stolen, CELLAR, last_good);
        assert_eq!(after.roster().head().0, Epoch(1));
        assert_eq!(after.roster().home(), node(CELLAR));

        let followed = follow(&stolen.0, after.0.after(last_good)).unwrap();
        assert!(same(&followed.chain, &after.0));
        assert_eq!(followed.dropped, stolen.0.after(last_good));
        let removals: Vec<_> = (followed.dropped.iter())
            .filter_map(|change| change.peek_unverified().unwrap().op.removal())
            .collect();
        assert_eq!(removals, [Removed::Key(ci())]);
        assert!(!after.roster().policy().users.contains_key(&name("mallory")));

        // The old home goes on, and nobody listens.
        let mut deaf = stolen.clone();
        for user in ["trudy", "eve"] {
            deaf.push(HOME, put_user(user));
        }
        let followed = follow(&after.0, deaf.0.after(last_good)).unwrap();
        assert_eq!(followed.added, 0);
        assert!(same(&followed.chain, &after.0));
        let mut continued = after.clone();
        let result = continued.try_push(HOME, put_user("eve"));
        assert_eq!(result, Err(RosterError::NotAllowed));
    }

    #[test]
    fn a_removed_authority_cannot_go_back_to_before_its_removal() {
        let mut lab = Lab::new();
        lab.push(ROOT, spare());
        let before = lab.clone();
        let seq = before.roster().head().1;
        lab.push(ROOT, RosterOp::RemoveAuthority { key: public(11) });

        let transfer = before.0.transfer_home(node(ATTIC), seq, NOW);
        let mut stolen = before.clone();
        stolen.0.append(sign(11, &transfer)).unwrap();
        // An authority of its own choice does not help it either.
        let friend = RosterOp::AddAuthority {
            key: public(12),
            name: name("friend"),
            assurance: crate::Assurance::Hardware,
        };
        stolen.push(11, friend);
        stolen.push(12, RosterOp::TransferHome { node: node(CELLAR) });
        let error = follow(&lab.0, stolen.0.changes()).unwrap_err();
        assert_eq!(error, RosterError::NotAllowed);

        // Whoever has not heard of the removal follows, until an authority opens a higher epoch.
        let fooled = follow(&before.0, stolen.0.changes()).unwrap().chain;
        assert!(same(&fooled, &stolen.0));
        let mut healed = lab.clone();
        let transfer = Change {
            epoch: Epoch(9),
            ..lab.0.transfer_home(node(HOME), seq + 1, NOW)
        };
        healed.0.append(sign(ROOT, &transfer)).unwrap();
        let followed = follow(&fooled, healed.0.changes()).unwrap();
        assert!(same(&followed.chain, &healed.0));
    }

    #[test]
    fn nobody_follows_a_buried_home() {
        let base = Lab::new();
        let mut warned = base.clone();
        warned.bury(Removed::Node(node(HOME)));
        let mut stolen = base.clone();
        stolen.push(HOME, put_user("mallory"));
        let seq = base.roster().head().1;
        let followed = follow(&warned.0, stolen.0.after(seq)).unwrap();
        assert_eq!(followed.added, 0);
        assert_eq!(followed.stopped, Some(RosterError::NotAllowed));

        // An authority's word covers what came before it and nothing after.
        let mut witnessed = stolen.clone();
        witnessed.push(ROOT, spare());
        let mut more = witnessed.clone();
        more.push(HOME, put_user("trudy"));
        let followed = follow(&warned.0, more.0.after(seq)).unwrap();
        assert_eq!(followed.added, 2);
        assert_eq!(followed.stopped, Some(RosterError::NotAllowed));
        witnessed.bury(Removed::Node(node(HOME)));
        assert!(same(&followed.chain, &witnessed.0));

        // With an authority's change after it, the same change has a witness.
        let after = moved(&stolen, CELLAR, stolen.roster().head().1);
        let followed = follow(&warned.0, after.0.after(seq)).unwrap();
        assert_eq!((followed.added, followed.stopped), (2, None));
        assert!(
            followed
                .chain
                .roster()
                .policy()
                .users
                .contains_key(&name("mallory"))
        );
        assert_eq!(followed.chain.roster().node(&node(HOME)), None);
    }

    #[test]
    fn nodes_agree_on_one_of_two_openings() {
        let base = Lab::new();
        let seq = base.roster().head().1;
        let mut left = moved(&base, ATTIC, seq);
        left.push(ATTIC, put_user("carol"));
        let right = moved(&base, CELLAR, seq);
        let by_left = follow(&left.0, right.0.after(seq)).unwrap();
        let by_right = follow(&right.0, left.0.after(seq)).unwrap();
        assert!(same(&by_left.chain, &by_right.chain));
        let openings = [&left, &right].map(|lab| lab.0.after(seq)[0].digest());
        let winner = by_left.chain.after(seq)[0].digest();
        assert_eq!(Some(winner), openings.into_iter().min());
        assert_eq!((by_left.added == 0), (by_right.added != 0));
        assert_eq!(
            by_left.dropped.len() + by_right.dropped.len(),
            by_left.dropped.len().max(1)
        );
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

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        /// Nodes hear of the same branches in any order, and of burials at any time. An authority
        /// that only a lost branch knows signs one of these, and each node can start again.
        #[test]
        fn every_order_of_news_ends_in_the_same_roster(
            order in Just((0..6usize).collect::<Vec<_>>()).prop_shuffle(),
        ) {
            let base = Lab::new();
            let seq = base.roster().head().1;
            let mut stolen = base.clone();
            stolen.push(HOME, put_user("mallory"));
            let mut attic = moved(&stolen, ATTIC, seq);
            attic.push(ROOT, spare());
            let by_spare = attic.tombstone(11, Removed::Node(node(HOME)));
            let cellar = moved(&stolen, CELLAR, seq + 1);
            let mut last = moved(&attic, CELLAR, seq + 1);
            last.push(CELLAR, RosterOp::RemoveNode { node: node(HOME) });

            let branches = [&stolen, &attic, &cellar, &last];
            let mut node_state = base;
            for event in order {
                match branches.get(event) {
                    Some(branch) => {
                        // A refusal is as good as a branch that lost.
                        if let Ok(followed) = follow(&node_state.0, branch.0.changes()) {
                            node_state = Lab(followed.chain);
                        }
                    }
                    None if event == 4 => drop(node_state.bury(Removed::Key(ci()))),
                    None => drop(node_state.0.bury(by_spare.clone())),
                }
                prop_assert!(same(&loaded(&node_state.0), &node_state.0));
            }
            last.bury(Removed::Key(ci()));
            prop_assert!(same(&node_state.0, &last.0));
        }
    }
}
