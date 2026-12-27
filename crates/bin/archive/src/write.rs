use std::{
    fs::File,
    os::unix::{fs::FileExt, net::UnixStream},
    sync::{Mutex, PoisonError, mpsc},
};

use anyhow::{Context, bail, ensure};
use berth_age::Key;
use berth_backup_core::wire::{Content, ToArchive};

use crate::{
    Site,
    disk::{DiskFiles, take},
    moving, next, threads,
};

struct Target {
    file: File,
    length: u64,
    /// How much of it the backup has.
    size: u64,
    chunk: u32,
}

struct Piece {
    disk: usize,
    part: u64,
    sealed: Vec<u8>,
}

pub fn run(site: &Site, stream: &UnixStream, exact_efi: bool) -> anyhow::Result<()> {
    let (command, _) = next(stream)?;
    if matches!(command, ToArchive::Import) {
        return moving::import(site, stream);
    }
    let ToArchive::Write {
        door,
        series,
        disks,
    } = command
    else {
        bail!("berthd did not say what to write");
    };
    let series = Key::parse(&door.0)?.open(&series);
    let series = series.context("opening the key of the backup")?;
    let key = Key::parse(std::str::from_utf8(&series).context("the key of the backup")?)?;
    ensure!(disks.len() == site.disks.len(), "every disk needs a size");
    let targets = site.disks.iter().zip(disks).map(|(disk, content)| {
        let DiskFiles::Raw(file) = disk else {
            bail!("only a raw disk can be written");
        };
        let file = take(*file);
        let length = file.metadata()?.len();
        let Content { size, chunk, .. } = content;
        if content.same_size && size != length {
            ensure!(
                !exact_efi,
                "backup EFI format does not match the destination firmware"
            );
            return Ok(None);
        }
        ensure!(
            size <= length,
            "the disk is larger than the one it should be on"
        );
        Ok(Some(Target {
            file,
            length,
            size,
            chunk,
        }))
    });
    let targets = targets.collect::<anyhow::Result<Vec<_>>>()?;
    // A retry can leave old data where sparse pieces will not write anything.
    for target in targets.iter().flatten() {
        target.file.set_len(0)?;
        target.file.set_len(target.length)?;
    }

    let (sender, receiver) = mpsc::sync_channel::<Piece>(2 * threads());
    let receiver = Mutex::new(receiver);
    std::thread::scope(|scope| {
        let work = || {
            loop {
                let piece = receiver
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .recv();
                let Ok(piece) = piece else {
                    return Ok(());
                };
                write(&key, &targets, &piece).with_context(|| {
                    format!("writing piece {} of disk {}", piece.part, piece.disk)
                })?;
            }
        };
        let threads: Vec<_> = (0..threads()).map(|_| scope.spawn(work)).collect();
        let received = receive(stream, &sender);
        drop(sender);
        let mut results = threads.into_iter().map(|thread| match thread.join() {
            Ok(result) => result,
            Err(_) => bail!("a thread broke down"),
        });
        // Why a piece was not written says more than that nobody takes any more.
        results.try_for_each(|result| result).and(received)
    })?;
    for target in targets.iter().flatten() {
        target.file.sync_all().context("writing the disk")?;
    }
    Ok(())
}

fn receive(stream: &UnixStream, sender: &mpsc::SyncSender<Piece>) -> anyhow::Result<()> {
    loop {
        match next(stream)? {
            (ToArchive::Piece { disk, part }, sealed) => {
                let disk = disk as usize;
                let piece = Piece { disk, part, sealed };
                if sender.send(piece).is_err() {
                    bail!("no thread is left");
                }
            }
            (ToArchive::End, _) => return Ok(()),
            _ => bail!("berthd sent something else than a piece"),
        }
    }
}

fn write(key: &Key, targets: &[Option<Target>], piece: &Piece) -> anyhow::Result<()> {
    let Some(target) = targets.get(piece.disk).context("there is no such disk")? else {
        return Ok(());
    };
    let chunk = u64::from(target.chunk);
    let offset = piece
        .part
        .checked_mul(chunk)
        .filter(|offset| *offset < target.size);
    let offset = offset.context("the disk ends before this piece")?;
    let length = usize::try_from(chunk.min(target.size - offset))?;
    let packed = key.open(&piece.sealed)?;
    let content = zstd::bulk::decompress(&packed, length).context("the piece is damaged")?;
    ensure!(content.len() == length, "the piece has another size");
    target
        .file
        .write_all_at(&content, offset)
        .context("writing the disk")
}
