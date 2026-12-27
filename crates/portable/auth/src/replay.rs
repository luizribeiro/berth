use std::collections::{BTreeMap, BTreeSet};

use berth_types::{Blake3, UnixMillis, VmId};

use crate::{CLOCK_SKEW, SignerId, VerifyError};

/// How a nonce may be used again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NonceUse {
    Once,
    /// The same create again is the same create, so a lost answer can be asked for again.
    Create {
        vm: VmId,
        body: Blake3,
    },
}

type Nonce = (SignerId, [u8; 16]);

/// Remembers nonces until their proofs expire. Bounded: when full it refuses, it never forgets.
#[derive(Clone, Debug, Default)]
pub struct ReplayCache {
    seen: BTreeMap<Nonce, NonceUse>,
    by_expiry: BTreeSet<(UnixMillis, Nonce)>,
    per_signer: BTreeMap<SignerId, usize>,
    /// Nonces up to here were forgotten. Kept so that a clock that is set back opens no gap.
    forgotten: UnixMillis,
}

impl ReplayCache {
    pub const MAX_ENTRIES: usize = 100_000;
    /// Keeps one signer from locking out all others.
    pub const MAX_PER_SIGNER: usize = 25_000;

    pub fn len(&self) -> usize {
        self.seen.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    pub fn consume(
        &mut self,
        signer: &SignerId,
        nonce: &[u8; 16],
        exp: UnixMillis,
        used_for: NonceUse,
        now: UnixMillis,
    ) -> Result<(), VerifyError> {
        let forget_at = UnixMillis(exp.0.saturating_add(CLOCK_SKEW.0));
        if forget_at <= now.max(self.forgotten) {
            return Err(VerifyError::Expired);
        }
        self.forget(now);
        let key = (*signer, *nonce);
        if let Some(before) = self.seen.get(&key) {
            let same_create = matches!(used_for, NonceUse::Create { .. }) && *before == used_for;
            return if same_create {
                Ok(())
            } else {
                Err(VerifyError::Replayed)
            };
        }
        let of_signer = self.per_signer.entry(*signer).or_default();
        if self.seen.len() >= Self::MAX_ENTRIES || *of_signer >= Self::MAX_PER_SIGNER {
            return Err(VerifyError::ReplayCacheFull);
        }
        *of_signer += 1;
        self.seen.insert(key, used_for);
        self.by_expiry.insert((forget_at, key));
        Ok(())
    }

    fn forget(&mut self, now: UnixMillis) {
        while let Some((forget_at, key)) = self.by_expiry.first().copied()
            && forget_at <= now
        {
            self.by_expiry.pop_first();
            self.seen.remove(&key);
            self.forgotten = self.forgotten.max(forget_at);
            if let Some(count) = self.per_signer.get_mut(&key.0) {
                *count -= 1;
                if *count == 0 {
                    self.per_signer.remove(&key.0);
                }
            }
        }
    }
}

/// Closes the gap that a restart leaves: the cache is empty again, but a proof from a client whose
/// clock is ahead is still newer than the start.
///
/// ```text
/// started = floor.started(clock.now())                     once, at the start
/// if let Some(new) = floor.raise(proof.iat, clock.now()) { after `verify_request`
///     store(new).await?; floor.stored(new);                before the request has any effect
/// }
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplayFloor(UnixMillis);

impl ReplayFloor {
    /// Saves a write for each request of a client that is ahead. In return a start refuses proofs for
    /// this much longer than such a client was ahead.
    const STEP: UnixMillis = UnixMillis(2_000);

    /// `stored` is the last value that was stored, or zero.
    pub fn new(stored: UnixMillis) -> Self {
        Self(stored)
    }

    /// For [`crate::VerifyContext::started`].
    pub fn started(&self, now: UnixMillis) -> UnixMillis {
        now.max(self.0)
    }

    /// What to store before a request that was signed at `iat` may take effect. `None`: nothing.
    pub fn raise(&self, iat: UnixMillis, now: UnixMillis) -> Option<UnixMillis> {
        (iat >= now.max(self.0)).then(|| iat.saturating_add(Self::STEP))
    }

    pub fn stored(&mut self, floor: UnixMillis) {
        self.0 = self.0.max(floor);
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::testing::{NOW, node, vm};

    const EXP: UnixMillis = UnixMillis(NOW.0 + 1000);

    fn nonce(n: usize) -> [u8; 16] {
        (n as u128).to_be_bytes()
    }

    fn once(cache: &mut ReplayCache, n: usize, now: UnixMillis) -> Result<(), VerifyError> {
        cache.consume(
            &SignerId::Node(node(1)),
            &nonce(n),
            EXP,
            NonceUse::Once,
            now,
        )
    }

    #[test]
    fn a_nonce_works_once_for_each_signer() {
        let mut cache = ReplayCache::default();
        once(&mut cache, 1, NOW).unwrap();
        assert_eq!(once(&mut cache, 1, NOW), Err(VerifyError::Replayed));
        let other = SignerId::Node(node(2));
        cache
            .consume(&other, &nonce(1), EXP, NonceUse::Once, NOW)
            .unwrap();
    }

    #[test]
    fn a_create_can_be_repeated_and_not_changed() {
        let mut cache = ReplayCache::default();
        let signer = SignerId::Node(node(1));
        let create = |vm, body: &[u8]| NonceUse::Create {
            vm,
            body: Blake3::of(body),
        };
        let mut consume = |used| cache.consume(&signer, &nonce(1), EXP, used, NOW);
        consume(create(vm(1), b"a")).unwrap();
        consume(create(vm(1), b"a")).unwrap();
        for other in [create(vm(2), b"a"), create(vm(1), b"b"), NonceUse::Once] {
            assert_eq!(consume(other), Err(VerifyError::Replayed));
        }
    }

    #[test]
    fn a_clock_that_goes_back_does_not_revive_a_nonce() {
        let mut cache = ReplayCache::default();
        once(&mut cache, 1, NOW).unwrap();
        let later = UnixMillis(EXP.0 + CLOCK_SKEW.0);
        cache
            .consume(
                &SignerId::Node(node(1)),
                &nonce(2),
                UnixMillis(later.0 + 1),
                NonceUse::Once,
                later,
            )
            .unwrap();
        assert_eq!(cache.len(), 1, "the first nonce is forgotten");
        assert_eq!(once(&mut cache, 1, NOW), Err(VerifyError::Expired));
    }

    proptest! {
        #[test]
        fn no_proof_from_before_a_restart_is_newer_than_the_start(
            requests in proptest::collection::vec((0..40_000u64, 0..30_000u64), 1..20),
            down in 0..40_000u64,
        ) {
            let (mut now, mut store) = (NOW, UnixMillis::default());
            let mut floor = ReplayFloor::new(store);
            let mut accepted = Vec::new();
            for (pause, ahead) in requests {
                now = now.saturating_add(UnixMillis(pause));
                let iat = now.saturating_add(UnixMillis(ahead));
                if let Some(new) = floor.raise(iat, now) {
                    store = new;
                    floor.stored(new);
                }
                accepted.push(iat);
            }
            let now = now.saturating_add(UnixMillis(down));
            let started = ReplayFloor::new(store).started(now);
            prop_assert!(accepted.iter().all(|iat| *iat < started));
            let latest = accepted.iter().max().unwrap();
            prop_assert!(started <= now.max(latest.saturating_add(ReplayFloor::STEP)));
        }
    }

    #[test]
    fn a_clock_that_is_right_costs_no_write() {
        let floor = ReplayFloor::default();
        assert_eq!(floor.raise(UnixMillis(NOW.0 - 1), NOW), None);
    }

    #[test]
    fn a_full_cache_refuses_and_keeps_room_for_others() {
        let mut cache = ReplayCache::default();
        for n in 0..ReplayCache::MAX_PER_SIGNER {
            once(&mut cache, n, NOW).unwrap();
        }
        let next = ReplayCache::MAX_PER_SIGNER;
        assert_eq!(
            once(&mut cache, next, NOW),
            Err(VerifyError::ReplayCacheFull)
        );
        assert_eq!(once(&mut cache, 0, NOW), Err(VerifyError::Replayed));
        for signer in 2..=4 {
            for n in 0..ReplayCache::MAX_PER_SIGNER {
                let signer = SignerId::Node(node(signer));
                cache
                    .consume(&signer, &nonce(n), EXP, NonceUse::Once, NOW)
                    .unwrap();
            }
        }
        assert_eq!(cache.len(), ReplayCache::MAX_ENTRIES);
        let another = cache.consume(
            &SignerId::Node(node(9)),
            &nonce(0),
            EXP,
            NonceUse::Once,
            NOW,
        );
        assert_eq!(another, Err(VerifyError::ReplayCacheFull));
    }
}
