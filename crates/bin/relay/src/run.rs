use std::{
    fs, io,
    net::{SocketAddr, TcpListener},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, PoisonError, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Context;
use berth_api::RelayServerSpec;
use berth_fleet_core::{ChainStore, Roster, follow};
use berth_transport::{
    PeerAdmission, RelayConfig, RelayFilesError, RosterAdmission, RosterSnapshot, refusals_log,
};
use berth_types::UnixMillis;
use tokio::{
    task::spawn_blocking,
    time::{Instant, MissedTickBehavior, interval},
};

use crate::{RelayError, RelayHandle, prepare, serve};

const POLL: Duration = Duration::from_secs(1);

/// Between attempts to use new settings, for example while their certificate is still missing.
const RETRY: Duration = Duration::from_secs(5);

fn now() -> UnixMillis {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    UnixMillis(since.as_millis().try_into().unwrap_or(u64::MAX))
}

/// Another file under the same name, or the same file with other content.
type Version = (u64, i64, i64, u64);

fn version(path: &Path) -> io::Result<Version> {
    let file = fs::metadata(path)?;
    Ok((file.ino(), file.mtime(), file.mtime_nsec(), file.size()))
}

/// Reads a file again whenever another version of it is there.
struct Watched {
    path: PathBuf,
    /// The last version that was read, even if it was no good.
    seen: Option<Version>,
    /// The last attempt could not read the file at all.
    unreadable: bool,
}

impl Watched {
    fn new(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            seen: None,
            unreadable: false,
        }
    }

    /// A version that was read counts as seen, and what is wrong with it is reported once. One that
    /// could not be read is tried again: strangers who open many connections may have used up the
    /// file descriptors, and a removal must not be missed because of that.
    async fn changed<T: Send + 'static>(
        &mut self,
        read: impl FnOnce(&Path) -> Result<T, RelayFilesError> + Send + 'static,
    ) -> Option<T> {
        let now = version(&self.path).ok()?;
        if self.seen == Some(now) {
            return None;
        }
        let path = self.path.clone();
        let read = match spawn_blocking(move || read(&path)).await {
            Ok(read) => read,
            Err(error) => std::panic::resume_unwind(error.into_panic()),
        };
        let was_unreadable = self.unreadable;
        self.unreadable = matches!(read, Err(RelayFilesError::Io { .. }));
        if !self.unreadable {
            self.seen = Some(now);
        }
        match read {
            Ok(content) => return Some(content),
            Err(error) if self.unreadable && !was_unreadable => {
                tracing::error!(%error, "trying again to read a file that has changed");
            }
            Err(_) if self.unreadable => {}
            Err(error) => tracing::error!(%error, "ignoring a new file"),
        }
        None
    }
}

/// The fleet as berthd last described it. Every description is verified from the pinned id on.
struct Members(RwLock<(Arc<ChainStore>, Arc<Roster>)>);

impl Members {
    fn new(chain: ChainStore) -> Self {
        let roster = Arc::new(chain.roster().clone());
        Self(RwLock::new((Arc::new(chain), roster)))
    }

    fn current(&self) -> (Arc<ChainStore>, Arc<Roster>) {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Follows the new chain if a node that has the current one would, and says whether anything is
    /// new. An older one, or one that the home node signed beside it, would let in who was removed.
    fn update(&self, new: ChainStore) -> anyhow::Result<bool> {
        let (chain, roster) = self.current();
        let followed = follow(&chain, new.changes())?.chain;
        anyhow::ensure!(
            followed.roster().head() == new.roster().head()
                && (followed.roster().buried()).is_subset(new.roster().buried()),
            "it is older than the one in use"
        );
        if *new.roster() == *roster {
            return Ok(false);
        }
        let mut current = self.0.write().unwrap_or_else(PoisonError::into_inner);
        *current = Self::new(new).current();
        Ok(true)
    }
}

/// A relay with the settings it runs with.
struct Running {
    relay: RelayHandle,
    server: RelayServerSpec,
}

impl Running {
    fn new(relay: RelayHandle, server: &RelayServerSpec) -> Self {
        tracing::info!(address = %relay.bound(), url = server.url, "relaying");
        let server = server.clone();
        Self { relay, server }
    }
}

struct Starter {
    admit: Arc<dyn PeerAdmission>,
    refusals: PathBuf,
}

impl Starter {
    async fn start(&self, server: &RelayServerSpec) -> Result<Running, RelayError> {
        let relay = serve(server, self.admit.clone(), Some(&self.refusals)).await?;
        Ok(Running::new(relay, server))
    }

    /// Uses the new settings, or says why the old ones stay in use. Sessions end only when the new
    /// settings are likely to work.
    async fn switch(
        &self,
        old: Running,
        server: &RelayServerSpec,
    ) -> anyhow::Result<(Running, Result<(), RelayError>)> {
        let prepared = prepare(server, self.admit.clone(), Some(&self.refusals)).await;
        let prepared = prepared.and_then(|prepared| {
            check_address(server.bind, old.relay.bound())?;
            Ok(prepared)
        });
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return Ok((old, Err(error))),
        };
        if let Err(error) = old.relay.shutdown().await {
            tracing::warn!(%error, "the relay did not stop in good order");
        }
        match prepared.start().await {
            Ok(relay) => Ok((Running::new(relay, server), Ok(()))),
            Err(error) => {
                let old = self.start(&old.server).await;
                let old =
                    old.with_context(|| format!("going back to the old settings: {error}"))?;
                Ok((old, Err(error)))
            }
        }
    }
}

/// Whether the relay can listen there once it has left the address `current`.
fn check_address(new: SocketAddr, current: SocketAddr) -> Result<(), RelayError> {
    match TcpListener::bind(new) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AddrInUse && new.port() == current.port() => {
            Ok(())
        }
        Err(error) => Err(RelayError::Start(format!("{new}: {error}"))),
    }
}

/// Runs the relay that the file describes, and follows changes of the file and of the roster it
/// names. What cannot be used is reported, and the relay goes on with what it has.
pub async fn run(
    config: &Path,
    ready: impl FnOnce(&RelayHandle),
    shutdown: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    let mut config_file = Watched::new(config);
    let mut settings =
        (config_file.changed(RelayConfig::read).await).context("the settings cannot be read")?;
    let fleet = settings.fleet;
    let read_roster = move |path: &Path| RosterSnapshot::read(path)?.verify(fleet);
    let mut roster_file = Watched::new(&settings.roster);
    let chain = (roster_file.changed(read_roster).await).context("the roster cannot be trusted")?;
    let members = Arc::new(Members::new(chain));
    let roster = {
        let members = members.clone();
        move || members.current().1
    };
    let starter = Starter {
        admit: Arc::new(RosterAdmission::new(roster, now)),
        refusals: refusals_log(config.parent().unwrap_or(Path::new("."))),
    };
    let mut running = starter.start(&settings.server).await?;
    ready(&running.relay);

    let mut ticks = interval(POLL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut shutdown = std::pin::pin!(shutdown);
    let mut next_try = Instant::now();
    loop {
        tokio::select! {
            () = &mut shutdown => break,
            _ = ticks.tick() => {}
        }
        if let Some(new) = config_file.changed(RelayConfig::read).await {
            if new.fleet == fleet {
                if new.roster != settings.roster {
                    roster_file = Watched::new(&new.roster);
                }
                settings = new;
                next_try = Instant::now();
            } else {
                // Only a new relay may believe in another fleet.
                tracing::error!(fleet = %new.fleet, "ignoring the settings of another fleet");
            }
        }
        if running.server != settings.server && next_try <= Instant::now() {
            let done;
            (running, done) = starter.switch(running, &settings.server).await?;
            if let Err(error) = done {
                tracing::error!(%error, "the old settings stay in use for now");
                next_try = Instant::now() + RETRY;
            }
        }
        if let Some(chain) = roster_file.changed(read_roster).await {
            match members.update(chain) {
                Ok(true) => tracing::info!("the fleet has changed"),
                Ok(false) => {}
                Err(error) => {
                    tracing::error!(error = %format!("{error:#}"), "ignoring the new roster");
                }
            }
        }
        // Keys also end at a given time, without any change.
        running.relay.reevaluate();
    }
    Ok(running.relay.shutdown().await?)
}

#[cfg(test)]
mod tests {
    use berth_fleet_core::{Removed, RosterOp};

    use super::*;
    use crate::fleet::{Fleet, device};

    const LAPTOP: u8 = 20;

    fn new_fleet() -> Fleet {
        let fleet = Fleet::new(1, [1; 32]);
        fleet.add_device(LAPTOP);
        fleet
    }

    #[test]
    fn a_chain_that_forgets_a_removal_is_not_followed() {
        let fleet = new_fleet();
        let old = fleet.fork();
        let same_length = fleet.fork();
        same_length.add_device(30);
        let longer = same_length.fork();
        longer.add_device(31);
        fleet.push(RosterOp::RevokeKey { id: device(LAPTOP) });
        let members = Members::new(old.chain());
        assert!(members.update(fleet.chain()).unwrap());
        assert!(!members.update(fleet.chain()).unwrap());
        for wrong in [&old, &same_length, &longer] {
            assert!(members.update(wrong.chain()).is_err());
            assert_eq!(members.current().1.head(), fleet.roster().head());
        }

        // A burial is not in the chain, so the head alone does not tell.
        let before = fleet.fork();
        fleet.bury(Removed::Key(device(LAPTOP)));
        assert!(members.update(fleet.chain()).unwrap());
        assert!(members.update(before.chain()).is_err());
        fleet.add_device(32);
        assert!(members.update(fleet.chain()).unwrap());
    }

    #[tokio::test]
    async fn a_version_that_cannot_be_read_yet_is_read_later() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("roster.bin");
        fs::write(&path, "new").unwrap();
        let mut file = Watched::new(&path);
        let busy = |path: &Path| -> Result<String, _> {
            let source = io::Error::other("too many open files");
            Err(RelayFilesError::Io {
                path: path.to_owned(),
                source,
            })
        };
        let good = |path: &Path| Ok(fs::read_to_string(path).unwrap());
        assert_eq!(file.changed(busy).await, None);
        assert_eq!(file.changed(busy).await, None);
        assert_eq!(file.changed(good).await.unwrap(), "new");
        assert_eq!(file.changed(good).await, None);

        fs::write(&path, "broken").unwrap();
        let broken = |path: &Path| -> Result<String, _> {
            Err(RelayFilesError::Malformed {
                path: path.to_owned(),
                why: "it is broken".into(),
            })
        };
        assert_eq!(file.changed(broken).await, None);
        assert_eq!(file.changed(good).await, None, "it was read twice");
    }

    #[test]
    fn an_address_in_use_is_free_soon_only_if_the_relay_has_it() {
        let taken = TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = (taken.local_addr().unwrap(), taken);
        let elsewhere = SocketAddr::from(([127, 0, 0, 1], 0));
        assert!(check_address(elsewhere, elsewhere).is_ok());
        assert!(check_address(taken.0, taken.0).is_ok());
        assert!(check_address(taken.0, elsewhere).is_err());
        // Nobody has this address.
        assert!(check_address("192.0.2.1:9".parse().unwrap(), taken.0).is_err());
    }
}
