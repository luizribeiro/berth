use std::{
    collections::HashMap,
    os::unix::net::UnixStream,
    sync::{Mutex, MutexGuard, PoisonError},
};

use anyhow::{Context, bail, ensure};
use roost_age::Recipients;
use roost_backup_core::{
    piece_size,
    wire::{self, FromArchive, ToArchive},
};
use roost_types::Blake3;

use crate::{
    Site,
    disk::{Content, Disk, DiskFiles, RawDisk, take},
    moving, next,
    qemu::Qemu,
    threads,
};

/// The fast level that is good enough. The next ones take three times as long for a few percent.
const COMPRESSION: i32 = 3;

struct Job {
    recipient: Recipients,
    digest_key: [u8; 32],
    /// For each disk, what the last backup had.
    known: Vec<HashMap<u64, Blake3>>,
}

impl Job {
    fn receive(stream: &UnixStream, disks: usize) -> anyhow::Result<Option<Self>> {
        let mut known = vec![HashMap::new(); disks];
        loop {
            match next(stream)?.0 {
                ToArchive::Export => return Ok(None),
                ToArchive::Known { disk, parts } => {
                    let known = known.get_mut(disk as usize);
                    known.context("there is no such disk")?.extend(parts);
                }
                ToArchive::Read {
                    recipient,
                    digest_key,
                } => {
                    return Ok(Some(Self {
                        recipient: Recipients::parse([recipient.as_str()])?,
                        digest_key,
                        known,
                    }));
                }
                _ => bail!("roostd did not say what to read"),
            }
        }
    }
}

pub fn run(site: &Site, stream: &UnixStream) -> anyhow::Result<()> {
    let job = Job::receive(stream, site.disks.len())?;
    let overlays = site
        .disks
        .iter()
        .any(|disk| !matches!(disk, DiskFiles::Raw(_)));
    let qemu = overlays.then(|| Qemu::start(site)).transpose()?;
    for (number, files) in site.disks.iter().enumerate() {
        let disk: Box<dyn Disk> = match (files, &qemu) {
            (DiskFiles::Raw(file), _) => Box::new(RawDisk::new(take(*file))?),
            (DiskFiles::Overlay { .. }, Some(qemu)) => Box::new(qemu.disk(number)?),
            (DiskFiles::Overlay { .. }, None) => bail!("nothing here reads such a disk"),
        };
        let number = u32::try_from(number)?;
        let result = match &job {
            Some(job) => Reader {
                job,
                known: &job.known[number as usize],
                stream: Mutex::new(stream),
                number,
            }
            .read(&*disk),
            None => moving::export(&*disk, number, stream),
        };
        result.with_context(|| format!("reading disk {number}"))?;
    }
    Ok(())
}

struct Reader<'a> {
    job: &'a Job,
    known: &'a HashMap<u64, Blake3>,
    stream: Mutex<&'a UnixStream>,
    number: u32,
}

/// Finds the parts that are worth reading, for all threads.
struct Scan {
    content: Box<dyn Content>,
    chunk: u64,
    next: u64,
}

impl Scan {
    fn next(&mut self) -> anyhow::Result<Option<u64>> {
        let from = self.next * self.chunk;
        let data = self.content.next_data(from).context("looking for data")?;
        let part = data.map(|data| data / self.chunk);
        self.next = part.map_or(self.next, |part| part + 1);
        Ok(part)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Reader<'_> {
    fn send(&self, message: &FromArchive, body: &[u8]) -> anyhow::Result<()> {
        // Held until the whole message is out: the other threads send as well.
        let mut stream = lock(&self.stream);
        wire::send(&mut *stream, message, body).context("sending to roostd")
    }

    fn read(&self, disk: &dyn Disk) -> anyhow::Result<()> {
        let size = disk.size();
        self.send(
            &FromArchive::Disk {
                disk: self.number,
                size,
            },
            &[],
        )?;
        if size == 0 {
            return Ok(());
        }
        let scan = Mutex::new(Scan {
            content: disk.open()?,
            chunk: u64::from(piece_size(size)),
            next: 0,
        });
        std::thread::scope(|scope| {
            let work = || self.work(disk, &scan);
            let threads: Vec<_> = (0..threads()).map(|_| scope.spawn(work)).collect();
            threads
                .into_iter()
                .try_for_each(|thread| match thread.join() {
                    Ok(result) => result,
                    Err(_) => bail!("a thread broke down"),
                })
        })
    }

    fn work(&self, disk: &dyn Disk, scan: &Mutex<Scan>) -> anyhow::Result<()> {
        let (size, chunk) = (disk.size(), u64::from(piece_size(disk.size())));
        let mut content = disk.open()?;
        let mut buffer = vec![0; usize::try_from(chunk)?];
        let mut packer = zstd::bulk::Compressor::new(COMPRESSION)?;
        loop {
            let Some(part) = lock(scan).next()? else {
                return Ok(());
            };
            let offset = part * chunk;
            ensure!(offset < size, "the disk ends before its data");
            let length = usize::try_from(chunk.min(size - offset))?;
            let buffer = &mut buffer[..length];
            content
                .read_at(buffer, offset)
                .with_context(|| format!("reading {length} bytes at {offset}"))?;
            if is_zero(buffer) {
                continue;
            }
            let digest = Blake3::keyed(&self.job.digest_key, buffer);
            let disk = self.number;
            if self.known.get(&part) == Some(&digest) {
                self.send(&FromArchive::Same { disk, part }, &[])?;
                continue;
            }
            let packed = packer.compress(buffer)?;
            let sealed = self.job.recipient.seal(&packed)?;
            self.send(&FromArchive::Piece { disk, part, digest }, &sealed)?;
        }
    }
}

pub(crate) fn is_zero(bytes: &[u8]) -> bool {
    const PAGE: usize = 4096;
    let (pages, rest) = bytes.as_chunks::<PAGE>();
    pages.iter().all(|page| *page == [0; PAGE]) && rest.iter().all(|byte| *byte == 0)
}
