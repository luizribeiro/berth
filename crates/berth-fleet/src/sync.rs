//! Keeps the chains of all nodes the same. One exchange carries changes in both directions, so it
//! does not matter which of two nodes can dial the other.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
    time::Duration,
};

use berth_api::{
    NoPath, Problem, ProblemCode, RosterHead, RosterPage, RosterSync, ops::NODERPC_ROSTER,
};
use berth_auth::{Permit, Signed};
use berth_fleet_core::{
    ChainStore, Change, Followed, NodeRecord, Origin, Removed, Roster, RosterError, RosterOp,
    Tombstone, follow,
};
use berth_types::NodeId;
use futures_util::future::join_all;
use tokio::time::{sleep, timeout};

use crate::{
    FleetNode,
    errors::{internal, roster_problem},
    peers::{CallError, asking},
    replica::{Live, Next},
};

/// Finds what no push delivered.
const INTERVAL: Duration = Duration::from_secs(30);
/// After a start and after a change the pauses grow from this to the interval. The first exchange
/// may fail, and until one succeeds a home that was replaced believes that it still is the home.
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const REPLY: Duration = Duration::from_secs(10);
/// One to learn what the other has, one to send what it lacks, and some for changes in between. A
/// node that claims something new every time does not keep this one busy.
const MAX_ROUNDS: usize = 5;
/// More changes than this are fetched and not sent, because a request has a limit.
const MAX_PUSH: usize = 128 << 10;
/// Well below the deadline of a reserve, because the node that is asked for one may wait for this.
const CATCH_UP: Duration = Duration::from_secs(2);

pub fn head(chain: &ChainStore) -> RosterHead {
    let (epoch, seq, head) = chain.roster().head();
    RosterHead { epoch, seq, head }
}

/// The changes that lead from a state of another node to this one. All of them if it took another
/// way.
pub fn since(chain: &ChainStore, known: &RosterHead) -> Vec<Signed<Change>> {
    let from = if chain.has(known.seq, &known.head) {
        known.seq
    } else {
        0
    };
    chain.after(from).to_vec()
}

pub fn page(chain: &ChainStore, changes: Vec<Signed<Change>>) -> RosterPage {
    let RosterHead { epoch, seq, head } = head(chain);
    RosterPage {
        genesis: chain.genesis().clone(),
        changes,
        tombstones: chain.tombstones().cloned().collect(),
        epoch,
        seq,
        head,
    }
}

/// What a node makes of the changes and removals that another one sent. A part that it cannot
/// believe does not keep it from believing the rest.
pub struct Merged {
    pub chain: ChainStore,
    pub outdated: bool,
    pub refused: Option<RosterError>,
}

/// Whether this node still lacks changes that it cannot read.
pub fn is_outdated(live: &Live, followed: &Followed) -> bool {
    match &followed.stopped {
        Some(RosterError::Outdated) => true,
        _ => live.outdated && followed.added == 0,
    }
}

pub fn merge(live: &Live, changes: &[Signed<Change>], tombstones: &[Signed<Tombstone>]) -> Merged {
    let mut chain = live.chain.clone();
    // Before the changes, which may remove the authority that signed one, and after them, because
    // they may add it.
    bury_all(&mut chain, tombstones);
    let mut outdated = live.outdated;
    let mut left_behind = None;
    let refused = match follow(&chain, changes) {
        Ok(followed) => {
            outdated = is_outdated(live, &followed);
            chain = followed.chain.clone();
            left_behind = Some(followed);
            left_behind.as_ref().and_then(|followed| {
                let nothing_new = followed.added == 0;
                followed.stopped.clone().filter(|_| nothing_new)
            })
        }
        Err(error) => Some(error),
    };
    bury_all(&mut chain, tombstones);
    if let Some(followed) = left_behind {
        report(&followed, chain.roster());
    }
    Merged {
        chain,
        outdated,
        refused,
    }
}

/// Says what is lost when an authority moves the home and drops changes. Whoever revoked a key at
/// the old home was told that it is done.
pub fn report(followed: &Followed, roster: &Roster) {
    if followed.dropped.is_empty() {
        return;
    }
    let changes = followed.dropped.len();
    tracing::warn!(changes, "an authority moved the home and dropped changes");
    for what in brought_back(followed, roster) {
        tracing::warn!(
            %what,
            "its removal was dropped with the old home, so it is back in the fleet; \
             `berth fleet revoke` removes it again"
        );
    }
}

fn brought_back(followed: &Followed, roster: &Roster) -> BTreeSet<Removed> {
    let dropped = followed.dropped.iter().filter_map(|change| {
        let change = change.peek_unverified().ok()?;
        change.op.removal()
    });
    dropped
        .chain(followed.forgotten.iter().copied())
        .filter(|what| !roster.is_removed(what))
        .collect()
}

fn bury_all(chain: &mut ChainStore, tombstones: &[Signed<Tombstone>]) {
    for tombstone in tombstones {
        if let Err(error) = chain.bury(tombstone.clone()) {
            tracing::debug!(%error, "a removal that no authority signed");
        }
    }
}

fn home_unreachable(why: &str) -> Problem {
    let detail = format!("no news from the home node: {why}");
    Problem::new(ProblemCode::HomeUnreachable, detail)
}

impl FleetNode {
    /// As the home node, writes down in the chain what authorities removed without it.
    pub(crate) fn record_removals(&self, chain: &mut ChainStore) -> Result<(), Problem> {
        let roster = chain.roster();
        if roster.home() != self.deps.node.id || roster.home_is_gone() {
            return Ok(());
        }
        for op in roster.pending_burials() {
            self.sign_change(chain, op, Origin::Authority)?;
        }
        Ok(())
    }

    /// Stores what another node sent, as far as it holds.
    pub(crate) async fn take_in(
        self: &Arc<Self>,
        changes: Vec<Signed<Change>>,
        tombstones: Vec<Signed<Tombstone>>,
    ) -> Result<Option<RosterError>, Problem> {
        let this = self.clone();
        let next = move |live: &Live| {
            let Merged {
                mut chain,
                outdated,
                refused,
            } = merge(live, &changes, &tombstones);
            this.record_removals(&mut chain)?;
            Ok(Next {
                chain,
                outdated,
                also: None,
                reply: refused,
            })
        };
        self.replica.change(next).await
    }

    /// Exchanges changes with another node until both have the same, or until that gets nowhere.
    /// Returns whether this node has all that the other one had.
    pub(crate) async fn sync_with(self: &Arc<Self>, node: &NodeRecord) -> Result<bool, CallError> {
        let refused = |problem| CallError::Refused(Box::new(problem));
        let mut known = self.peers.seen(&node.id).head;
        let mut has_all = false;
        for _ in 0..MAX_ROUNDS {
            let live = self.replica.now();
            let ours = head(&live.chain);
            let changes = known.map_or_else(Vec::new, |known| since(&live.chain, &known));
            let bytes: usize = (changes.iter())
                .map(|change| change.payload_bytes().len())
                .sum();
            let body = RosterSync {
                head: ours,
                changes: if bytes > MAX_PUSH {
                    Vec::new()
                } else {
                    changes
                },
                tombstones: live.chain.tombstones().cloned().collect(),
            };
            let page = (self.peers).call(node, &NODERPC_ROSTER, &NoPath {}, &body, REPLY);
            let page = page.await?;
            if page.genesis != *live.chain.genesis() {
                return Err(refused(internal("the node belongs to another fleet")));
            }
            let theirs = RosterHead {
                epoch: page.epoch,
                seq: page.seq,
                head: page.head,
            };
            let not_taken = self.take_in(page.changes, page.tombstones).await;
            if let Some(error) = not_taken.map_err(refused)? {
                let node = &node.name;
                if error == RosterError::Outdated {
                    tracing::warn!(%node, "a node has changes that this version cannot read");
                } else {
                    // A fork inside one epoch means that the key of the home has been copied.
                    tracing::warn!(%node, %error, "a node sent a roster that does not hold");
                }
            }
            self.peers.learn_head(node.id, theirs);
            let live = self.replica.now();
            has_all = live.chain.has(theirs.seq, &theirs.head);
            if head(&live.chain) == theirs || known == Some(theirs) {
                break;
            }
            known = Some(theirs);
        }
        Ok(has_all)
    }

    /// Hears from the home node what it has added until now.
    pub(crate) async fn ask_home(self: &Arc<Self>) -> Result<(), Problem> {
        let asked = timeout(CATCH_UP, async {
            loop {
                let roster = self.replica.roster();
                if roster.home_is_gone() {
                    return Err(home_unreachable("it was removed from the fleet"));
                }
                let home = roster.home();
                if home == self.deps.node.id {
                    return Ok(());
                }
                let synced = self.sync_with(&self.peers.node(&home)?).await;
                let has_all =
                    synced.map_err(|error| error.into_problem(ProblemCode::HomeUnreachable))?;
                // It may have said that another node is the home now.
                if self.replica.roster().home() != home {
                    continue;
                }
                return if has_all {
                    Ok(())
                } else {
                    Err(home_unreachable("this node cannot read all of its changes"))
                };
            }
        });
        let late = |_| Err(home_unreachable("no answer in time"));
        asked.await.unwrap_or_else(late)
    }

    /// Answers the exchange. Whatever the other node could not send along is fetched afterwards.
    pub(crate) async fn answer_sync(
        self: &Arc<Self>,
        permit: &Permit,
        sync: RosterSync,
    ) -> Result<RosterPage, Problem> {
        let from = asking(permit)?;
        self.take_in(sync.changes, sync.tombstones).await?;
        self.peers.learn_head(from, sync.head);
        let live = self.replica.now();
        let ours = head(&live.chain);
        let is_behind = (ours.epoch, ours.seq) < (sync.head.epoch, sync.head.seq);
        if is_behind
            && !live.outdated
            && let Some(node) = live.roster.node(&from).cloned()
        {
            let this = self.clone();
            tokio::spawn(async move { this.sync_with(&node).await });
        }
        Ok(page(&live.chain, since(&live.chain, &sync.head)))
    }

    async fn sync_with_all(self: &Arc<Self>, nodes: &[NodeRecord]) {
        let syncs = nodes.iter().map(async |node| {
            if let Err(error) = self.sync_with(node).await {
                tracing::debug!(node = %node.name, %error, "cannot compare rosters");
            }
        });
        join_all(syncs).await;
    }

    /// The node that signs changes, if it is this one.
    pub(crate) fn check_home(&self, live: &Live) -> Result<(), Problem> {
        if live.roster.home_is_gone() {
            let detail = "the home node was removed; an authority has to name another one";
            return Err(Problem::new(ProblemCode::HomeUnreachable, detail));
        }
        let home = live.roster.home();
        if home != self.deps.node.id {
            let detail = "only the home node changes the fleet";
            return Err(Problem::new(ProblemCode::Misdirected, detail).with_hint(home.to_string()));
        }
        if live.outdated {
            return Err(roster_problem(RosterError::Outdated));
        }
        Ok(())
    }

    /// Adds a change signed by this node.
    pub(crate) fn sign_change(
        &self,
        chain: &mut ChainStore,
        op: RosterOp,
        origin: Origin,
    ) -> Result<(), Problem> {
        let (roster, now) = (chain.roster(), self.deps.clock.now());
        let change = roster.next(op, now, origin);
        roster
            .check(&change.op, change.at)
            .map_err(roster_problem)?;
        let change = Signed::sign(&change, &*self.deps.node.signer);
        let change = change.map_err(|error| internal(error.to_string()))?;
        chain.append(change).map_err(roster_problem)
    }
}

/// Every node that these changes let in, also those that are gone again.
fn joined(changes: &[Signed<Change>]) -> impl Iterator<Item = NodeRecord> {
    changes
        .iter()
        .filter_map(|change| match change.peek_unverified().ok()?.op {
            RosterOp::AddNode { record, .. } => Some(record),
            _ => None,
        })
}

/// Runs until the node is dropped. `seen` is the number of the last change that is not news.
pub async fn run(node: Weak<FleetNode>, mut seen: u64) {
    let Some(mut rosters) = node.upgrade().map(|node| node.replica.rosters()) else {
        return;
    };
    while node
        .upgrade()
        .is_some_and(|node| node.deps.late.dialer().is_err())
    {
        sleep(Duration::from_millis(20)).await;
    }
    let mut pause = FIRST_PAUSE;
    // A node that is removed hears of it like all others, so that it does not wait for ever.
    let mut told: BTreeMap<NodeId, NodeRecord> = BTreeMap::new();
    loop {
        let Some(node) = node.upgrade() else { return };
        rosters.mark_unchanged();
        let live = node.replica.now();
        let mut audience = told;
        // Who came and went since the last time was in no roster that this has looked at. A node that
        // is new here would call all that ever left, so this is for the one that let them in.
        if live.roster.home() == node.deps.node.id {
            audience.extend(joined(live.chain.after(seen)).map(|node| (node.id, node)));
        }
        seen = live.roster.head().1;
        told = (live.roster.nodes())
            .map(|node| (node.id, node.clone()))
            .collect();
        audience.extend(told.clone());
        audience.remove(&node.deps.node.id);
        let audience: Vec<_> = audience.into_values().collect();
        // One that does not answer must not hold up what comes next for the others.
        tokio::spawn(async move { node.sync_with_all(&audience).await });
        tokio::select! {
            () = sleep(pause) => pause = (pause * 2).min(INTERVAL),
            changed = rosters.changed() => match changed {
                Ok(()) => pause = FIRST_PAUSE,
                Err(_) => return,
            },
        }
    }
}
