use roost_api::Event;
use rusqlite::{Connection, OptionalExtension, Row, params, types::Type};
use serde::{Serialize, de::DeserializeOwned};

use crate::{Expect, NewEvent, Record, StoreError, Version, Versioned, reserve::Reserve};

/// Older events are dropped. They are news, and the state itself is in the records.
const KEPT_EVENTS: u64 = 10_000;

/// Borrows the thread's connection, so it cannot leave the closure.
pub struct Tx<'a> {
    pub(crate) connection: &'a Connection,
    /// Told to watchers after the commit.
    events: Vec<Event>,
    reserve: Option<&'a Reserve>,
    /// Whether the write can use the reserve.
    pub(crate) has_room: bool,
}

struct Stored {
    key: String,
    schema: u16,
    version: u64,
    body: String,
}

impl Stored {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            key: row.get(0)?,
            schema: row.get(1)?,
            version: from_int(row, 2)?,
            body: row.get(3)?,
        })
    }

    fn check_schema<R: Record>(&self) -> Result<(), StoreError> {
        if self.schema <= R::SCHEMA {
            return Ok(());
        }
        Err(StoreError::NewerSchema {
            what: format!("{} {}", R::KIND, self.key),
            found: self.schema.into(),
            known: R::SCHEMA.into(),
        })
    }

    fn decode<R: Record>(self) -> Result<Versioned<R>, StoreError> {
        self.check_schema::<R>()?;
        let record = if self.schema == R::SCHEMA {
            decode(&self.body)
        } else {
            read_row(self.schema, decode(&self.body)?)
        };
        Ok(Versioned {
            version: Version(self.version),
            record: record.map_err(|error| match error {
                StoreError::Corrupt(why) => {
                    StoreError::Corrupt(format!("{} {}: {why}", R::KIND, self.key))
                }
                other => other,
            })?,
        })
    }
}

/// Reads a row that may be of an earlier schema.
pub fn read_row<R: Record>(schema: u16, row: serde_json::Value) -> Result<R, StoreError> {
    let row = match schema == R::SCHEMA {
        true => row,
        false => R::upgrade(schema, row)?,
    };
    serde_json::from_value(row).map_err(|error| corrupt(&error))
}

impl<'a> Tx<'a> {
    pub(crate) fn new(connection: &'a Connection, reserve: Option<&'a Reserve>) -> Self {
        Self {
            connection,
            events: Vec::new(),
            reserve,
            has_room: false,
        }
    }

    /// Lets this write use the space that is kept back for a full disk. Only what makes room there
    /// may begin with it, and what has begun may end. The guests take what the reserve gives up, so
    /// it would be gone by then if everything used it.
    pub fn use_reserve(&mut self) {
        self.has_room = true;
        if let Some(reserve) = self.reserve {
            reserve.give();
        }
    }

    pub(crate) fn finish(self) -> Result<Vec<Event>, StoreError> {
        if let Some(oldest) = self
            .events
            .last()
            .and_then(|event| event.seq.checked_sub(KEPT_EVENTS))
        {
            self.connection
                .prepare_cached("DELETE FROM event WHERE seq <= ?1")?
                .execute([to_int(oldest)?])?;
        }
        Ok(self.events)
    }

    fn stored<R: Record>(&self, key: &str) -> Result<Option<Stored>, StoreError> {
        self.connection
            .prepare_cached(
                "SELECT key, schema, version, body FROM record WHERE kind = ?1 AND key = ?2",
            )?
            .query_row([R::KIND, key], Stored::from_row)
            .optional()
            .map_err(Into::into)
    }

    pub fn get<R: Record>(&self, key: &str) -> Result<Option<Versioned<R>>, StoreError> {
        self.stored::<R>(key)?.map(Stored::decode).transpose()
    }

    /// All that can be read, and why the others cannot: one damaged record must not hide the rest.
    /// Whoever removes what a record may refer to needs [`Tx::list`].
    pub fn list_readable<R: Record>(
        &self,
    ) -> Result<(Vec<Versioned<R>>, Vec<StoreError>), StoreError> {
        let (mut read, mut damaged) = (Vec::new(), Vec::new());
        for stored in self.stored_of::<R>()? {
            match stored.decode() {
                Ok(record) => read.push(record),
                Err(error @ StoreError::Corrupt(_)) => damaged.push(error),
                Err(error) => return Err(error),
            }
        }
        Ok((read, damaged))
    }

    /// In the order of their keys. Fails if one of them is damaged.
    pub fn list<R: Record>(&self) -> Result<Vec<Versioned<R>>, StoreError> {
        let records = self.stored_of::<R>()?.into_iter();
        records.map(Stored::decode).collect()
    }

    fn stored_of<R: Record>(&self) -> Result<Vec<Stored>, StoreError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT key, schema, version, body FROM record WHERE kind = ?1 ORDER BY key",
        )?;
        let rows = statement.query_map([R::KIND], Stored::from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn put<R: Record>(&mut self, record: &R, expect: Expect) -> Result<Version, StoreError> {
        let key = record.key();
        let existing = self.stored::<R>(&key)?;
        match (&existing, expect) {
            (_, Expect::Any) | (None, Expect::Absent) => {}
            (None, Expect::Version(_)) => return Err(StoreError::Missing),
            (Some(existing), expect) => check(existing, expect)?,
        }
        if let Some(existing) = &existing {
            existing.check_schema::<R>()?;
        }
        let version = self
            .connection
            .prepare_cached("UPDATE head SET version = version + 1 RETURNING version")?
            .query_row([], |row| from_int(row, 0))?;
        self.connection
            .prepare_cached(
                "INSERT OR REPLACE INTO record (kind, key, schema, version, body) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute(params![
                R::KIND,
                key,
                record.write_schema(),
                to_int(version)?,
                encode(record)?
            ])?;
        Ok(Version(version))
    }

    pub fn delete<R: Record>(&mut self, key: &str, expect: Expect) -> Result<(), StoreError> {
        let existing = self.stored::<R>(key)?.ok_or(StoreError::Missing)?;
        check(&existing, expect)?;
        existing.check_schema::<R>()?;
        self.connection
            .prepare_cached("DELETE FROM record WHERE kind = ?1 AND key = ?2")?
            .execute([R::KIND, key])?;
        Ok(())
    }

    pub fn append_event(&mut self, event: NewEvent) -> Result<u64, StoreError> {
        let seq = self.last_event()? + 1;
        let event = Event {
            seq,
            at: event.at,
            kind: event.kind,
            action: event.action,
            id: event.id,
            name: event.name,
            project: event.project.as_ref().map(|project| project.name.clone()),
            project_id: event.project.map(|project| project.id),
            message: event.message,
        };
        self.connection
            .prepare_cached("INSERT INTO event (seq, body) VALUES (?1, ?2)")?
            .execute(params![to_int(seq)?, encode(&event)?])?;
        self.events.push(event);
        Ok(seq)
    }

    /// The number of the newest event, and 0 before the first one.
    pub fn last_event(&self) -> Result<u64, StoreError> {
        let last: Option<i64> = self
            .connection
            .prepare_cached("SELECT max(seq) FROM event")?
            .query_row([], |row| row.get(0))?;
        Ok(last.map_or(0, i64::unsigned_abs))
    }

    /// After `seq`, oldest first. Numbers have no gaps, so a first event after `seq + 1` shows that
    /// some were dropped.
    pub fn events_since(&self, seq: u64, limit: u32) -> Result<Vec<Event>, StoreError> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT body FROM event WHERE seq > ?1 ORDER BY seq LIMIT ?2")?;
        let bodies =
            statement.query_map(params![to_int(seq)?, limit], |row| row.get::<_, String>(0))?;
        bodies.map(|body| decode(&body?)).collect()
    }
}

fn check(existing: &Stored, expect: Expect) -> Result<(), StoreError> {
    match expect {
        Expect::Any => Ok(()),
        Expect::Absent => Err(StoreError::Exists),
        Expect::Version(version) if version.0 == existing.version => Ok(()),
        Expect::Version(_) => Err(StoreError::Stale),
    }
}

fn corrupt(error: &serde_json::Error) -> StoreError {
    StoreError::Corrupt(error.to_string())
}

pub(crate) fn encode<T: Serialize>(value: &T) -> Result<String, StoreError> {
    serde_json::to_string(value).map_err(|error| corrupt(&error))
}

pub(crate) fn decode<T: DeserializeOwned>(body: &str) -> Result<T, StoreError> {
    serde_json::from_str(body).map_err(|error| corrupt(&error))
}

/// SQLite has no unsigned integers.
pub(crate) fn to_int(number: u64) -> Result<i64, StoreError> {
    i64::try_from(number).map_err(|error| StoreError::Corrupt(error.to_string()))
}

pub(crate) fn from_int(row: &Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let number: i64 = row.get(index)?;
    u64::try_from(number).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(index, Type::Integer, Box::new(error))
    })
}
