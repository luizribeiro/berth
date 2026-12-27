//! What berthd and the program that touches the disks say to each other. Both are from the same
//! release, so this may change. berthd never looks into a piece.

use std::{
    fmt,
    io::{self, Read, Write},
};

use berth_types::Blake3;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use zeroize::{Zeroize, ZeroizeOnDrop};

/// More than any piece, with what encryption adds.
const MAX_BODY: usize = 8 << 20;
const MAX_HEAD: usize = 2 << 20;

/// How many parts one [`ToArchive::Known`] may have.
pub const KNOWN_AT_ONCE: usize = 16 << 10;

/// A key that opens something.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
#[serde(transparent)]
pub struct Secret(pub String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// Disks are counted in the order in which the program got them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToArchive {
    /// The digests of what the last backup has, which need not be sent again. They are keyed,
    /// because they stay on the node.
    Known {
        disk: u32,
        parts: Vec<(u64, Blake3)>,
    },
    /// Read every disk, and encrypt it to this recipient.
    Read {
        recipient: String,
        digest_key: [u8; 32],
    },
    /// Write what follows. `series` is the key of the pieces, which only `door` opens.
    Write {
        door: Secret,
        series: Vec<u8>,
        disks: Vec<Content>,
    },
    /// The body is a piece.
    Piece {
        disk: u32,
        part: u64,
    },
    /// No piece follows.
    End,
    /// A stopped move goes straight to the other node over an authenticated stream.
    Export,
    Import,
    BeginDisk {
        size: u64,
    },
    VerifyDisk {
        digest: Blake3,
    },
}

/// Fixed boundaries make holes independent of the file system and of the backing image.
pub const BLOCK: u64 = 1 << 20;

/// The digest commits to the exact byte length and to each nonzero block in order.
pub struct SparseDisk {
    size: u64,
    next: u64,
    digest: Blake3,
}

impl SparseDisk {
    pub fn new(size: u64) -> Self {
        Self {
            size,
            next: 0,
            digest: Blake3::of(&size.to_be_bytes()),
        }
    }

    pub fn length(&self, part: u64) -> io::Result<usize> {
        let offset = part.checked_mul(BLOCK);
        let Some(offset) = offset.filter(|at| part >= self.next && *at < self.size) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "misplaced disk block",
            ));
        };
        usize::try_from((self.size - offset).min(BLOCK)).map_err(io::Error::other)
    }

    pub fn add(&mut self, part: u64, bytes: &[u8]) -> io::Result<Blake3> {
        if bytes.len() != self.length(part)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "wrong disk block size",
            ));
        }
        let digest = Blake3::of(bytes);
        let mut link = [0; 72];
        link[..32].copy_from_slice(self.digest.as_bytes());
        link[32..40].copy_from_slice(&part.to_be_bytes());
        link[40..].copy_from_slice(digest.as_bytes());
        self.digest = Blake3::of(&link);
        self.next = part + 1;
        Ok(digest)
    }

    pub fn digest(&self) -> Blake3 {
        self.digest
    }
}

/// What a disk gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Content {
    /// Of the disk in the backup.
    pub size: u64,
    /// Of its pieces.
    pub chunk: u32,
    /// Only if the disk has just this size. Otherwise it stays as it is: the variables of one firmware
    /// mean nothing to one that keeps them in another form.
    pub same_size: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FromArchive {
    /// What follows is about this disk.
    Disk {
        disk: u32,
        size: u64,
    },
    /// This part is as in the last backup.
    Same {
        disk: u32,
        part: u64,
    },
    /// The body is a piece. A part that is not mentioned is zero.
    Piece {
        disk: u32,
        part: u64,
        digest: Blake3,
    },
    /// Everything was read, or is written and safe on the disk.
    End,
    Failed(String),
}

/// The start of a message: the lengths of its two parts.
pub const PREFIX: usize = 8;

/// The prefix and the head. The body goes after them.
pub fn encode(head: &impl Serialize, body: &[u8]) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; PREFIX];
    bytes = postcard::to_extend(head, bytes).map_err(io::Error::other)?;
    let head = u32::try_from(bytes.len() - PREFIX).map_err(io::Error::other)?;
    let body = u32::try_from(body.len()).map_err(io::Error::other)?;
    bytes[..4].copy_from_slice(&head.to_le_bytes());
    bytes[4..PREFIX].copy_from_slice(&body.to_le_bytes());
    Ok(bytes)
}

/// The lengths of the head and of the body.
pub fn lengths(prefix: [u8; PREFIX]) -> io::Result<(usize, usize)> {
    let [a, b, c, d, e, f, g, h] = prefix;
    let (head, body) = (
        u32::from_le_bytes([a, b, c, d]),
        u32::from_le_bytes([e, f, g, h]),
    );
    let (head, body) = (head as usize, body as usize);
    if head > MAX_HEAD || body > MAX_BODY {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a message is too long",
        ));
    }
    Ok((head, body))
}

pub fn decode<T: DeserializeOwned>(head: &[u8]) -> io::Result<T> {
    postcard::from_bytes(head).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub fn send(to: &mut impl Write, head: &impl Serialize, body: &[u8]) -> io::Result<()> {
    to.write_all(&encode(head, body)?)?;
    to.write_all(body)
}

pub fn receive<T: DeserializeOwned>(from: &mut impl Read) -> io::Result<(T, Vec<u8>)> {
    let mut prefix = [0; PREFIX];
    from.read_exact(&mut prefix)?;
    let (head, body) = lengths(prefix)?;
    let mut bytes = vec![0; head];
    from.read_exact(&mut bytes)?;
    let head = decode(&bytes)?;
    let mut bytes = vec![0; body];
    from.read_exact(&mut bytes)?;
    Ok((head, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sparse_disk_binds_each_block_to_one_position_and_length() {
        let mut disk = SparseDisk::new(2 * BLOCK + 3);
        assert!(disk.length(u64::MAX).is_err());
        assert!(disk.length(3).is_err());
        assert!(disk.add(2, b"xx").is_err());
        disk.add(2, b"end").unwrap();
        assert!(disk.add(2, b"end").is_err());
        assert!(disk.length(1).is_err());
        assert_ne!(disk.digest(), SparseDisk::new(2 * BLOCK + 3).digest());
        assert_ne!(SparseDisk::new(1).digest(), SparseDisk::new(2).digest());
        let mut first = SparseDisk::new(2 * BLOCK);
        let mut last = SparseDisk::new(2 * BLOCK);
        let bytes = vec![1; BLOCK as usize];
        first.add(0, &bytes).unwrap();
        last.add(1, &bytes).unwrap();
        assert_ne!(first.digest(), last.digest());
    }

    #[test]
    fn messages_survive_the_way_and_long_ones_are_refused() {
        let head = FromArchive::Piece {
            disk: 1,
            part: 2,
            digest: Blake3::of(b"x"),
        };
        let mut bytes = Vec::new();
        send(&mut bytes, &head, b"body").unwrap();
        send(&mut bytes, &FromArchive::End, b"").unwrap();
        let mut from = bytes.as_slice();
        assert_eq!(receive(&mut from).unwrap(), (head, b"body".to_vec()));
        assert_eq!(receive(&mut from).unwrap(), (FromArchive::End, Vec::new()));
        assert!(receive::<FromArchive>(&mut from).is_err());
        assert!(lengths([0, 0, 0, 0, 0, 0, 0, 1]).is_err());
        assert!(lengths([0, 0, 0, 1, 0, 0, 0, 0]).is_err());

        let known = ToArchive::Known {
            disk: 0,
            parts: vec![(u64::MAX, Blake3::of(b"")); KNOWN_AT_ONCE],
        };
        let mut prefix = [0; PREFIX];
        prefix.copy_from_slice(&encode(&known, b"").unwrap()[..PREFIX]);
        lengths(prefix).unwrap();
    }
}
