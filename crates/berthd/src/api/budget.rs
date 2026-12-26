//! How much of berthd one caller may use, so that none can keep the others waiting.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use berth_api::{Problem, ProblemCode};
use berth_auth::Principal;
use berth_transport::PeerIdentity;
use berth_types::{Millis, Name, NodeId, TokenId, VmId};

/// Whoever shares a budget. All devices of a user do, and so does a guest that restarts.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Spender {
    Guest(VmId),
    User(Name),
    Token(TokenId),
    Node(NodeId),
    /// Whoever is at the other end, before it is clear who asks.
    Account(u32),
    Endpoint([u8; 32]),
    Visitor(VmId),
    Memory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Limits {
    per_second: u64,
    burst: u64,
    at_once: u32,
}

const fn limits(per_second: u64, burst: u64, at_once: u32) -> Limits {
    Limits {
        per_second,
        burst,
        at_once,
    }
}

impl Spender {
    /// Nobody has a budget who could stop berthd anyway: its administrator, and the converger, which
    /// the administrator installed.
    pub fn of(principal: &Principal, me: NodeId) -> Option<Self> {
        Some(match principal {
            Principal::Workload(who) => Self::Guest(who.vm),
            Principal::User { user, .. } => Self::User(user.clone()),
            Principal::Token { id, .. } => Self::Token(*id),
            Principal::Node { node } => Self::Node(*node),
            Principal::LocalAdmin { node, .. } | Principal::Service { node, .. } if *node == me => {
                return None;
            }
            Principal::LocalAdmin { node, .. } | Principal::Service { node, .. } => {
                Self::Node(*node)
            }
        })
    }

    pub fn peer(peer: &PeerIdentity) -> Self {
        match peer {
            PeerIdentity::Unix { uid, .. } => Self::Account(*uid),
            PeerIdentity::Endpoint { key, .. } => Self::Endpoint(*key),
            PeerIdentity::Guest { vm, .. } => Self::Visitor(*vm),
            PeerIdentity::Memory => Self::Memory,
        }
    }

    const fn limits(&self) -> Limits {
        match self {
            Self::Guest(_) => limits(20, 40, 8),
            Self::User(_) | Self::Token(_) => limits(100, 200, 64),
            Self::Node(_) => limits(500, 1000, 256),
            // Only what goes wrong and what nobody signs costs anything here, and only requests that
            // still arrive count as running.
            Self::Account(_) | Self::Endpoint(_) | Self::Visitor(_) | Self::Memory => {
                limits(20, 100, 256)
            }
        }
    }
}

/// A token in thousandths, so that a refill of a few milliseconds counts.
const TOKEN: u64 = 1000;

/// Spenders to remember. Those with a full budget are forgotten first, which changes nothing.
const MAX_SPENDERS: usize = 4096;

struct Account {
    tokens: u64,
    at: Millis,
    running: u32,
}

impl Account {
    fn refill(&mut self, limits: Limits, now: Millis) {
        let passed = now.0.saturating_sub(self.at.0);
        let more = passed.saturating_mul(limits.per_second);
        self.tokens = self
            .tokens
            .saturating_add(more)
            .min(limits.burst.saturating_mul(TOKEN));
        self.at = now;
    }
}

#[derive(Default)]
pub struct Budget(Mutex<BTreeMap<Spender, Account>>);

/// A request that is running. It counts until this is dropped, which for a console is when it
/// closes.
pub struct Slot {
    budget: Arc<Budget>,
    spender: Spender,
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(account) = self.budget.lock().get_mut(&self.spender) {
            account.running = account.running.saturating_sub(1);
        }
    }
}

fn exhausted() -> Problem {
    Problem::new(ProblemCode::RateLimited, "slow down, and ask again")
}

impl Budget {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<Spender, Account>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn with<T>(
        &self,
        spender: &Spender,
        now: Millis,
        spend: impl FnOnce(&mut Account, Limits) -> T,
    ) -> T {
        let limits = spender.limits();
        let mut accounts = self.lock();
        if accounts.len() >= MAX_SPENDERS && !accounts.contains_key(spender) {
            accounts.retain(|spender, account| {
                let limits = spender.limits();
                account.refill(limits, now);
                account.running > 0 || account.tokens < limits.burst * TOKEN
            });
        }
        let account = accounts.entry(spender.clone()).or_insert(Account {
            tokens: limits.burst * TOKEN,
            at: now,
            running: 0,
        });
        account.refill(limits, now);
        spend(account, limits)
    }

    /// Starts a request, which costs a token.
    pub fn spend(self: &Arc<Self>, spender: Spender, now: Millis) -> Result<Slot, Problem> {
        self.start(spender, now, TOKEN)
    }

    /// Starts a request that costs nothing yet. Refused once the spender has nothing left.
    pub fn enter(self: &Arc<Self>, spender: Spender, now: Millis) -> Result<Slot, Problem> {
        self.start(spender, now, 0)
    }

    fn start(self: &Arc<Self>, spender: Spender, now: Millis, cost: u64) -> Result<Slot, Problem> {
        let started = self.with(&spender, now, |account, limits| {
            let affordable = account.tokens >= TOKEN && account.running < limits.at_once;
            if affordable {
                account.tokens -= cost;
                account.running += 1;
            }
            affordable
        });
        if !started {
            return Err(exhausted());
        }
        Ok(Slot {
            budget: self.clone(),
            spender,
        })
    }

    /// For a request that turned out to be nobody's.
    pub fn charge(&self, spender: &Spender, now: Millis) {
        self.with(spender, now, |account, _| {
            account.tokens = account.tokens.saturating_sub(TOKEN);
        });
    }
}

#[cfg(test)]
mod tests {
    use berth_types::UnixMillis;

    use super::*;

    fn guest(n: u8) -> Spender {
        Spender::Guest(VmId::new(UnixMillis(0), [n; 10]))
    }

    #[test]
    fn a_guest_gets_a_burst_and_then_its_rate() {
        let budget = Arc::new(Budget::default());
        let ask = |at| budget.spend(guest(1), Millis(at)).is_ok();
        assert_eq!((0..100).filter(|_| ask(0)).count(), 40);
        assert!(!ask(49));
        assert!(ask(50));
        assert!(!ask(50));
        assert_eq!((0..100).filter(|_| ask(1_050)).count(), 20);
        assert_eq!((0..100).filter(|_| ask(3_600_000)).count(), 40);
        assert!(budget.spend(guest(2), Millis(0)).is_ok());
    }

    #[test]
    fn what_runs_counts_until_it_ends() {
        let budget = Arc::new(Budget::default());
        let ask = || budget.spend(guest(1), Millis(0));
        let mut running: Vec<_> = (0..8).map(|_| ask().unwrap()).collect();
        let refused = ask().err().unwrap();
        assert_eq!(refused.status, 429);
        running.pop();
        assert!(ask().is_ok());
    }

    #[test]
    fn whoever_only_makes_mistakes_is_not_listened_to() {
        let budget = Arc::new(Budget::default());
        let peer = Spender::Endpoint([1; 32]);
        for _ in 0..1000 {
            assert!(budget.enter(peer.clone(), Millis(0)).is_ok());
        }
        for _ in 0..100 {
            budget.charge(&peer, Millis(0));
        }
        assert!(budget.enter(peer.clone(), Millis(0)).is_err());
        assert!(budget.enter(peer, Millis(50)).is_ok());
    }

    #[test]
    fn idle_spenders_are_forgotten_and_busy_ones_are_not() {
        let budget = Arc::new(Budget::default());
        let _running = budget.spend(guest(0), Millis(0)).unwrap();
        for n in 0..2 * MAX_SPENDERS {
            let mut key = [0; 32];
            key[..8].copy_from_slice(&n.to_be_bytes());
            let _ = budget.enter(Spender::Endpoint(key), Millis(3_600_000));
        }
        let accounts = budget.lock();
        assert!(accounts.len() <= MAX_SPENDERS);
        assert_eq!(accounts[&guest(0)].running, 1);
    }

    #[test]
    fn only_root_here_has_no_budget() {
        let (here, there) = (NodeId::new([1; 16]), NodeId::new([2; 16]));
        let root = |node| Principal::LocalAdmin {
            node,
            uid: 0,
            manifest: None,
        };
        assert_eq!(Spender::of(&root(here), here), None);
        assert_eq!(Spender::of(&root(there), here), Some(Spender::Node(there)));
    }
}
