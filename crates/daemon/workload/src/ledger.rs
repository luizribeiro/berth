use std::collections::BTreeSet;

use roost_api::{GrantQuota, Problem, ProblemCode};
use roost_auth::{
    Denied, GrantEntry, LEASE_LIFETIME, Lease, LeaseAsk, LeaseBook, LeaseEntry, OwnerChain, Signed,
    Target, Usage, WorkloadId, grant_of,
};
use roost_fleet_core::{Roster, VmRecord};
use roost_store::{Expect, Record, Store, StoreError, Tx};
use roost_types::{
    Epoch, FleetId, Generation, LeaseId, Millis, NodeId, UniqueName, UnixMillis, VmId,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, MutexGuard};

use crate::home::check_fleet;

/// How long a VM may outlast its lease or its time to live: a commit may still be running when the
/// one ends, and the guest may still be stopping after the other.
const GRACE: Millis = Millis(60_000);

/// When the lease can no longer become a VM, and nobody is still working on one.
pub fn abandoned_at(lease: &Lease) -> UnixMillis {
    lease.not_after.after(GRACE)
}

/// When a VM that was created with the lease is certainly gone. `None` if it may stay forever.
pub fn gone_at(lease: &Lease) -> Option<UnixMillis> {
    let ttl = lease.demand.ttl_seconds?;
    Some(abandoned_at(lease).after(Millis(ttl.saturating_mul(1_000))))
}

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
pub struct LeaseRow(LeaseEntry);

impl Record for LeaseRow {
    const KIND: &'static str = "lease";
    const SCHEMA: u16 = 2;

    fn key(&self) -> String {
        self.0.lease.child.to_string()
    }
}

const TENURE: &str = "tenure";

/// The epoch in which this node was last the home node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tenure {
    fleet: FleetId,
    epoch: Epoch,
    /// When this node took over from another one, whose leases it does not know.
    since: Option<UnixMillis>,
}

impl Record for Tenure {
    const KIND: &'static str = "lease-tenure";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        TENURE.to_owned()
    }
}

impl Tenure {
    fn next(before: Option<Self>, fleet: FleetId, epoch: Epoch, now: UnixMillis) -> Self {
        let before = before.filter(|before| before.fleet == fleet);
        let since = match before {
            // Nobody else can have been the home node in between.
            Some(before) if epoch == before.epoch.saturating_add(Epoch(1)) => before.since,
            None if epoch == Epoch(0) => None,
            _ => Some(now),
        };
        Self {
            fleet,
            epoch,
            since,
        }
    }

    /// Whether no VM that another home node leased under the grant can be missing from the book.
    /// Nodes report the ones they know, but none can say that it has reported all of them.
    fn knows_all(&self, grant: &GrantEntry, now: UnixMillis) -> bool {
        let Some(since) = self.since else {
            return true;
        };
        if grant.entry.created_at > since {
            return true;
        }
        let ceilings = &grant.entry.spec.ceilings;
        let longest = Millis(ceilings.max_ttl_seconds.saturating_mul(1_000));
        let ended = since.after(LEASE_LIFETIME).after(longest).after(GRACE);
        // An earlier version of the grant may have allowed VMs that live longer.
        grant.entry.generation == Generation(1) && !ceilings.persistent && ended <= now
    }

    /// Whether another home node may have signed the lease, before this one took over.
    fn missed(&self, lease: &Lease) -> bool {
        // The clocks of the two may differ a little.
        let latest = |since: UnixMillis| since.after(LEASE_LIFETIME).after(GRACE);
        (self.since).is_some_and(|since| lease.not_after <= latest(since))
    }
}

#[derive(Default)]
struct State {
    /// False while the store may hold something else than the fields below.
    loaded: bool,
    tenure: Option<Tenure>,
    book: LeaseBook,
    /// Whether another node was the home node since somebody looked for all children.
    outdated: bool,
}

/// Why a guest got no lease.
#[derive(Debug)]
pub enum Refused {
    Denied(Denied),
    Failed(Problem),
}

impl From<Denied> for Refused {
    fn from(denied: Denied) -> Self {
        Self::Denied(denied)
    }
}

impl From<Problem> for Refused {
    fn from(problem: Problem) -> Self {
        Self::Failed(problem)
    }
}

impl From<Refused> for Problem {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::Denied(denied) => denied.into(),
            Refused::Failed(problem) => problem,
        }
    }
}

/// A child that may be gone without anybody having said so.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suspect {
    pub child: VmId,
    /// Where it is or may be. Empty if its node left the fleet.
    pub nodes: Vec<NodeId>,
}

/// A VM where it was found, which the node that runs it vouches for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Landed {
    pub vm: VmId,
    pub node: NodeId,
    pub project: UniqueName,
    pub chain: OwnerChain,
}

impl Landed {
    /// `None` unless it is about a VM that exists.
    pub fn of(target: Target) -> Option<Self> {
        Some(Self {
            vm: target.vm?,
            node: target.node?,
            project: target.its_project()?,
            chain: target.chain?,
        })
    }

    fn is_of(&self, lease: &Lease) -> bool {
        lease.child == self.vm
            && lease.project == self.project
            && lease.child_chain(self.node).ok().as_ref() == Some(&self.chain)
    }
}

impl From<VmRecord> for Landed {
    fn from(record: VmRecord) -> Self {
        Self {
            vm: record.vm,
            node: record.node,
            project: record.project,
            chain: record.chain,
        }
    }
}

const HOMES: &str = "homes";

/// The home nodes that this node has seen. Only their signatures make a lease, and the roster
/// names only the latest.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Homes {
    fleet: Option<FleetId>,
    nodes: BTreeSet<NodeId>,
}

impl Record for Homes {
    const KIND: &'static str = "lease-homes";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        HOMES.to_owned()
    }
}

/// What every grant of the fleet has given out. Only the home node's is used, and its decisions are
/// made one after the other, so guests that ask at the same time cannot exceed a grant together.
pub struct Ledger {
    me: NodeId,
    store: Store,
    state: Mutex<State>,
}

impl Ledger {
    pub fn new(me: NodeId, store: Store) -> Self {
        Self {
            me,
            store,
            state: Mutex::default(),
        }
    }

    async fn open(
        &self,
        roster: &Roster,
        now: UnixMillis,
    ) -> Result<MutexGuard<'_, State>, Problem> {
        let home = roster.home();
        if home != self.me {
            let detail = "only the home node keeps the ledger of grants";
            return Err(Problem::new(ProblemCode::Misdirected, detail).with_hint(home.to_string()));
        }
        let mut state = self.state.lock().await;
        if !state.loaded {
            // Not a read, because it must come after a write that somebody stopped waiting for.
            let load = |tx: &mut Tx<'_>| Ok((tx.get::<Tenure>(TENURE)?, tx.list::<LeaseRow>()?));
            let (tenure, leases) = self.store.write(load).await?;
            state.tenure = tenure.map(|stored| stored.record);
            state.book = LeaseBook::restore(leases.into_iter().map(|stored| stored.record.0));
            state.loaded = true;
        }
        let (fleet, (epoch, ..)) = (roster.fleet_id(), roster.head());
        let before = state.tenure;
        if before.is_none_or(|before| (before.fleet, before.epoch) != (fleet, epoch)) {
            let tenure = Tenure::next(before, fleet, epoch, now);
            let mut strangers = Vec::new();
            if before.is_some_and(|before| before.fleet != fleet) {
                strangers.extend(state.book.entries().map(|entry| entry.lease.child));
            }
            for child in &strangers {
                state.book.release(child);
            }
            state.tenure = Some(tenure);
            state.outdated |= tenure.since == Some(now);
            self.save(&mut state, move |tx| {
                for child in strangers {
                    tx.delete::<LeaseRow>(&child.to_string(), Expect::Any)?;
                }
                tx.put(&tenure, Expect::Any)?;
                Ok(())
            })
            .await?;
        }
        Ok(state)
    }

    /// Stores what was changed in `state`. If that fails, or if the caller stops waiting, the next
    /// one reads the store again.
    async fn save(
        &self,
        state: &mut State,
        change: impl FnOnce(&mut Tx<'_>) -> Result<(), StoreError> + Send + 'static,
    ) -> Result<(), Problem> {
        state.loaded = false;
        self.store.write(change).await?;
        state.loaded = true;
        Ok(())
    }

    async fn save_entry(&self, state: &mut State, child: &VmId) -> Result<(), Problem> {
        let Some(entry) = state.book.entry(child).cloned() else {
            return Ok(());
        };
        let write = move |tx: &mut Tx<'_>| tx.put(&LeaseRow(entry), Expect::Any).map(|_| ());
        self.save(state, write).await
    }

    /// Sets capacity aside for a child, and chooses its id.
    pub async fn reserve(
        &self,
        roster: &Roster,
        now: UnixMillis,
        ask: LeaseAsk<'_>,
    ) -> Result<Lease, Refused> {
        let mut state = self.open(roster, now).await?;
        let cx = roster.auth(self.me, now);
        let (_, grant) = grant_of(&cx, ask.who, ask.grant)?;
        if (state.tenure).is_some_and(|tenure| !tenure.knows_all(grant, now)) {
            let detail = "this node became the home node and does not know yet which VMs exist \
                          under the grant; wait until their time to live has passed, or write a \
                          new grant";
            return Err(Problem::new(ProblemCode::Unavailable, detail).into());
        }
        let id = LeaseId::new(now, rand::random());
        let child = VmId::new(now, rand::random());
        let lease = state.book.reserve(&cx, ask, id, child)?;
        self.save_entry(&mut state, &lease.child).await?;
        Ok(lease)
    }

    /// Remembers who may have signed a lease. Every node does, because any may become the home node.
    pub async fn saw_home(&self, roster: &Roster) -> Result<(), Problem> {
        let (fleet, home) = (roster.fleet_id(), roster.home());
        let known = self.homes().await?;
        if known.fleet == Some(fleet) && known.nodes.contains(&home) {
            return Ok(());
        }
        let write = move |tx: &mut Tx<'_>| {
            let stored = tx.get::<Homes>(HOMES)?.map(|stored| stored.record);
            let mut homes = (stored.filter(|homes| homes.fleet == Some(fleet))).unwrap_or(Homes {
                fleet: Some(fleet),
                nodes: BTreeSet::new(),
            });
            homes.nodes.insert(home);
            tx.put(&homes, Expect::Any).map(|_| ())
        };
        Ok(self.store.write(write).await?)
    }

    async fn homes(&self) -> Result<Homes, Problem> {
        let stored = self.store.read(|tx| tx.get::<Homes>(HOMES)).await?;
        Ok(stored.map(|stored| stored.record).unwrap_or_default())
    }

    /// The lease, if a home node of this fleet signed it and is still a member.
    async fn verified(&self, roster: &Roster, lease: &Signed<Lease>) -> Result<Lease, Problem> {
        let signer = NodeId::from_digest(&lease.claimed_key().digest());
        let homes = self.homes().await?;
        let was_home = homes.fleet == Some(roster.fleet_id()) && homes.nodes.contains(&signer);
        if !was_home || !roster.facts().contains_key(&signer) {
            let detail = "the lease is not signed by a home node that this node knows";
            return Err(Problem::new(ProblemCode::Forbidden, detail));
        }
        let lease = lease.verify(lease.claimed_key())?.into_inner();
        check_fleet(roster, lease.fleet)?;
        Ok(lease)
    }

    /// Records where a child landed. The lease only counts if this ledger never saw the child
    /// because another node kept it at that time.
    pub async fn settle(
        &self,
        roster: &Roster,
        now: UnixMillis,
        landed: &Landed,
        lease: Option<&Signed<Lease>>,
    ) -> Result<(), Problem> {
        let mut state = self.open(roster, now).await?;
        if state.book.entry(&landed.vm).is_none() {
            let lease = self.verified(roster, lease.ok_or_else(no_lease)?).await?;
            if !state.tenure.is_some_and(|tenure| tenure.missed(&lease)) {
                return Err(no_lease());
            }
            if !landed.is_of(&lease) {
                return Err(another_vm());
            }
            let learned = LeaseEntry {
                lease,
                request: None,
                settled: None,
            };
            // Until it is saved, the book has something that the store does not.
            state.loaded = false;
            let known = std::mem::take(&mut state.book);
            state.book = LeaseBook::restore(known.entries().cloned().chain([learned]));
        }
        let entry = state.book.entry(&landed.vm).ok_or_else(no_lease)?;
        if !landed.is_of(&entry.lease) {
            return Err(another_vm());
        }
        if entry.settled == Some(landed.node) {
            return Ok(());
        }
        state.book.settle(&landed.vm, landed.node)?;
        self.save_entry(&mut state, &landed.vm).await
    }

    /// Returns what a child held. `by` is the node that says that the child is gone.
    pub async fn release(
        &self,
        roster: &Roster,
        now: UnixMillis,
        child: VmId,
        by: NodeId,
    ) -> Result<(), Problem> {
        let mut state = self.open(roster, now).await?;
        let Some(entry) = state.book.entry(&child) else {
            return Ok(());
        };
        let knows = match entry.settled {
            Some(node) => node == by,
            // The creation starts at the node of the parent, which learns that it failed.
            None => entry.lease.chain.this().node == by,
        };
        if !knows && by != self.me {
            let may_have_run_it = entry.settled.is_none() && entry.lease.nodes.contains(&by);
            let code = if may_have_run_it {
                ProblemCode::Conflict
            } else {
                ProblemCode::Forbidden
            };
            let detail = "the child is not known to be on the node that reports its end";
            return Err(Problem::new(code, detail));
        }
        state.book.release(&child);
        let write = move |tx: &mut Tx<'_>| {
            let key = child.to_string();
            if tx.get::<LeaseRow>(&key)?.is_some() {
                tx.delete::<LeaseRow>(&key, Expect::Any)?;
            }
            Ok(())
        };
        self.save(&mut state, write).await
    }

    /// What all VMs that were created under a grant hold.
    pub async fn usage(
        &self,
        roster: &Roster,
        now: UnixMillis,
        grant: &UniqueName,
    ) -> Result<Usage, Problem> {
        Ok(self.open(roster, now).await?.book.usage(grant))
    }

    /// The grants under which a guest may create VMs, and what is left of them.
    pub async fn quota(
        &self,
        roster: &Roster,
        now: UnixMillis,
        who: &WorkloadId,
    ) -> Result<Vec<GrantQuota>, Problem> {
        let state = self.open(roster, now).await?;
        let cx = roster.auth(self.me, now);
        let quotas = cx.policy.grants.iter().filter_map(|(name, grant)| {
            let (ceilings, usage) = state.book.quota(&cx, who, name).ok()?;
            Some(GrantQuota {
                grant: name.clone(),
                ceilings: ceilings.clone(),
                usage,
                expires_at: grant.entry.spec.expires_at,
            })
        });
        Ok(quotas.collect())
    }

    /// Children that somebody has to look for: those whose time should be over and those that may
    /// have left without a word. With `all`, every child that has landed, and so once after another
    /// node was the home node, because the ends of VMs were reported to that one.
    pub async fn suspects(
        &self,
        roster: &Roster,
        now: UnixMillis,
        all: bool,
    ) -> Result<Vec<Suspect>, Problem> {
        let mut state = self.open(roster, now).await?;
        let all = std::mem::take(&mut state.outdated) || all;
        let suspects = state
            .book
            .entries()
            .filter_map(|LeaseEntry { lease, settled, .. }| {
                let over = |at: UnixMillis| at <= now;
                let nodes = match settled {
                    None => over(abandoned_at(lease)).then(|| lease.nodes.clone())?,
                    Some(node) => {
                        let asks = all
                            || *node == self.me
                            || !roster.facts().contains_key(node)
                            || gone_at(lease).is_some_and(over);
                        asks.then(|| vec![*node])?
                    }
                };
                Some(Suspect {
                    child: lease.child,
                    nodes: (nodes.into_iter())
                        .filter(|node| roster.facts().contains_key(node))
                        .collect(),
                })
            });
        Ok(suspects.collect())
    }

    #[cfg(test)]
    pub async fn entries(&self) -> Vec<LeaseEntry> {
        self.state.lock().await.book.entries().cloned().collect()
    }
}

fn another_vm() -> Problem {
    let detail = "the VM is not the one that the lease is for";
    Problem::new(ProblemCode::Conflict, detail)
}

fn no_lease() -> Problem {
    Problem::new(ProblemCode::NotFound, "there is no lease for this VM")
}
