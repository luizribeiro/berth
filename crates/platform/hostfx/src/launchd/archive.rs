use std::{
    fs::{self, Metadata},
    io::ErrorKind,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::Path,
    thread,
    time::{Duration, Instant},
};

use berth_privd_proto::{ActiveState, ArchiveKind, VolumeFormat};
use berth_types::VmId;
use rustix::{
    fs::{Access, access},
    process::geteuid,
};

use super::{Job, Launchd, call, check, helper_alive, locked};
use crate::{HostError, error::Context, prepare_runtime, read_archive};

impl Launchd {
    pub(super) fn archive_owns(&self, vm: VmId) -> Result<bool, HostError> {
        // An archive holds the same disk locks as a VMM. An unaccounted owner
        // must still block a move if launchd has already lost its job.
        for kind in [ArchiveKind::Read, ArchiveKind::Write] {
            if Self::query(&self.target(Job::Archive(vm, kind)))? == Some(ActiveState::Active)
                && locked(&self.paths.archive_file(&vm), false)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn archive(&self, vm: VmId, kind: ArchiveKind) -> Result<(), HostError> {
        let task = Job::Archive(vm, kind);
        let archive = read_archive(&self.paths, &vm, kind)?;
        if archive.disks.is_empty()
            || archive
                .disks
                .iter()
                .any(|disk| disk.format != VolumeFormat::Raw)
        {
            return Err(HostError::Invalid("Darwin archives need raw disks".into()));
        }
        let binary = archive
            .bundle
            .vz()?
            .vmm_proxy
            .with_file_name("berth-archive");
        if !binary.is_absolute() || !binary.is_file() {
            return Err(HostError::Missing(format!(
                "archive worker {}",
                binary.display()
            )));
        }
        access(&binary, Access::EXEC_OK).context("checking", binary.display())?;
        let mode = match kind {
            ArchiveKind::Read => "darwin-read",
            ArchiveKind::Write => "darwin-write",
        };
        let (file, plist) = self.plist(Some(task), &binary, Some(archive.bundle.source()), mode)?;
        prepare_runtime(&self.paths, &vm)?;
        let socket = self.paths.archive_socket(&vm);
        if self.status(task)?.is_some() {
            // A daemon restart can leave a worker waiting for its first connection.
            check(call(&["bootout", &self.target(task)])?)?;
            let until = Instant::now() + Duration::from_secs(10);
            while self.status(task)?.is_some() || helper_alive(&self.paths.vm_state(&vm))? {
                if Instant::now() >= until {
                    return Err(HostError::Busy(format!("archive worker for VM {vm}")));
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
        // A dead worker's socket must never count as readiness for a new job.
        if private_socket(&socket)?.is_some() {
            fs::remove_file(&socket).context("removing", socket.display())?;
        }
        self.bootstrap(&file, &plist)?;
        if let Err(error) = self.wait_for_socket(task, &socket) {
            let target = self.target(task);
            let result = call(&["bootout", &target])?;
            if !result.status.success() && Self::query(&target)?.is_some() {
                check(result)?;
            }
            return Err(error);
        }
        Ok(())
    }

    fn wait_for_socket(&self, task: Job, path: &Path) -> Result<(), HostError> {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let status = self.status(task)?;
            if status == Some(ActiveState::Active)
                && private_socket(path)?.is_some_and(|socket| socket.mode() & 0o777 == 0o600)
            {
                return Ok(());
            }
            if status.is_none_or(ActiveState::is_down) || Instant::now() >= until {
                let log = self
                    .paths
                    .vm_state(&task.vm())
                    .join(format!("{}.log", task.file()));
                return Err(HostError::Program {
                    program: "berth-archive".into(),
                    detail: format!(
                        "no ready socket for {}, see {}",
                        self.label(task),
                        log.display()
                    ),
                });
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
}

fn private_socket(path: &Path) -> Result<Option<Metadata>, HostError> {
    let meta = match path.symlink_metadata() {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        found => found.context("checking", path.display())?,
    };
    if !meta.file_type().is_socket()
        || meta.uid() != geteuid().as_raw()
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
    {
        return Err(HostError::Invalid(format!(
            "expected a private archive socket at {}",
            path.display()
        )));
    }
    Ok(Some(meta))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::{
        fs::{PermissionsExt, symlink},
        net::UnixListener,
    };

    #[test]
    fn a_stale_archive_socket_must_be_owned_private_and_unlinked_elsewhere() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let path = root.path().join("archive.sock");
        assert!(private_socket(&path).unwrap().is_none());
        let link = root.path().join("link");
        fs::write(&link, "keep").unwrap();
        assert!(private_socket(&link).is_err());
        symlink(&link, &path).unwrap();
        assert!(private_socket(&path).is_err());
        fs::remove_file(&path).unwrap();
        let _listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();
        assert!(private_socket(&path).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(private_socket(&path).unwrap().is_some());
        assert_eq!(fs::read_to_string(&link).unwrap(), "keep");
    }
}
