use std::{
    fs::File,
    os::{
        fd::{AsFd, OwnedFd},
        unix::{fs::PermissionsExt, net::UnixListener},
    },
    path::Path,
    process::{Command, Stdio},
};

use anyhow::Context;
use roost_hostfx::{ArchiveDisk, Paths, Programs, hold_down, prepare_runtime, read_archive};
use roost_privd_proto::{ArchiveKind, BundleProgram, VolumeFormat};
use roost_types::{ImageFormat, VmId};

use crate::{
    become_program, descriptors, files, privileges,
    qcow2::{self, Expected},
    refused,
    vmm::{own_files_only, remove_socket},
};

/// Never pinned with the runtime of the VM: it lives only as long as roostd talks to it.
const PROGRAM: &str = "roost-archive";
/// The directory lets in nobody but the VM and roostd.
const SOCKET_MODE: u32 = 0o660;

pub fn run(paths: &Paths, vm: &VmId, kind: ArchiveKind) -> anyhow::Result<()> {
    files::check_owner(&paths.uid_file(vm))?;
    files::check_owner(&paths.archive_file(vm))?;
    let archive = read_archive(paths, vm, kind)?;
    let qemu = archive.bundle.program(BundleProgram::Qemu);
    let qemu = qemu.ok_or_else(|| refused("this runtime has no QEMU"))?;
    prepare_runtime(paths, vm)?;
    let hold: OwnedFd = hold_down(paths, vm)?.into();

    let mut command = Command::new(Programs::beside_current()?.path(PROGRAM));
    command
        .env_clear()
        .envs(std::env::var_os("NOTIFY_SOCKET").map(|socket| ("NOTIFY_SOCKET", socket)))
        .stdin(Stdio::null())
        .arg(match kind {
            ArchiveKind::Read => "read",
            ArchiveKind::Write => "write",
        })
        .arg(paths.vm_private(vm))
        .arg(qemu);
    let mut opened = Vec::new();
    for disk in &archive.disks {
        let context = || format!("disk {}", disk.path.display());
        let (word, files) = open(disk, kind == ArchiveKind::Write).with_context(context)?;
        command.arg(word);
        opened.extend(files);
    }

    privileges::drop_to_vm(paths, vm)?;
    own_files_only();
    let socket = paths.archive_socket(vm);
    let listener = listen(&socket).with_context(|| format!("binding {}", socket.display()))?;
    let descriptors = [listener.into()].into_iter().chain(opened).chain([hold]);
    descriptors::place(descriptors.collect())?;
    become_program(command)
}

fn listen(socket: &Path) -> anyhow::Result<UnixListener> {
    remove_socket(socket)?;
    let listener = UnixListener::bind(socket)?;
    std::fs::set_permissions(socket, PermissionsExt::from_mode(SOCKET_MODE))?;
    Ok(listener)
}

/// What the program calls such a disk, and its files.
fn open(disk: &ArchiveDisk, writable: bool) -> anyhow::Result<(&'static str, Vec<OwnedFd>)> {
    let top = files::open(&disk.path, writable)?;
    let (VolumeFormat::Overlay { base: digest, size }, Some((path, format))) =
        (disk.format, &disk.base)
    else {
        return Ok(("raw", vec![top]));
    };
    check(&top, &Expected::Overlay { base: digest, size })?;
    let base = files::open(path, false)?;
    let word = match format {
        ImageFormat::Raw => "qcow2:raw",
        ImageFormat::Qcow2 => {
            check(&base, &Expected::Base)?;
            "qcow2:qcow2"
        }
    };
    Ok((word, vec![top, base]))
}

fn check(file: &OwnedFd, expected: &Expected) -> anyhow::Result<()> {
    qcow2::check(&File::from(file.as_fd().try_clone_to_owned()?), expected)
}
