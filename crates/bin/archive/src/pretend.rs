//! berth-archive on a host whose VMs are pretended.

use std::{
    fs::File,
    io,
    os::{fd::IntoRawFd, unix::net::UnixStream},
};

use berth_host::{Archiver, Zeroizing};
use berth_hostfx::{ArchiveDisk, Paths, read_archive};
use berth_privd_proto::{ArchiveKind, VolumeFormat};
use berth_types::VmId;

use crate::{DiskFiles, KeyTask, Site, Work, serve_with_firmware};

/// Without QEMU it cannot read what a guest wrote onto an image, so such a disk has the content of
/// the image.
pub struct Pretend;

fn open(disk: &ArchiveDisk, work: Work) -> io::Result<File> {
    let (VolumeFormat::Overlay { size, .. }, Some((base, _))) = (disk.format, &disk.base) else {
        let is_written = work == Work::Write;
        return File::options()
            .read(true)
            .write(is_written)
            .open(&disk.path);
    };
    let mut whole = tempfile::tempfile()?;
    io::copy(&mut File::open(base)?, &mut whole)?;
    whole.set_len(size.0 << 30)?;
    Ok(whole)
}

impl Archiver for Pretend {
    fn serve(&self, paths: &Paths, vm: VmId, kind: ArchiveKind, stream: UnixStream) {
        let work = match kind {
            ArchiveKind::Read => Work::Read,
            ArchiveKind::Write => Work::Write,
        };
        let disks = read_archive(paths, &vm, kind).map(|archive| {
            let disks = archive.disks.iter().map(|disk| open(disk, work));
            disks.collect::<io::Result<Vec<_>>>()
        });
        match disks {
            Ok(Ok(disks)) => {
                let disks = disks
                    .into_iter()
                    .map(|disk| DiskFiles::Raw(disk.into_raw_fd()));
                let site = Site {
                    directory: paths.vm_private(&vm),
                    qemu: "/nonexistent".into(),
                    disks: disks.collect(),
                };
                // The other end hears about it too.
                let _ = serve_with_firmware(work, &site, &stream, false);
            }
            // Hangs up, as the real one does if the launcher refuses.
            Ok(Err(error)) => eprintln!("cannot open a disk: {error}"),
            Err(error) => eprintln!("cannot find a disk: {error}"),
        }
    }

    fn encrypt(&self, args: &[&str], mut input: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
        let task = KeyTask::parse(args).ok_or(io::ErrorKind::InvalidInput)?;
        task.run(&mut input).map_err(io::Error::other)
    }
}
