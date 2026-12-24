//! What berthd tells the relay of its node. The relay is another process, which does not trust
//! berthd to say who is in the fleet.

use std::{
    fs::{self, File, Permissions},
    io::{self, Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use berth_api::RelayServerSpec;
use berth_auth::Signed;
use berth_fleet_core::{ChainStore, Change, Genesis, RosterError, Tombstone};
use berth_types::FleetId;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

const CONFIG: &str = "config.toml";
const ROSTER: &str = "roster.bin";
const REFUSALS: &str = "refusals.log";

const MAX_CONFIG: u64 = 64 << 10;
const MAX_ROSTER: u64 = 256 << 20;

#[derive(Debug, thiserror::Error)]
pub enum RelayFilesError {
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("{}: {why}", path.display())]
    Malformed { path: PathBuf, why: String },
    #[error("the relay belongs to fleet {expected}, and the roster to fleet {got}")]
    WrongFleet { expected: FleetId, got: FleetId },
    #[error(transparent)]
    Roster(#[from] RosterError),
}

/// The argument of `berth-relay --config`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RelayConfig {
    /// No roster of another fleet is believed, whoever wrote it.
    pub fleet: FleetId,
    /// A [`RosterSnapshot`].
    pub roster: PathBuf,
    pub server: RelayServerSpec,
}

impl RelayConfig {
    pub fn read(path: &Path) -> Result<Self, RelayFilesError> {
        let text = String::from_utf8(read(path, MAX_CONFIG)?)
            .map_err(|_| malformed(path, &"it is not text"))?;
        toml::from_str(&text).map_err(|error| malformed(path, &error.message()))
    }
}

/// A signed chain, for whoever has only the id of the fleet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RosterSnapshot {
    pub genesis: Signed<Genesis>,
    pub changes: Vec<Signed<Change>>,
    pub tombstones: Vec<Signed<Tombstone>>,
}

impl RosterSnapshot {
    pub fn of(chain: &ChainStore) -> Self {
        Self {
            genesis: chain.genesis().clone(),
            changes: chain.changes().to_vec(),
            tombstones: chain.tombstones().cloned().collect(),
        }
    }

    pub fn read(path: &Path) -> Result<Self, RelayFilesError> {
        let bytes = read(path, MAX_ROSTER)?;
        match postcard::take_from_bytes(&bytes) {
            Ok((snapshot, [])) => Ok(snapshot),
            _ => Err(malformed(path, &"it is not a roster")),
        }
    }

    /// Follows every signature from the genesis.
    pub fn verify(self, fleet: FleetId) -> Result<ChainStore, RelayFilesError> {
        let chain = ChainStore::load(self.genesis, self.changes, self.tombstones, None)?;
        let got = chain.roster().fleet_id();
        if got != fleet {
            return Err(RelayFilesError::WrongFleet {
                expected: fleet,
                got,
            });
        }
        Ok(chain)
    }
}

/// Written by the relay, one JSON document per line, and read by berthd for its audit log.
pub fn refusals_log(directory: &Path) -> PathBuf {
    directory.join(REFUSALS)
}

/// Gives the relay its settings and the fleet. A running relay notices both within seconds. The
/// directory must exist; its group is the relay's.
pub fn write_relay_files(
    directory: &Path,
    server: &RelayServerSpec,
    chain: &ChainStore,
) -> Result<(), RelayFilesError> {
    let refusals = refusals_log(directory);
    // The relay may write to this file but not create others next to it.
    let create = File::options().create(true).append(true).open(&refusals);
    create
        .and_then(|_| fs::set_permissions(&refusals, Permissions::from_mode(0o660)))
        .map_err(|source| io_error(&refusals, source))?;

    let roster = directory.join(ROSTER);
    let snapshot = postcard::to_stdvec(&RosterSnapshot::of(chain))
        .map_err(|error| malformed(&roster, &error))?;
    replace(&roster, &snapshot)?;
    let config = RelayConfig {
        fleet: chain.roster().fleet_id(),
        roster,
        server: server.clone(),
    };
    let path = directory.join(CONFIG);
    let text = toml::to_string(&config).map_err(|error| malformed(&path, &error))?;
    replace(&path, text.as_bytes())
}

fn io_error(path: &Path, source: io::Error) -> RelayFilesError {
    RelayFilesError::Io {
        path: path.to_owned(),
        source,
    }
}

fn malformed(path: &Path, why: &dyn std::fmt::Display) -> RelayFilesError {
    RelayFilesError::Malformed {
        path: path.to_owned(),
        why: why.to_string(),
    }
}

fn read(path: &Path, limit: u64) -> Result<Vec<u8>, RelayFilesError> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
        .map_err(|source| io_error(path, source))?;
    if bytes.len() as u64 > limit {
        return Err(malformed(path, &"it is too large"));
    }
    Ok(bytes)
}

/// The relay reads whenever it likes, so it must never see half a file.
fn replace(path: &Path, content: &[u8]) -> Result<(), RelayFilesError> {
    // Every new file makes the relay verify the whole roster again.
    if fs::read(path).is_ok_and(|old| old == content) {
        return Ok(());
    }
    let write = || {
        let directory = path.parent().unwrap_or(Path::new("."));
        let mut file = NamedTempFile::new_in(directory)?;
        file.write_all(content)?;
        file.as_file()
            .set_permissions(Permissions::from_mode(0o640))?;
        file.persist(path)?;
        Ok(())
    };
    write().map_err(|source| io_error(path, source))
}
