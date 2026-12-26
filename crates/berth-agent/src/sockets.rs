use std::{
    fs::{self, DirBuilder, Permissions},
    io,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{
            fs::{DirBuilderExt, PermissionsExt, chown},
            net::UnixListener as StdUnixListener,
        },
    },
    path::Path,
};

use anyhow::Context;
use berth_agent_proto::{AGENT_CONTROL_PORT, AGENT_STREAM_PORT, GUEST_API_SOCKET};
use nix::{
    sys::socket::{AddressFamily, Backlog, SockFlag, SockType, VsockAddr, bind, listen, socket},
    unistd::Group,
};
use tokio::net::UnixListener;

use crate::vsock::VsockListener;

/// `VMADDR_CID_ANY`
const ANY_CID: u32 = u32::MAX;

/// Who may talk to the host's API. The guest may run berth itself, whose daemon is in the group
/// `berth` and must not get the rights that the guest has at its host.
const GROUP: &str = "berth-guest";

pub struct Sockets {
    pub control: VsockListener,
    pub stream: VsockListener,
    pub guest_api: UnixListener,
}

impl Sockets {
    pub fn open() -> anyhow::Result<Self> {
        let vsock = |port| -> anyhow::Result<VsockListener> {
            let socket = listen_vsock(port).with_context(|| format!("vsock port {port}"))?;
            Ok(VsockListener::new(socket)?)
        };
        let guest_api = listen_guest_api(Path::new(GUEST_API_SOCKET)).context(GUEST_API_SOCKET)?;
        guest_api.set_nonblocking(true)?;
        Ok(Self {
            control: vsock(AGENT_CONTROL_PORT)?,
            stream: vsock(AGENT_STREAM_PORT)?,
            guest_api: UnixListener::from_std(guest_api)?,
        })
    }
}

fn listen_vsock(port: u32) -> io::Result<OwnedFd> {
    let socket = socket(
        AddressFamily::Vsock,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC,
        None,
    )?;
    bind(socket.as_raw_fd(), &VsockAddr::new(ANY_CID, port))?;
    listen(&socket, Backlog::MAXCONN)?;
    Ok(socket)
}

fn listen_guest_api(path: &Path) -> io::Result<StdUnixListener> {
    // Nobody else may connect before the owner and the mode are right, so the socket gets them in
    // a private directory.
    let private = path.with_extension("new");
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    match fs::remove_dir_all(&private) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    DirBuilder::new().mode(0o700).create(&private)?;
    let socket = private.join("sock");
    let listener = StdUnixListener::bind(&socket)?;
    let mode = if let Some(group) = Group::from_name(GROUP)? {
        chown(&socket, None, Some(group.gid.as_raw()))?;
        0o660
    } else {
        0o600
    };
    fs::set_permissions(&socket, Permissions::from_mode(mode))?;
    fs::rename(&socket, path)?;
    fs::remove_dir(&private)?;
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guest_api_socket_replaces_a_stale_one_and_is_private() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("berth-guest/api.sock");
        drop(listen_guest_api(&path).unwrap());
        // As if an earlier agent had been killed on the way.
        fs::create_dir(path.with_extension("new")).unwrap();
        fs::write(path.with_extension("new").join("sock"), "").unwrap();
        let _listener = listen_guest_api(&path).unwrap();
        let siblings = fs::read_dir(path.parent().unwrap()).unwrap();
        assert_eq!(siblings.count(), 1);
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        // Other users are kept out whether or not this machine has the group.
        assert_eq!(mode & 0o117, 0, "{mode:o}");
        std::os::unix::net::UnixStream::connect(&path).unwrap();
    }
}
