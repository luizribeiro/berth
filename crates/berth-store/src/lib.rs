//! A document store on SQLite. One thread writes, every write is synced, and kinds need no
//! migration.
#![allow(clippy::todo)]

use std::{marker::PhantomData, path::Path, sync::Arc};

use berth_api::{AuditRecord, Event, EventAction, Kind};
use berth_types::{Name, UnixMillis};
use rusqlite::Connection;
use serde::{Serialize, de::DeserializeOwned};
use tokio::sync::broadcast;

pub trait Record: Serialize + DeserializeOwned + Send + 'static {
    const KIND: &'static str;

    fn key(&self) -> String;
}

/// Rises with every write of a record. The API uses it as the ETag.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Versioned<R> {
    pub version: Version,
    pub record: R,
}

/// What a write requires of the record it replaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expect {
    Any,
    Absent,
    Version(Version),
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("the record already exists")]
    Exists,
    #[error("the record does not exist")]
    Missing,
    #[error("the record changed in the meantime")]
    Stale,
    #[error("the stored record is not valid: {0}")]
    Corrupt(String),
    #[error("another berthd is using this store")]
    InUse,
    #[error("the store is closed")]
    Closed,
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
}

/// An event before the store gives it a sequence number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewEvent {
    pub at: UnixMillis,
    pub kind: Kind,
    pub action: EventAction,
    pub id: String,
    pub name: Option<Name>,
    pub project: Option<Name>,
    pub message: String,
}

#[derive(Clone)]
pub struct Store {
    events: broadcast::Sender<Event>,
    _writer: Arc<()>,
}

impl Store {
    pub fn open(_path: &Path) -> Result<Self, StoreError> {
        todo!()
    }

    pub fn in_memory() -> Self {
        todo!()
    }

    pub async fn read<R: Send + 'static>(
        &self,
        _f: impl FnOnce(&Tx<'_>) -> Result<R, StoreError> + Send + 'static,
    ) -> Result<R, StoreError> {
        todo!()
    }

    /// All or nothing: an error or a crash leaves no trace of the closure's writes.
    pub async fn write<R: Send + 'static>(
        &self,
        _f: impl FnOnce(&mut Tx<'_>) -> Result<R, StoreError> + Send + 'static,
    ) -> Result<R, StoreError> {
        todo!()
    }

    /// Events from now on. A receiver that falls behind is told how many it missed.
    pub fn watch(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }
}

pub struct Tx<'a> {
    connection: &'a Connection,
    _not_send: PhantomData<*const ()>,
}

impl Tx<'_> {
    pub fn get<R: Record>(&self, _key: &str) -> Result<Option<Versioned<R>>, StoreError> {
        let _ = self.connection;
        todo!()
    }

    pub fn list<R: Record>(&self) -> Result<Vec<Versioned<R>>, StoreError> {
        todo!()
    }

    pub fn put<R: Record>(&mut self, _record: &R, _expect: Expect) -> Result<Version, StoreError> {
        todo!()
    }

    pub fn delete<R: Record>(&mut self, _key: &str, _expect: Expect) -> Result<(), StoreError> {
        todo!()
    }

    pub fn append_event(&mut self, _event: NewEvent) -> Result<u64, StoreError> {
        todo!()
    }

    pub fn events_since(&self, _seq: u64, _limit: u32) -> Result<Vec<Event>, StoreError> {
        todo!()
    }

    /// Links the record to the previous one by its digest, so a gap or an edit shows.
    pub fn append_audit(&mut self, _record: &AuditRecord) -> Result<u64, StoreError> {
        todo!()
    }

    pub fn audit_since(
        &self,
        _at: UnixMillis,
        _limit: u32,
    ) -> Result<Vec<AuditRecord>, StoreError> {
        todo!()
    }

    /// The position of the first broken link, if any.
    pub fn verify_audit(&self) -> Result<Option<u64>, StoreError> {
        todo!()
    }
}
