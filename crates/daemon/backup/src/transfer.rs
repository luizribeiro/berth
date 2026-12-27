//! What roostd and roost-archive send each other, on a thread that may wait.

use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::Arc,
    time::{Duration, Instant},
};

use roost_backup_core::{
    PieceList, SeriesDir,
    wire::{self, Content, FromArchive, KNOWN_AT_ONCE, Secret, ToArchive},
};
use roost_types::{Blake3, SeriesId, Sha256};
use serde::{Deserialize, Serialize};

use crate::keeper::{Keeper, KeeperError, Leaving};

/// Reading a large disk that a guest filled with zeros says nothing for a long time.
const PATIENCE: Duration = Duration::from_secs(60 * 60);
const LOOK: Duration = Duration::from_millis(500);

#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error(transparent)]
    Keeper(#[from] KeeperError),
    #[error("{0}")]
    Archive(String),
    #[error("the backup needs more room than it may have")]
    Full,
}

struct Line<'a> {
    stream: UnixStream,
    leaving: Leaving<'a>,
}

impl Line<'_> {
    fn wait<T>(&self, mut act: impl FnMut(&UnixStream) -> io::Result<T>) -> io::Result<T> {
        let started = Instant::now();
        loop {
            match act(&self.stream) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                done => return done,
            }
            if (self.leaving)() {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            if started.elapsed() > PATIENCE {
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
    }
}

impl Read for Line<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.wait(|mut stream| stream.read(buffer))
    }
}

impl Write for Line<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.wait(|mut stream| stream.write(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Archive<'a>(Line<'a>);

impl<'a> Archive<'a> {
    fn new(stream: UnixStream, leaving: Leaving<'a>) -> Result<Self, TransferError> {
        let ready = stream
            .set_nonblocking(false)
            .and_then(|()| stream.set_read_timeout(Some(LOOK)))
            .and_then(|()| stream.set_write_timeout(Some(LOOK)));
        ready.map_err(|error| TransferError::Archive(error.to_string()))?;
        Ok(Self(Line { stream, leaving }))
    }

    fn lost(&self, error: &io::Error) -> TransferError {
        if (self.0.leaving)() {
            return KeeperError::Leaving.into();
        }
        let reason = match error.kind() {
            io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe => {
                "the program that reads and writes the disks ended".to_owned()
            }
            _ => format!("the program that reads and writes the disks: {error}"),
        };
        TransferError::Archive(reason)
    }

    fn receive(&mut self) -> Result<(FromArchive, Vec<u8>), TransferError> {
        match wire::receive(&mut self.0) {
            Ok((FromArchive::Failed(reason), _)) => Err(TransferError::Archive(reason)),
            Ok(message) => Ok(message),
            Err(error) => Err(self.lost(&error)),
        }
    }

    fn send(&mut self, message: &ToArchive, body: &[u8]) -> Result<(), TransferError> {
        let Err(error) = wire::send(&mut self.0, message, body) else {
            return Ok(());
        };
        // It says why before it hangs up.
        match self.receive() {
            Err(said @ TransferError::Archive(_)) if error.kind() == io::ErrorKind::BrokenPipe => {
                Err(said)
            }
            _ => Err(self.lost(&error)),
        }
    }
}

impl Drop for Archive<'_> {
    fn drop(&mut self) {
        let _ = self.0.stream.shutdown(Shutdown::Both);
    }
}

/// What the last backup had, by a digest that only this node can make. It saves reading the store,
/// and roostd could not read that anyway. Losing it costs a whole backup and nothing else.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    pub series: SeriesId,
    /// What the backup took besides earlier ones.
    pub bytes: u64,
    pub disks: BTreeMap<String, BTreeMap<u64, (Blake3, Sha256)>>,
}

impl Memory {
    pub fn new(series: SeriesId) -> Self {
        Self {
            series,
            bytes: 0,
            disks: BTreeMap::new(),
        }
    }
}

/// How a backup is to be read.
pub struct Reading<'a> {
    pub keeper: &'a Keeper,
    pub series: &'a SeriesDir,
    /// The firmware has no size in the VM's spec.
    pub disks: &'a [(String, Option<u64>)],
    pub recipient: &'a str,
    pub digest_key: [u8; 32],
    pub known: &'a Memory,
    /// How many bytes the backup may take.
    pub room: u64,
    pub leaving: Leaving<'a>,
}

/// What was read, and how it is found again.
pub struct Taken {
    pub lists: BTreeMap<String, PieceList>,
    pub memory: Memory,
}

fn unasked() -> TransferError {
    TransferError::Archive("roost-archive sent something that nobody asked for".into())
}

impl Reading<'_> {
    pub fn run(&self, stream: UnixStream) -> Result<Taken, TransferError> {
        let mut archive = Archive::new(stream, self.leaving)?;
        for (disk, (name, _)) in (0..).zip(self.disks) {
            let known = self.known.disks.get(name).into_iter().flatten();
            let there = known.filter(|(_, (_, piece))| self.keeper.has_piece(self.series, piece));
            let parts: Vec<_> = there.map(|(part, (digest, _))| (*part, *digest)).collect();
            for parts in parts.chunks(KNOWN_AT_ONCE) {
                let parts = parts.to_vec();
                archive.send(&ToArchive::Known { disk, parts }, &[])?;
            }
        }
        let read = ToArchive::Read {
            recipient: self.recipient.to_owned(),
            digest_key: self.digest_key,
        };
        archive.send(&read, &[])?;

        let mut taken = Taken {
            lists: BTreeMap::new(),
            memory: Memory::new(self.series.series),
        };
        let name = |disk: u32| {
            self.disks
                .get(disk as usize)
                .map(|(name, _)| name)
                .ok_or_else(unasked)
        };
        loop {
            let (message, body) = archive.receive()?;
            let (disk, part, found) = match message {
                FromArchive::Disk { disk, size } => {
                    let (name, expected) = self.disks.get(disk as usize).ok_or_else(unasked)?;
                    if let Some(expected) = *expected
                        && size != expected
                    {
                        if roost_backup_core::EfiStore::from_disk(name).is_some() {
                            return Err(TransferError::Archive(format!(
                                "the EFI variable store has {size} bytes, expected {expected} for the pinned firmware"
                            )));
                        }
                        return Err(TransferError::Archive(format!(
                            "disk {name} has {size} bytes, expected {expected}; after growing it, start the VM once with the disk writable to apply the change"
                        )));
                    }
                    if (expected.is_none() && size > 64 << 20) || taken.lists.contains_key(name) {
                        return Err(unasked());
                    }
                    taken.lists.insert(name.clone(), PieceList::new(size));
                    continue;
                }
                FromArchive::Same { disk, part } => {
                    let known = self.known.disks.get(name(disk)?);
                    let known = known.and_then(|known| known.get(&part));
                    (disk, part, *known.ok_or_else(unasked)?)
                }
                FromArchive::Piece { disk, part, digest } => {
                    if body.is_empty() {
                        return Err(unasked());
                    }
                    let bytes = taken.memory.bytes + body.len() as u64;
                    if bytes > self.room {
                        return Err(TransferError::Full);
                    }
                    taken.memory.bytes = bytes;
                    let piece = self.keeper.put_piece(self.series, &body)?;
                    (disk, part, (digest, piece))
                }
                FromArchive::End => break,
                FromArchive::Failed(reason) => return Err(TransferError::Archive(reason)),
            };
            let name = name(disk)?;
            let list = taken.lists.get_mut(name).ok_or_else(unasked)?;
            if part >= list.parts() {
                return Err(unasked());
            }
            list.pieces.insert(part, found.1);
            let memory = &mut taken.memory.disks;
            memory.entry(name.clone()).or_default().insert(part, found);
        }
        if taken.lists.len() == self.disks.len() {
            Ok(taken)
        } else {
            Err(unasked())
        }
    }
}

/// How the disks get their content back.
pub struct Filling<'a> {
    pub keeper: &'a Keeper,
    pub copies: &'a [Arc<Keeper>],
    pub series: &'a SeriesDir,
    /// In the order in which roost-archive has the disks, and whether each has to have just this size.
    pub disks: Vec<(PieceList, bool)>,
    pub door: Secret,
    /// The key of the pieces, which `door` opens.
    pub key: Vec<u8>,
    pub leaving: Leaving<'a>,
}

impl Filling<'_> {
    pub fn run(self, stream: UnixStream) -> Result<(), TransferError> {
        let mut archive = Archive::new(stream, self.leaving)?;
        let contents = self.disks.iter().map(|(list, same_size)| Content {
            size: list.size,
            chunk: list.chunk,
            same_size: *same_size,
        });
        let write = ToArchive::Write {
            door: self.door,
            series: self.key,
            disks: contents.collect(),
        };
        archive.send(&write, &[])?;
        for (disk, (list, _)) in (0..).zip(&self.disks) {
            for (&part, piece) in &list.pieces {
                // A piece can be present but damaged. The signed list fixes its digest in every copy.
                let content = self.keeper.piece(self.series, piece).or_else(|error| {
                    self.copies
                        .iter()
                        .find_map(|other| other.piece(self.series, piece).ok())
                        .ok_or(error)
                })?;
                archive.send(&ToArchive::Piece { disk, part }, &content)?;
            }
        }
        archive.send(&ToArchive::End, &[])?;
        match archive.receive()?.0 {
            FromArchive::End => Ok(()),
            _ => Err(unasked()),
        }
    }
}
