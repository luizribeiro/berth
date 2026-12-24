//! Each entry carries a digest of itself and of the one before. Whoever can write the file can
//! also forge a whole chain, so this finds damage and careless edits, not a determined root.

use berth_api::AuditRecord;
use berth_types::{Blake3, UnixMillis};
use rusqlite::{Row, params};

use crate::{
    StoreError, Tx,
    tx::{decode, encode, from_int, to_int},
};

struct Link {
    seq: u64,
    digest: [u8; 32],
}

impl Link {
    fn next(&self, body: &str) -> Self {
        let seq = self.seq + 1;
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
    /// Links the record to the previous one by its digest, so a gap or an edit shows.
    pub fn append_audit(&mut self, record: &AuditRecord) -> Result<u64, StoreError> {
        let body = encode(record)?;
        let link = self.head()?.next(&body);
        self.connection
            .prepare_cached("INSERT INTO audit (seq, at, body, digest) VALUES (?1, ?2, ?3, ?4)")?
            .execute(params![
                to_int(link.seq)?,
                to_int(record.at.0)?,
                body,
                link.digest
            ])?;
        self.connection
            .prepare_cached("UPDATE head SET audit_seq = ?1, audit_digest = ?2")?
            .execute(params![to_int(link.seq)?, link.digest])?;
        Ok(link.seq)
    }

    fn head(&self) -> Result<Link, StoreError> {
        self.connection
            .prepare_cached("SELECT audit_seq, audit_digest FROM head")?
            .query_row([], |row| {
                Ok(Link {
                    seq: from_int(row, 0)?,
                    digest: row.get(1)?,
                })
            })
            .map_err(Into::into)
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

    /// The position of the first broken link, if any.
    pub fn verify_audit(&self) -> Result<Option<u64>, StoreError> {
        let entry = |row: &Row<'_>| {
            Ok((
                from_int(row, 0)?,
                from_int(row, 1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Vec<u8>>(3)?,
            ))
        };
        let mut statement = self
            .connection
            .prepare_cached("SELECT seq, at, body, digest FROM audit ORDER BY seq")?;
        let mut last = START;
        for row in statement.query_map([], entry)? {
            let (seq, at, body, digest) = row?;
            let link = last.next(&body);
            let intact = seq == link.seq
                && digest == link.digest
                && decode::<AuditRecord>(&body).is_ok_and(|record| record.at.0 == at);
            if !intact {
                return Ok(Some(link.seq));
            }
            last = link;
        }
        let head = self.head()?;
        let complete = head.seq == last.seq && head.digest == last.digest;
        Ok((!complete).then_some(last.seq + 1))
    }
}
