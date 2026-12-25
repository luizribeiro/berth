//! This node's copy of the fleet's chain. Every change is stored before anybody sees it.

use std::sync::Arc;

use berth_api::Problem;
use berth_auth::Nodes;
use berth_fleet_core::{ChainStore, Roster};
use berth_service::{Clock, Deps};
use berth_store::{Store, StoreError, Tx};
use tokio::sync::{Mutex, watch};

use crate::{
    errors::{internal, roster_problem},
    genesis,
    records::{replace_chain, store_chain, stored_chain},
};

/// The fleet as this node knows it at one moment.
pub struct Live {
    pub chain: ChainStore,
    pub roster: Arc<Roster>,
    pub facts: Arc<Nodes>,
    /// Another node has a change that this version of berth cannot read.
    pub outdated: bool,
}

impl Live {
    fn new(chain: ChainStore, outdated: bool) -> Self {
        Self {
            roster: Arc::new(chain.roster().clone()),
            facts: Arc::new(chain.roster().facts().clone()),
            chain,
            outdated,
        }
    }
}

/// Stored in the same step as a change of the chain.
pub type Also = Box<dyn FnOnce(&mut Tx<'_>) -> Result<(), StoreError> + Send>;

/// What a change makes of the chain, and what its author gets to know.
pub struct Next<T> {
    pub chain: ChainStore,
    pub outdated: bool,
    pub also: Option<Also>,
    pub reply: T,
}

pub struct Replica {
    store: Store,
    clock: Arc<dyn Clock>,
    live: watch::Sender<Arc<Live>>,
    rosters: watch::Sender<Arc<Roster>>,
    /// Held from reading the chain until its successor is stored and visible.
    writing: Mutex<()>,
}

impl Replica {
    /// Loads and verifies what is stored. A node that is in no fleet starts one of its own.
    pub async fn open(deps: &Deps) -> Result<Arc<Self>, Problem> {
        let chain = match deps.store.read(stored_chain).await? {
            None => ChainStore::new(genesis::found(deps).await?).map_err(roster_problem)?,
            Some(stored) => {
                ChainStore::load(stored.genesis, stored.changes, stored.tombstones, None)
                    .map_err(|error| internal(format!("the stored fleet is not valid: {error}")))?
            }
        };
        genesis::check_identity(deps, &chain)?;
        let live = Live::new(chain, false);
        Ok(Arc::new(Self {
            store: deps.store.clone(),
            clock: deps.clock.clone(),
            rosters: watch::Sender::new(live.roster.clone()),
            live: watch::Sender::new(Arc::new(live)),
            writing: Mutex::default(),
        }))
    }

    pub fn now(&self) -> Arc<Live> {
        self.live.borrow().clone()
    }

    pub fn roster(&self) -> Arc<Roster> {
        self.live.borrow().roster.clone()
    }

    pub fn rosters(&self) -> watch::Receiver<Arc<Roster>> {
        self.rosters.subscribe()
    }

    /// Runs on its own, because a caller that hangs up between the store and the memory would
    /// leave the two different.
    pub async fn change<T: Send + 'static>(
        self: &Arc<Self>,
        next: impl FnOnce(&Live) -> Result<Next<T>, Problem> + Send + 'static,
    ) -> Result<T, Problem> {
        let this = self.clone();
        let task = tokio::spawn(async move {
            let _writing = this.writing.lock().await;
            let before = this.now();
            let next = next(&before)?;
            let count = |chain: &ChainStore| (chain.changes().len(), chain.tombstones().count());
            let same = next.chain.roster() == &*before.roster
                && count(&next.chain) == count(&before.chain)
                && next.outdated == before.outdated;
            if !same || next.also.is_some() {
                let (old, new, also) = (before.clone(), next.chain.clone(), next.also);
                this.store
                    .write(move |tx| {
                        store_chain(tx, &old.chain, &new)?;
                        also.map_or(Ok(()), |also| also(tx))
                    })
                    .await?;
            }
            if !same {
                this.publish(next.chain, next.outdated);
            }
            Ok(next.reply)
        });
        task.await
            .map_err(|_| internal("a change of the roster panicked"))?
    }

    /// Leaves this fleet for another one. `also` is stored in the same step.
    pub async fn move_to(
        self: &Arc<Self>,
        check: impl FnOnce(&Live) -> Result<(), Problem> + Send + 'static,
        chain: ChainStore,
        also: Also,
    ) -> Result<(), Problem> {
        let this = self.clone();
        let task = tokio::spawn(async move {
            let _writing = this.writing.lock().await;
            let before = this.now();
            check(&before)?;
            let (new, now) = (chain.clone(), this.clock.now());
            this.store
                .write(move |tx| {
                    replace_chain(tx, &before.chain, &new, now)?;
                    also(tx)
                })
                .await?;
            this.publish(chain, false);
            Ok(())
        });
        task.await
            .map_err(|_| internal("the move to another fleet panicked"))?
    }

    fn publish(&self, chain: ChainStore, outdated: bool) {
        let live = Live::new(chain, outdated);
        let roster = live.roster.clone();
        self.live.send_replace(Arc::new(live));
        self.rosters.send_replace(roster);
    }
}
