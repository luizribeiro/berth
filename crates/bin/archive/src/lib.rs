//! Reads the disks of a VM for a backup and writes them back, and encrypts what roostd must not be
//! able to read again. A library too, so tests of roostd can play the program without a host.

mod disk;
mod keys;
mod moving;
mod nbd;
#[cfg(feature = "testing")]
pub mod pretend;
mod qemu;
mod read;
#[cfg(test)]
mod round_trip;
mod write;

use std::{
    os::{fd::RawFd, unix::net::UnixStream},
    path::PathBuf,
};

use anyhow::Context;
use roost_backup_core::wire::{self, FromArchive, ToArchive};

pub use disk::{DiskFiles, Format};
pub use keys::KeyTask;

/// Whether the disks of a VM go into a backup archive or come out of one.
#[doc(alias = "backup.archive")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Work {
    Read,
    Write,
}

/// Where the disks are.
#[derive(Debug, PartialEq, Eq)]
pub struct Site {
    /// For sockets that nobody else may use.
    pub directory: PathBuf,
    pub qemu: PathBuf,
    /// Descriptors that are taken over, each once.
    pub disks: Vec<DiskFiles<RawFd>>,
}

/// Works for whoever is at the other end, and tells how it went.
pub fn serve(work: Work, site: &Site, stream: &UnixStream) -> anyhow::Result<()> {
    let done = match work {
        Work::Read => read::run(site, stream),
        Work::Write => write::run(site, stream),
    };
    if let Err(error) = done {
        // Nobody may be there to hear it any more.
        let _ = wire::send(
            &mut &*stream,
            &FromArchive::Failed(format!("{error:#}")),
            &[],
        );
        return Err(error);
    }
    wire::send(&mut &*stream, &FromArchive::End, &[]).context("telling roostd that this is done")
}

fn next(stream: &UnixStream) -> anyhow::Result<(ToArchive, Vec<u8>)> {
    wire::receive(&mut &*stream).context("listening to roostd")
}

/// How many threads encrypt. More would take the machine from the VMs that run.
fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, |cpus| (cpus.get() / 2).clamp(1, 4))
}
