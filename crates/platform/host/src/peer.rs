use std::{io, path::Path};

use roost_hostfx::{Paths, vm_uid};
use roost_types::VmId;
use tokio::net::UnixStream;

/// Another account may be able to bind a socket where the expected one is missing.
pub async fn connect(path: &Path, uid: u32) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(path).await?;
    let actual = stream.peer_cred()?.uid();
    if actual == uid {
        return Ok(stream);
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{} is served by uid {actual}, not {uid}", path.display()),
    ))
}

pub async fn connect_ctl(paths: &Paths, vm: &VmId) -> io::Result<UnixStream> {
    connect_vm(paths, vm, &paths.control_socket(vm)).await
}

pub async fn connect_archive(paths: &Paths, vm: &VmId) -> io::Result<UnixStream> {
    connect_vm(paths, vm, &paths.archive_socket(vm)).await
}

async fn connect_vm(paths: &Paths, vm: &VmId, socket: &Path) -> io::Result<UnixStream> {
    let uid = vm_uid(paths, vm)
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no VM {vm}")))?;
    connect(socket, uid).await
}
