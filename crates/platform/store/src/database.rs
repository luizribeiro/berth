use std::{
    cell::Cell,
    fs::{File, OpenOptions, TryLockError},
    io,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::Duration,
};

use rusqlite::{Connection, OpenFlags};

use crate::{StoreError, reserve::Reserve};

/// Of the tables. Records have their own.
const SCHEMA: u32 = 1;

const TABLES: &str = "
    CREATE TABLE record (
        kind TEXT NOT NULL,
        key TEXT NOT NULL,
        schema INTEGER NOT NULL,
        version INTEGER NOT NULL,
        body TEXT NOT NULL,
        PRIMARY KEY (kind, key)
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE event (seq INTEGER PRIMARY KEY, body TEXT NOT NULL) STRICT;
    CREATE TABLE audit (
        seq INTEGER PRIMARY KEY,
        class TEXT NOT NULL,
        at INTEGER NOT NULL,
        body TEXT NOT NULL,
        digest BLOB NOT NULL
    ) STRICT;
    CREATE INDEX audit_at ON audit (at);
    CREATE INDEX audit_class ON audit (class, seq);
    CREATE TABLE audit_chain (
        class TEXT PRIMARY KEY,
        seq INTEGER NOT NULL,
        digest BLOB NOT NULL,
        dropped BLOB NOT NULL,
        size INTEGER NOT NULL
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE head (
        id INTEGER PRIMARY KEY CHECK (id = 0),
        version INTEGER NOT NULL
    ) STRICT;
    INSERT INTO head VALUES (0, 0);
";

pub struct Database {
    pub connection: Connection,
    /// Only whoever writes to a disk has one.
    pub reserve: Option<Reserve>,
    /// For tests.
    pub is_full: Cell<bool>,
    /// Held after the connection is closed: fields are dropped in order.
    _lock: Option<File>,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let lock = private_file(&path.with_extension("lock"))?;
        lock.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => StoreError::InUse,
            TryLockError::Error(error) => error.into(),
        })?;
        // roostd writes some small files when it starts, and may have to start on a full disk.
        let reserve = Reserve::beside(path);
        reserve.give();
        // SQLite gives its other files the permissions of this one.
        private_file(path)?;
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        // An answer to a client must survive a power cut.
        connection.pragma_update(None, "synchronous", "FULL")?;
        create_tables(&connection)?;
        Ok(Self {
            connection,
            reserve: Some(reserve),
            is_full: Cell::default(),
            _lock: Some(lock),
        })
    }

    /// Needs a writer that is open already.
    pub fn open_reader(path: &Path) -> Result<Self, StoreError> {
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.pragma_update(None, "query_only", true)?;
        Ok(Self {
            connection,
            reserve: None,
            is_full: Cell::default(),
            _lock: None,
        })
    }

    pub fn in_memory() -> Result<Self, StoreError> {
        let connection = Connection::open_in_memory()?;
        create_tables(&connection)?;
        Ok(Self {
            connection,
            reserve: None,
            is_full: Cell::default(),
            _lock: None,
        })
    }
}

fn private_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
}

fn create_tables(connection: &Connection) -> Result<(), StoreError> {
    let transaction = connection.unchecked_transaction()?;
    let found: u32 = transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
    match found {
        SCHEMA => return Ok(()),
        0 => {}
        _ => {
            return Err(StoreError::SchemaMismatch {
                what: "the database".into(),
                found,
                known: SCHEMA,
            });
        }
    }
    transaction.execute_batch(TABLES)?;
    transaction.pragma_update(None, "user_version", SCHEMA)?;
    Ok(transaction.commit()?)
}
