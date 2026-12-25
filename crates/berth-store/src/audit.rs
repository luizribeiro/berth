//! Each entry carries a digest of itself and of the one before in its class. Whoever can write the
//! file can also forge a whole chain, so this finds damage and careless edits, not a determined root.

use std::collections::BTreeMap;

use berth_api::AuditRecord;
use berth_types::{Blake3, UnixMillis};
use rusqlite::{OptionalExtension, Row, params};

use crate::{
    StoreError, Tx,
    tx::{decode, encode, from_int, to_int},
};

/// Each has a chain of its own, so the oldest records of one can go while those of the others stay
/// and still verify.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AuditClass {
    Allowed,
    /// Everything that was not allowed.
    Refused,
    GuestAllowed,
    GuestRefused,
}

impl AuditClass {
    pub fn of(record: &AuditRecord) -> Self {
        match (record.is_from_guest(), record.is_allowed()) {
            (false, true) => Self::Allowed,
            (false, false) => Self::Refused,
            (true, true) => Self::GuestAllowed,
            (true, false) => Self::GuestRefused,
        }
    }

    const fn key(self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::Refused => "refused",
            Self::GuestAllowed => "guestAllowed",
            Self::GuestRefused => "guestRefused",
        }
    }
}

/// What a page of the log should hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuditPage {
    /// The newest records when absent.
    pub since: Option<UnixMillis>,
    /// A page has more when that many share a time with others, so the next page can start right
    /// after the last time in this one.
    pub limit: u32,
    /// Leave out what was allowed.
    pub denied: bool,
}

/// The last entry of a class.
#[derive(Clone, Copy)]
struct Link {
    seq: u64,
    digest: [u8; 32],
}

impl Link {
    fn next(&self, seq: u64, body: &str) -> Self {
        let mut input = self.digest.to_vec();
        input.extend(seq.to_be_bytes());
        input.extend(body.as_bytes());
        Self {
            seq,
            digest: *Blake3::of(&input).as_bytes(),
        }
    }
}

const START: Link = Link {
    seq: 0,
    digest: [0; 32],
};

impl Tx<'_> {
    /// Links the record to the previous one of its class, so a gap or an edit shows. Numbers count
    /// all classes together.
    pub fn append_audit(&mut self, record: &AuditRecord) -> Result<u64, StoreError> {
        let class = AuditClass::of(record);
        let body = encode(record)?;
        let last: Option<i64> = self
            .connection
            .prepare_cached("SELECT max(seq) FROM audit_chain")?
            .query_row([], |row| row.get(0))?;
        let seq = last.map_or(0, i64::unsigned_abs) + 1;
        let link = self.last_audit(class)?.unwrap_or(START).next(seq, &body);
        self.connection
            .prepare_cached(
                "INSERT INTO audit (seq, class, at, body, digest) VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute(params![
                to_int(seq)?,
                class.key(),
                to_int(record.at.0)?,
                body,
                link.digest
            ])?;
        self.connection
            .prepare_cached(
                "INSERT INTO audit_chain (class, seq, digest, dropped, size) \
                 VALUES (?1, ?2, ?3, zeroblob(32), ?4) ON CONFLICT (class) DO UPDATE \
                 SET seq = excluded.seq, digest = excluded.digest, size = size + excluded.size",
            )?
            .execute(params![
                class.key(),
                to_int(seq)?,
                link.digest,
                to_int(body.len() as u64)?
            ])?;
        Ok(seq)
    }

    fn last_audit(&self, class: AuditClass) -> Result<Option<Link>, StoreError> {
        let link = |row: &Row<'_>| {
            Ok(Link {
                seq: from_int(row, 0)?,
                digest: row.get(1)?,
            })
        };
        Ok(self
            .connection
            .prepare_cached("SELECT seq, digest FROM audit_chain WHERE class = ?1")?
            .query_row([class.key()], link)
            .optional()?)
    }

    /// From this time on, oldest first.
    pub fn audit_since(&self, at: UnixMillis, limit: u32) -> Result<Vec<AuditRecord>, StoreError> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT body FROM audit WHERE at >= ?1 ORDER BY seq LIMIT ?2")?;
        let bodies =
            statement.query_map(params![to_int(at.0)?, limit], |row| row.get::<_, String>(0))?;
        bodies.map(|body| decode(&body?)).collect()
    }

    /// Oldest first.
    pub fn audit_page(&self, page: AuditPage) -> Result<Vec<AuditRecord>, StoreError> {
        const CLASSES: &str = "(NOT ?2 OR class IN ('refused', 'guestRefused'))";
        let order = if page.since.is_some() { "ASC" } else { "DESC" };
        let since = to_int(page.since.unwrap_or(UnixMillis(0)).0)?;
        let last: Option<i64> = self
            .connection
            .prepare_cached(&format!(
                "SELECT at FROM audit WHERE at >= ?1 AND {CLASSES} \
                 ORDER BY at {order}, seq {order} LIMIT 1 OFFSET ?3"
            ))?
            .query_row(
                params![since, page.denied, page.limit.saturating_sub(1)],
                |row| row.get(0),
            )
            .optional()?;
        let (from, to) = match (page.since, last) {
            (_, None) => (since, i64::MAX),
            (Some(_), Some(last)) => (since, last),
            (None, Some(last)) => (last, i64::MAX),
        };
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT body FROM audit WHERE at >= ?1 AND at <= ?3 AND {CLASSES} ORDER BY at, seq"
        ))?;
        let bodies = statement.query_map(params![from, page.denied, to], |row| {
            row.get::<_, String>(0)
        })?;
        bodies.map(|body| decode(&body?)).collect()
    }

    /// In bytes of record bodies.
    pub fn audit_size(&self, class: AuditClass) -> Result<u64, StoreError> {
        let size = self
            .connection
            .prepare_cached("SELECT size FROM audit_chain WHERE class = ?1")?
            .query_row([class.key()], |row| from_int(row, 0))
            .optional()?;
        Ok(size.unwrap_or(0))
    }

    /// Drops the oldest entries of the class until it has no more than `keep` bytes. The rest still
    /// verifies.
    pub fn trim_audit(&mut self, class: AuditClass, keep: u64) -> Result<(), StoreError> {
        let mut size = self.audit_size(class)?;
        let mut last = None;
        let mut statement = self.connection.prepare_cached(
            "SELECT seq, digest, octet_length(body) FROM audit WHERE class = ?1 ORDER BY seq",
        )?;
        let mut rows = statement.query([class.key()])?;
        while size > keep
            && let Some(row) = rows.next()?
        {
            size = size.saturating_sub(from_int(row, 2)?);
            last = Some(Link {
                seq: from_int(row, 0)?,
                digest: row.get(1)?,
            });
        }
        drop(rows);
        drop(statement);
        let Some(last) = last else {
            return Ok(());
        };
        self.connection
            .prepare_cached("DELETE FROM audit WHERE class = ?1 AND seq <= ?2")?
            .execute(params![class.key(), to_int(last.seq)?])?;
        self.connection
            .prepare_cached("UPDATE audit_chain SET dropped = ?2, size = ?3 WHERE class = ?1")?
            .execute(params![class.key(), last.digest, to_int(size)?])?;
        Ok(())
    }

    /// The number of the first entry that does not follow from the one before it, if any. For a
    /// class that lost its end, that is the last entry it had.
    pub fn verify_audit(&self) -> Result<Option<u64>, StoreError> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT class, seq, digest, dropped FROM audit_chain")?;
        let mut chains: BTreeMap<String, (Link, [u8; 32])> = BTreeMap::new();
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let head = Link {
                seq: from_int(row, 1)?,
                digest: row.get(2)?,
            };
            chains.insert(row.get(0)?, (head, row.get(3)?));
        }
        let mut statement = self
            .connection
            .prepare_cached("SELECT class, seq, at, body, digest FROM audit ORDER BY seq")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let (class, seq, at) = (
                row.get::<_, String>(0)?,
                from_int(row, 1)?,
                from_int(row, 2)?,
            );
            let (body, digest) = (row.get::<_, String>(3)?, row.get::<_, Vec<u8>>(4)?);
            let is_own =
                |record: AuditRecord| record.at.0 == at && AuditClass::of(&record).key() == class;
            let Some((_, before)) = chains.get_mut(&class) else {
                return Ok(Some(seq));
            };
            let link = Link {
                seq,
                digest: *before,
            }
            .next(seq, &body);
            if digest != link.digest || !decode(&body).is_ok_and(is_own) {
                return Ok(Some(seq));
            }
            *before = link.digest;
        }
        let mut heads = chains.values();
        let cut = heads.find(|(head, last)| head.digest != *last);
        Ok(cut.map(|(head, _)| head.seq))
    }
}
