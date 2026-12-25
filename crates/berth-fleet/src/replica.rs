//! This node's copy of the fleet's chain. Every change is stored before anybody sees it.

use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use berth_api::{NodeSettings, Problem};
use berth_auth::{Nodes, Policy, Signed};
use berth_fleet_core::{ChainStore, Roster, RosterError};
use berth_service::{Clock, Deps};
use berth_store::{Store, StoreError, Tx};
use tokio::sync::{Mutex, watch};

use crate::{
    errors::{internal, roster_problem},
    genesis,
    history::History,
    records::{HighWater, drop_forgotten, replace_chain, store_chain, stored_chain},
};

/// The fleet as this node knows it at one moment.
pub struct Live {
    pub chain: ChainStore,
    pub roster: Arc<Roster>,
    pub facts: Arc<Nodes>,
    /// Another node has a change that this version of berth cannot read.
    pub outdated: bool,
    history: OnceLock<History>,
}

impl Live {
    fn new(chain: ChainStore, outdated: bool) -> Self {
        Self {
            roster: Arc::new(chain.roster().clone()),
            facts: Arc::new(chain.roster().facts().clone()),
            chain,
            outdated,
            history: OnceLock::new(),
        }
    }

    pub fn history(&self) -> &History {
        self.history.get_or_init(|| History::of(&self.chain))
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
    high: PathBuf,
    live: watch::Sender<Arc<Live>>,
    rosters: watch::Sender<Arc<Roster>>,
    settings: watch::Sender<Arc<NodeSettings>>,
    /// Whether the store may have removals that the fleet has forgotten.
    has_forgotten: AtomicBool,
    /// Held from reading the chain until its successor is stored and visible.
    writing: Mutex<()>,
}

impl Replica {
    /// Loads and verifies what is stored. A node that is in no fleet starts one of its own.
    pub async fn open(deps: &Deps, settings: NodeSettings) -> Result<Arc<Self>, Problem> {
        let high = deps.host.paths().daemon().join("roster.head");
        let chain = match deps.store.read(stored_chain).await? {
            None => ChainStore::new(genesis::found(deps).await?).map_err(roster_problem)?,
            Some(stored) => {
                let fleet = ChainStore::new(stored.genesis.clone())
                    .map_err(|error| internal(format!("the stored fleet is not valid: {error}")))?
                    .roster()
                    .fleet_id();
                let high = match read_high(&high).map_err(|error| cannot("read", &high, &error))? {
                    // The last join was stored, and berthd stopped before it could note that.
                    Some(high) if high.fleet != fleet && stored.former.contains(&high.fleet) => {
                        None
                    }
                    Some(high) if high.fleet != fleet => return Err(rolled_back()),
                    high => high,
                };
                let head = high.as_ref().map(|high| (high.epoch, high.seq));
                // Also those that the chain leaves out, see `store_chain`.
                let there: BTreeSet<_> = stored.tombstones.iter().map(Signed::digest).collect();
                let chain =
                    ChainStore::load(stored.genesis, stored.changes, stored.tombstones, head)
                        .map_err(|error| match error {
                            RosterError::RolledBack => rolled_back(),
                            error => internal(format!("the stored fleet is not valid: {error}")),
                        })?;
                if high.is_some_and(|high| !high.tombstones.is_subset(&there)) {
                    return Err(rolled_back());
                }
                chain
            }
        };
        genesis::check_identity(deps, &chain)?;
        write_high(&high, &HighWater::of(&chain))
            .map_err(|error| cannot("write", &high, &error))?;
        let known = chain.clone();
        (deps.store.write(move |tx| drop_forgotten(tx, &known))).await?;
        let live = Live::new(chain, false);
        Ok(Arc::new(Self {
            store: deps.store.clone(),
            clock: deps.clock.clone(),
            high,
            rosters: watch::Sender::new(live.roster.clone()),
            live: watch::Sender::new(Arc::new(live)),
            settings: watch::Sender::new(Arc::new(settings)),
            has_forgotten: false.into(),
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

    pub fn settings(&self) -> Arc<NodeSettings> {
        self.settings.borrow().clone()
    }

    pub fn settings_changes(&self) -> watch::Receiver<Arc<NodeSettings>> {
        self.settings.subscribe()
    }

    pub fn set_settings(&self, settings: NodeSettings) {
        self.settings.send_replace(Arc::new(settings));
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
                this.publish(next.chain, next.outdated).await;
            }
            Ok(next.reply)
        });
        task.await
            .map_err(|_| internal("a change of the roster panicked"))?
    }

    /// Leaves this fleet for another one. `also` gets the policy of both and is stored in the same
    /// step.
    pub async fn move_to(
        self: &Arc<Self>,
        check: impl FnOnce(&Live) -> Result<(), Problem> + Send + 'static,
        chain: ChainStore,
        also: impl FnOnce(&mut Tx<'_>, &Policy, &Policy) -> Result<(), StoreError> + Send + 'static,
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
                    also(tx, before.roster.policy(), new.roster().policy())
                })
                .await?;
            this.publish(chain, false).await;
            Ok(())
        });
        task.await
            .map_err(|_| internal("the move to another fleet panicked"))?
    }

    async fn publish(&self, chain: ChainStore, outdated: bool) {
        // The chain itself is stored, so this only weakens the check at the next start.
        let noted = write_high(&self.high, &HighWater::of(&chain));
        if let Err(error) = &noted {
            tracing::error!(%error, "cannot note how new the roster is");
        }
        let live = Arc::new(Live::new(chain, outdated));
        let before = self.live.send_replace(live.clone());
        self.rosters.send_replace(live.roster.clone());
        let known: BTreeSet<_> = live.chain.tombstones().map(Signed::digest).collect();
        if (before.chain.tombstones()).any(|old| !known.contains(&old.digest())) {
            self.has_forgotten.store(true, Ordering::Relaxed);
        }
        if noted.is_err() || !self.has_forgotten.load(Ordering::Relaxed) {
            return;
        }
        let dropped = self.store.write(move |tx| drop_forgotten(tx, &live.chain));
        match dropped.await {
            Ok(()) => self.has_forgotten.store(false, Ordering::Relaxed),
            // The next change tries again, or the next start.
            Err(error) => tracing::warn!(%error, "keeping removals that the fleet has forgotten"),
        }
    }
}

fn rolled_back() -> Problem {
    internal(format!(
        "{}; restore the newest copy of the database, because this one would bring back keys \
         that were revoked",
        RosterError::RolledBack
    ))
}

fn cannot(what: &str, path: &Path, error: &io::Error) -> Problem {
    internal(format!("cannot {what} {}: {error}", path.display()))
}

fn read_high(path: &Path) -> io::Result<Option<HighWater>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Lies next to the database and not in it, so that an old copy of the database does not match.
fn write_high(path: &Path, high: &HighWater) -> io::Result<()> {
    let unfinished = path.with_extension("new");
    let mut file = File::create(&unfinished)?;
    file.write_all(&serde_json::to_vec(high)?)?;
    file.sync_all()?;
    fs::rename(&unfinished, path)?;
    match path.parent() {
        Some(directory) => File::open(directory)?.sync_all(),
        None => Ok(()),
    }
}
