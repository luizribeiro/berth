//! Reads the disks of a VM for a backup and writes them back, and encrypts what berthd must not be
//! able to read again. A library too, so tests of berthd can play the program without a host.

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
use berth_backup_core::wire::{self, FromArchive, ToArchive};

pub use disk::{DiskFiles, Format};
pub use keys::KeyTask;

/// What to do with the disks.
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
    serve_with_firmware(work, site, stream, cfg!(target_os = "macos"))
}

fn serve_with_firmware(
    work: Work,
    site: &Site,
    stream: &UnixStream,
    exact_efi: bool,
) -> anyhow::Result<()> {
    let done = match work {
        Work::Read => read::run(site, stream),
        Work::Write => write::run(site, stream, exact_efi),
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
    wire::send(&mut &*stream, &FromArchive::End, &[]).context("telling berthd that this is done")
}

fn next(stream: &UnixStream) -> anyhow::Result<(ToArchive, Vec<u8>)> {
    wire::receive(&mut &*stream).context("listening to berthd")
}

/// How many threads encrypt. More would take the machine from the VMs that run.
fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, |cpus| (cpus.get() / 2).clamp(1, 4))
}
