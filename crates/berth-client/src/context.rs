use std::path::{Path, PathBuf};

use berth_auth::{PublicKey, SoftwareKey};
use berth_fleet_core::{NodeAddr, RelayRecord};
use berth_types::{FleetId, Name};
use serde::{Deserialize, Serialize};

use crate::ClientError;

/// A fleet this device may use, and what it trusted when it logged in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Context {
    pub name: Name,
    pub fleet: FleetId,
    pub signer: KeyRef,
    pub user: Name,
    pub nodes: Vec<NodeAddr>,
    pub relays: Vec<RelayRecord>,
    pub authorities: Vec<PublicKey>,
}

/// Where the device's private key is. The key itself never appears in a context.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum KeyRef {
    File(PathBuf),
}

impl KeyRef {
    /// Refuses a key file that others can read.
    pub fn load(&self) -> Result<SoftwareKey, ClientError> {
        todo!()
    }
}

/// The contexts in the user's configuration directory.
#[derive(Clone, Debug)]
pub struct ContextStore {
    dir: PathBuf,
}

impl ContextStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn list(&self) -> Result<Vec<Context>, ClientError> {
        todo!()
    }

    pub fn get(&self, _name: &Name) -> Result<Context, ClientError> {
        todo!()
    }

    pub fn put(&self, _context: &Context) -> Result<(), ClientError> {
        todo!()
    }

    pub fn delete(&self, _name: &Name) -> Result<(), ClientError> {
        todo!()
    }

    pub fn current(&self) -> Result<Option<Name>, ClientError> {
        todo!()
    }

    pub fn set_current(&self, _name: &Name) -> Result<(), ClientError> {
        todo!()
    }
}
