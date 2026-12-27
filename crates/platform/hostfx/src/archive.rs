//! Which disks the program gets that reads them for a backup, or writes them from one. As with a
//! launch file, only what root has written counts.

use std::{
    fs::{File, TryLockError},
    io::ErrorKind,
    path::PathBuf,
};

use roost_privd_proto::{ArchiveJob, ArchiveKind, VolumeFormat};
use roost_types::{ImageFormat, RuntimeId, VmId, VolumeId};
use serde::{Deserialize, Serialize};

use crate::{
    Bundle, HostError, Paths, Purpose, error::Context, files, find_image, find_volume,
    runtimes::pinned,
};

/// It comes and goes with the package, and is written anew each time.
#[derive(Serialize, Deserialize)]
struct Stored {
    runtime: RuntimeId,
    job: ArchiveJob,
}

/// What [`read_archive`] found.
pub struct Archive {
    pub kind: ArchiveKind,
    pub disks: Vec<ArchiveDisk>,
    pub bundle: Bundle,
}

pub struct ArchiveDisk {
    pub path: PathBuf,
    pub format: VolumeFormat,
    /// The image that an overlay lies on, and that has the rest of its content.
    pub base: Option<(PathBuf, ImageFormat)>,
}

fn invalid(message: String) -> HostError {
    HostError::Invalid(message)
}

fn disk(
    paths: &Paths,
    vm: &VmId,
    id: &VolumeId,
    kind: ArchiveKind,
) -> Result<ArchiveDisk, HostError> {
    let Some((path, Some(record))) = find_volume(paths, id)? else {
        return Err(HostError::Missing(format!("no volume {id}")));
    };
    if record.vm != Some(*vm) {
        return Err(invalid(format!("volume {id} does not belong to VM {vm}")));
    }
    if record.purpose == Purpose::Seed {
        return Err(invalid(format!("volume {id} is no disk")));
    }
    let base = match (record.format, kind) {
        (VolumeFormat::Raw, _) => None,
        (VolumeFormat::Overlay { .. }, ArchiveKind::Write) => {
            return Err(invalid(format!("volume {id} is not raw")));
        }
        (VolumeFormat::Overlay { base, .. }, ArchiveKind::Read) => {
            let (path, record) = find_image(paths, &base)?
                .ok_or_else(|| HostError::Missing(format!("no image {base}")))?;
            Some((path, record.format))
        }
    };
    Ok(ArchiveDisk {
        path,
        format: record.format,
        base,
    })
}

fn disks(paths: &Paths, vm: &VmId, job: &ArchiveJob) -> Result<Vec<ArchiveDisk>, HostError> {
    let disks = job.volumes.iter().map(|id| disk(paths, vm, id, job.kind));
    disks.collect()
}

pub(crate) fn write(
    paths: &Paths,
    vm: &VmId,
    runtime: RuntimeId,
    job: &ArchiveJob,
) -> Result<(), HostError> {
    disks(paths, vm, job)?;
    let job = job.clone();
    let bytes = postcard::to_stdvec(&Stored { runtime, job })
        .map_err(|error| invalid(error.to_string()))?;
    files::write_atomic(&paths.archive_file(vm), &bytes, 0o644)
}

/// Keeps the VM down for as long as somebody has the file open.
pub fn hold_down(paths: &Paths, vm: &VmId) -> Result<File, HostError> {
    let path = paths.archive_file(vm);
    #[cfg(target_os = "macos")]
    let file = crate::darwin::owned_file(&path, false)?;
    #[cfg(not(target_os = "macos"))]
    let file = File::open(&path).context("opening", path.display())?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(HostError::Busy(format!("the disks of VM {vm}"))),
        Err(TryLockError::Error(error)) => Err(error).context("locking", path.display()),
    }
}

/// For the launcher, when the VM starts. Somebody can start its unit by hand.
pub fn check_not_held_down(paths: &Paths, vm: &VmId) -> Result<(), HostError> {
    match hold_down(paths, vm) {
        Err(HostError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => Ok(()),
        held => held.map(drop),
    }
}

/// For the launcher. The records of the volumes may have changed since the job was written.
pub fn read_archive(paths: &Paths, vm: &VmId, kind: ArchiveKind) -> Result<Archive, HostError> {
    let path = paths.archive_file(vm);
    let bytes =
        files::read(&path)?.ok_or_else(|| HostError::Missing(path.display().to_string()))?;
    let Stored { runtime, job } = postcard::from_bytes(&bytes)
        .map_err(|_| invalid(format!("{} is damaged", path.display())))?;
    if job.kind != kind {
        return Err(invalid(format!("{} is for something else", path.display())));
    }
    Ok(Archive {
        kind,
        disks: disks(paths, vm, &job)?,
        bundle: pinned(paths, &runtime)?,
    })
}
