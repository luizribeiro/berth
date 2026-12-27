use std::{
    fs::{File, TryLockError},
    io::ErrorKind,
    os::unix::fs::MetadataExt,
    path::Path,
};

use roost_privd_proto::{BundleProgram, HostMode, RenderedLaunch};
use roost_types::VmId;
use rustix::{
    fs::{Mode, OFlags, open},
    process::geteuid,
};

use crate::{
    HostError, Paths, check_not_held_down, current_launch, error::Context, hold_down,
    lock_for_start, prepare_runtime, vm_uid,
};

fn owned(path: &Path, access: OFlags) -> Result<File, HostError> {
    let flags = access | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let file = File::from(open(path, flags, Mode::empty()).context("opening", path.display())?);
    let info = file.metadata().context("reading", path.display())?;
    let expected = if access.contains(OFlags::DIRECTORY) {
        info.is_dir()
    } else {
        info.is_file() && info.nlink() == 1
    };
    if !expected || info.uid() != geteuid().as_raw() || info.mode() & 0o022 != 0 {
        return Err(HostError::Invalid(format!(
            "expected an owned directory or single-link regular file without group or other write access at {}",
            path.display()
        )));
    }
    Ok(file)
}

pub fn owned_directory(path: &Path) -> Result<File, HostError> {
    owned(path, OFlags::RDONLY | OFlags::DIRECTORY)
}

pub fn owned_file(path: &Path, writable: bool) -> Result<File, HostError> {
    owned(
        path,
        if writable {
            OFlags::RDWR
        } else {
            OFlags::RDONLY
        },
    )
}

pub(crate) fn optional(file: Result<File, HostError>) -> Result<Option<File>, HostError> {
    match file {
        Err(HostError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => Ok(None),
        other => other.map(Some),
    }
}

fn exclusive(file: File, busy: &str) -> Result<File, HostError> {
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(HostError::Busy(busy.into())),
        Err(TryLockError::Error(error)) => Err(error).context("locking", "VM state"),
    }
}

pub(crate) fn locked(file: Result<File, HostError>) -> Result<bool, HostError> {
    let Some(file) = optional(file)? else {
        return Ok(false);
    };
    match exclusive(file, "VM state") {
        Ok(_) => Ok(false),
        Err(HostError::Busy(_)) => Ok(true),
        Err(error) => Err(error),
    }
}

pub(crate) fn helper_alive(state: &Path) -> Result<bool, HostError> {
    Ok(locked(owned_directory(state))? || locked(owned_file(&state.join("vz-machine-id"), false))?)
}

fn checked_state(paths: &Paths, vm: &VmId) -> Result<File, HostError> {
    if paths.mode() != HostMode::User {
        return Err(HostError::Invalid("macOS requires a user instance".into()));
    }
    owned_directory(paths.state())?;
    owned_directory(&paths.vms())?;
    let state = owned_directory(&paths.vm_state(vm))?;
    owned_file(&paths.uid_file(vm), false)?;
    if vm_uid(paths, vm)? != Some(geteuid().as_raw()) {
        return Err(HostError::Invalid("VM belongs to another account".into()));
    }
    Ok(state)
}

pub fn guard_start(paths: &Paths, vm: &VmId) -> Result<File, HostError> {
    checked_state(paths, vm)?;
    let lock = lock_for_start(paths, vm)?;
    check_not_held_down(paths, vm)?;
    Ok(lock)
}

pub struct VmLease {
    directory: File,
    _identity: Option<File>,
    _archive: Option<File>,
}

impl VmLease {
    fn acquire(paths: &Paths, vm: &VmId, worker: Option<BundleProgram>) -> Result<Self, HostError> {
        let directory = exclusive(
            checked_state(paths, vm)?,
            "a runner or archive already owns this VM",
        )?;
        // The daemon holds the start lock until the archive listener is ready.
        let archive = worker.is_none().then(|| hold_down(paths, vm)).transpose()?;
        // A VZ helper can outlive its proxy. Only Swift can hold this lock across VZ startup.
        let identity = optional(owned_file(&paths.vm_state(vm).join("vz-machine-id"), false))?
            .map(|file| exclusive(file, "VZ still owns this VM"))
            .transpose()?;
        Ok(Self {
            directory,
            _identity: identity.filter(|_| worker != Some(BundleProgram::Vz)),
            _archive: archive,
        })
    }

    pub fn archive(paths: &Paths, vm: &VmId) -> Result<Self, HostError> {
        owned_directory(paths.runtime())?;
        Self::acquire(paths, vm, None)
    }

    pub fn directory(&self) -> &File {
        &self.directory
    }
}

pub struct Startup {
    pub launch: RenderedLaunch,
    pub lock: File,
    pub lease: VmLease,
}

pub fn startup(paths: &Paths, vm: &VmId, program: BundleProgram) -> Result<Startup, HostError> {
    let lock = guard_start(paths, vm)?;
    let launch =
        current_launch(paths, vm)?.ok_or_else(|| HostError::Missing("no applied launch".into()))?;
    if launch.vm != *vm || launch.vmm.program != program {
        return Err(HostError::Invalid(
            "launch belongs to another VM or runner".into(),
        ));
    }
    crate::launchd::runner(&launch.backend, program)?;
    let lease = VmLease::acquire(paths, vm, Some(program))?;
    prepare_runtime(paths, vm)?;
    Ok(Startup {
        launch,
        lock,
        lease,
    })
}
