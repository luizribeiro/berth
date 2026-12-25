use std::{
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
};

use anyhow::{Context, bail};
use berth_agent_proto::{AGENT_CONTROL_PORT, AGENT_STREAM_PORT};
use nix::sys::socket::{
    AddressFamily, Backlog, SockFlag, SockType, SockaddrStorage, VsockAddr, bind, getsockname,
    listen, socket,
};

use crate::vsock::VsockListener;

/// `VMADDR_CID_ANY`
const ANY_CID: u32 = u32::MAX;

pub struct Sockets {
    pub control: VsockListener,
    pub stream: VsockListener,
}

#[derive(Debug, PartialEq, Eq)]
enum Purpose {
    Control,
    Stream,
}

impl Purpose {
    fn of(address: &SockaddrStorage) -> Option<Self> {
        Self::of_port(address.as_vsock_addr()?.port())
    }

    fn of_port(port: u32) -> Option<Self> {
        match port {
            AGENT_CONTROL_PORT => Some(Self::Control),
            AGENT_STREAM_PORT => Some(Self::Stream),
            _ => None,
        }
    }
}

impl Sockets {
    /// The sockets that systemd holds for the agent, which then stay open while it restarts. The
    /// agent opens what it was not given.
    pub fn take() -> anyhow::Result<Self> {
        let (mut control, mut stream) = (None, None);
        for raw in sd_notify::listen_fds()? {
            let address: SockaddrStorage = getsockname(raw)?;
            let slot = match Purpose::of(&address) {
                Some(Purpose::Control) => &mut control,
                Some(Purpose::Stream) => &mut stream,
                None => bail!("systemd passed a socket that the agent does not know"),
            };
            *slot = Some(own(raw));
        }
        let vsock = |given: Option<OwnedFd>, port| -> anyhow::Result<VsockListener> {
            let socket = match given {
                Some(socket) => socket,
                None => listen_vsock(port).with_context(|| format!("vsock port {port}"))?,
            };
            Ok(VsockListener::new(socket)?)
        };
        Ok(Self {
            control: vsock(control, AGENT_CONTROL_PORT)?,
            stream: vsock(stream, AGENT_STREAM_PORT)?,
        })
    }
}

#[allow(unsafe_code)]
fn own(raw: RawFd) -> OwnedFd {
    // SAFETY: systemd opened the descriptor for this process, and `listen_fds` names each once.
    unsafe { OwnedFd::from_raw_fd(raw) }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_socket_is_known_by_its_port() {
        assert_eq!(Purpose::of_port(1000), Some(Purpose::Control));
        assert_eq!(Purpose::of_port(1001), Some(Purpose::Stream));
        assert_eq!(Purpose::of_port(22), None);
    }
}
