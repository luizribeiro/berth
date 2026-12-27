use std::{
    collections::BTreeSet,
    fs::{self, File, Permissions},
    io::ErrorKind,
    os::{
        fd::IntoRawFd,
        unix::{
            fs::{FileTypeExt, MetadataExt, PermissionsExt},
            net::UnixListener,
        },
    },
    path::{Path, PathBuf},
};

use anyhow::{Context, ensure};
use berth_archive::{DiskFiles, Site, Work, serve};
use berth_hostfx::{Bundle, Paths, ProcessEnv, hold_down, prepare_runtime, read_archive, vm_uid};
use berth_privd_proto::{ArchiveKind, HostMode, VolumeFormat};
use berth_types::VmId;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{Mode, OFlags},
    process::{Resource, Rlimit, geteuid, getrlimit, setrlimit, umask},
};

// An archive can contain both recovery keys and plaintext disk blocks.
pub(super) fn forbid_core() -> anyhow::Result<()> {
    let zero = Rlimit {
        current: Some(0),
        maximum: Some(0),
    };
    setrlimit(Resource::Core, zero).context("disabling archive core dumps")?;
    ensure!(
        getrlimit(Resource::Core) == zero,
        "archive core dump limit was not applied"
    );
    Ok(())
}

fn owned(path: &Path, access: OFlags) -> anyhow::Result<File> {
    let flags = access | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let file = File::from(
        rustix::fs::open(path, flags, Mode::empty())
            .with_context(|| format!("opening {}", path.display()))?,
    );
    let info = file.metadata()?;
    let expected = if access.contains(OFlags::DIRECTORY) {
        info.is_dir()
    } else {
        info.is_file() && info.nlink() == 1
    };
    ensure!(
        expected && info.uid() == geteuid().as_raw() && info.mode() & 0o022 == 0,
        "expected an owned directory or single-link regular file at {}",
        path.display()
    );
    Ok(file)
}

fn directory(path: &Path) -> anyhow::Result<File> {
    owned(path, OFlags::RDONLY | OFlags::DIRECTORY)
}

fn open_disks(paths: &Paths, vm: &VmId, work: Work) -> anyhow::Result<Vec<File>> {
    let (kind, access) = match work {
        Work::Read => (ArchiveKind::Read, OFlags::RDONLY),
        Work::Write => (ArchiveKind::Write, OFlags::RDWR),
    };
    let archive = read_archive(paths, vm, kind)?;
    let source = PathBuf::from(std::env::var_os("BERTH_BUNDLE").context("missing BERTH_BUNDLE")?);
    ensure!(
        source.is_absolute() && Bundle::load(&source)?.id() == archive.bundle.id(),
        "archive job was prepared for another runtime"
    );
    ensure!(!archive.disks.is_empty(), "archive has no volumes");
    let mut seen = BTreeSet::new();
    let mut disks = Vec::new();
    for disk in archive.disks {
        ensure!(
            disk.format == VolumeFormat::Raw && disk.base.is_none(),
            "Darwin archives support only raw volumes"
        );
        directory(disk.path.parent().context("missing volume directory")?)?;
        owned(&disk.path.with_extension("toml"), OFlags::RDONLY)?;
        let file = owned(&disk.path, access)?;
        let info = file.metadata()?;
        ensure!(
            seen.insert((info.dev(), info.ino())),
            "duplicate volume in archive"
        );
        disks.push(file);
    }
    Ok(disks)
}

struct Socket(PathBuf);

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = remove_socket(&self.0);
    }
}

fn remove_socket(path: &Path) -> anyhow::Result<()> {
    match path.symlink_metadata() {
        Ok(info) => {
            ensure!(
                info.file_type().is_socket()
                    && info.uid() == geteuid().as_raw()
                    && info.nlink() == 1,
                "unexpected file at {}",
                path.display()
            );
            fs::remove_file(path)?;
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

pub(super) fn run(work: Work, vm: VmId) -> anyhow::Result<()> {
    let paths = Paths::from_env(&ProcessEnv)?;
    ensure!(
        paths.mode() == HostMode::User,
        "Darwin archives require a user instance"
    );
    umask(Mode::from_raw_mode(0o077));
    directory(paths.state())?;
    directory(paths.runtime())?;
    directory(&paths.vms())?;
    let state = paths.vm_state(&vm);
    // berthd holds the start lock until the socket is ready. Both Darwin runners
    // hold the directory lock throughout the run, even across job replacement.
    let owner = directory(&state)?;
    owner
        .try_lock()
        .context("a runner or archive already owns this VM")?;
    owned(&paths.uid_file(&vm), OFlags::RDONLY)?;
    ensure!(
        vm_uid(&paths, &vm)? == Some(geteuid().as_raw()),
        "VM belongs to another account"
    );
    owned(&paths.archive_file(&vm), OFlags::RDONLY)?;
    let _hold = hold_down(&paths, &vm)?;
    // A VZ helper can outlive its runner briefly while stopping.
    let machine = state.join("vz-machine-id");
    let _identity = match machine.symlink_metadata() {
        Ok(_) => {
            let file = owned(&machine, OFlags::RDONLY)?;
            file.try_lock().context("VZ still owns this VM")?;
            Some(file)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let disks = open_disks(&paths, &vm, work)?;
    prepare_runtime(&paths, &vm)?;
    let path = paths.archive_socket(&vm);
    remove_socket(&path)?;
    let listener =
        UnixListener::bind(&path).with_context(|| format!("binding {}", path.display()))?;
    let socket = Socket(path);
    fs::set_permissions(&socket.0, Permissions::from_mode(0o600))?;
    let timeout = Timespec::try_from(super::PATIENCE)?;
    let mut waiting = [PollFd::new(&listener, PollFlags::IN)];
    ensure!(poll(&mut waiting, Some(&timeout))? > 0, "nobody connected");
    let (stream, _) = listener.accept()?;
    drop(listener);
    drop(socket);
    let site = Site {
        directory: paths.vm_private(&vm),
        qemu: "/nonexistent".into(),
        disks: disks
            .into_iter()
            .map(|disk| DiskFiles::Raw(disk.into_raw_fd()))
            .collect(),
    };
    serve(work, &site, &stream)
}
