//! A document store on SQLite. One thread writes, every write is synced, and kinds need no
//! migration.

mod audit;
mod database;
mod error;
mod reserve;
mod tx;
mod worker;

use std::{path::Path, sync::Arc};

use berth_api::{Event, EventAction, Kind};
use berth_types::{Name, UniqueName, UnixMillis};
use serde::{Serialize, de::DeserializeOwned};
use tokio::sync::broadcast;

pub use audit::{AuditClass, AuditPage};
pub use error::StoreError;
pub use tx::{Tx, read_row};

use database::Database;
use worker::Worker;

/// How far a slow [`Store::watch`] may fall behind.
const WATCH_BACKLOG: usize = 1024;

pub trait Record: Serialize + DeserializeOwned + Send + 'static {
    const KIND: &'static str;
    /// Raised by every change that an older berthd would misread.
    const SCHEMA: u16;

    fn key(&self) -> String;

    /// Optional features can keep unaffected rows readable by an earlier release.
    /// The selected schema must describe the serialized body on both releases.
    fn write_schema(&self) -> u16 {
        Self::SCHEMA
    }

    /// Turns a record of the older schema `from` into the current one.
    fn upgrade(from: u16, _record: serde_json::Value) -> Result<serde_json::Value, StoreError> {
        Err(StoreError::Corrupt(format!(
            "a {} of schema {from} cannot be upgraded",
            Self::KIND
        )))
    }
}

/// Rises with every write of any record, also after a delete. The API uses it as the ETag.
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

/// An event before the store gives it a sequence number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewEvent {
    pub at: UnixMillis,
    pub kind: Kind,
    pub action: EventAction,
    pub id: String,
    pub name: Option<Name>,
    pub project: Option<UniqueName>,
    pub message: String,
}

/// Closed when the last clone is dropped.
#[derive(Clone)]
pub struct Store {
    events: broadcast::Sender<Event>,
    writer: Arc<Worker>,
    /// A long list does not hold up a write.
    reader: Arc<Worker>,
}

impl Store {
    /// Creates the database if needed. Only one process at a time may have it open.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let writer = Database::open(path)?;
        let reader = Database::open_reader(path)?;
        Ok(Self::new(
            Worker::spawn("store-writer", writer)?,
            Some(Worker::spawn("store-reader", reader)?),
        ))
    }

    pub fn in_memory() -> Result<Self, StoreError> {
        let worker = Worker::spawn("store", Database::in_memory()?)?;
        Ok(Self::new(worker, None))
    }

    fn new(writer: Worker, reader: Option<Worker>) -> Self {
        let writer = Arc::new(writer);
        Self {
            events: broadcast::Sender::new(WATCH_BACKLOG),
            reader: reader.map_or_else(|| Arc::clone(&writer), Arc::new),
            writer,
        }
    }

    /// The closure sees one consistent state, and every write that finished before the call.
    pub async fn read<R: Send + 'static>(
        &self,
        f: impl FnOnce(&Tx<'_>) -> Result<R, StoreError> + Send + 'static,
    ) -> Result<R, StoreError> {
        self.reader
            .run(move |database| {
                let transaction = database.connection.unchecked_transaction()?;
                f(&Tx::new(&transaction, None))
            })
            .await
    }

    /// All or nothing: an error or a crash leaves no trace of the closure's writes. They happen
    /// even if the caller stops waiting.
    pub async fn write<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Tx<'_>) -> Result<R, StoreError> + Send + 'static,
    ) -> Result<R, StoreError> {
        let watchers = self.events.clone();
        self.writer
            .run(move |database| {
                let reserve = database.reserve.as_ref();
                if let Some(reserve) = reserve {
                    reserve.refill();
                }
                let transaction = database.connection.unchecked_transaction()?;
                let mut tx = Tx::new(&transaction, reserve);
                let result = f(&mut tx)?;
                if database.is_full.get() && !tx.has_room {
                    let full = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL);
                    return Err(rusqlite::Error::SqliteFailure(full, None).into());
                }
                let events = tx.finish()?;
                transaction.commit()?;
                for event in events {
                    // Fails only when nobody watches.
                    let _ = watchers.send(event);
                }
                Ok(result)
            })
            .await
    }

    /// From now on the disk is full, and nothing is written but what [`Tx::use_reserve`] helps.
    #[cfg(any(test, feature = "testing"))]
    pub async fn fill_disk(&self) -> Result<(), StoreError> {
        let fill = |database: &Database| {
            database.is_full.set(true);
            Ok(())
        };
        self.writer.run(fill).await
    }

    /// Events from now on. A receiver that falls behind is told how many it missed.
    pub fn watch(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }
}

#[cfg(test)]
mod tests;
