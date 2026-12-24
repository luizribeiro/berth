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

#[cfg(test)]
mod tests {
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
