use std::{
    cell::Cell,
    io,
    os::fd::{AsRawFd, OwnedFd},
    time::{Duration, Instant},
};

use nix::sys::socket::{
    AddressFamily, SockFlag, SockType, VsockAddr, connect as start_connect, getpeername, socket,
};
use rustix::net::{SocketFlags, accept_with};
use tokio::{
    io::Interest,
    net::UnixStream,
    task::yield_now,
    time::{error::Elapsed, timeout},
};

/// `VMADDR_CID_HOST`. The kernel stamps the address of a peer, so nothing in the guest can claim it.
const HOST_CID: u32 = 2;
const CONNECT_TIME: Duration = Duration::from_secs(5);
/// Between two lines in the log about refused connections, which any user of the guest can cause.
const LOG_INTERVAL: Duration = Duration::from_secs(60);

/// Tokio has no vsock types. Its Unix stream only waits for the socket and makes calls that every
/// stream socket has, as long as nobody asks it for an address.
pub struct VsockListener {
    socket: UnixStream,
    refusal_logged: Cell<Option<Instant>>,
}

impl VsockListener {
    pub fn new(socket: OwnedFd) -> io::Result<Self> {
        rustix::io::ioctl_fionbio(&socket, true)?;
        Ok(Self {
            socket: UnixStream::from_std(socket.into())?,
            refusal_logged: Cell::new(None),
        })
    }

    /// The next connection from the host. Everyone else is hung up on.
    pub async fn accept(&self) -> io::Result<UnixStream> {
        loop {
            self.socket.readable().await?;
            let accepted = self.socket.try_io(Interest::READABLE, || {
                let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
                Ok(accept_with(&self.socket, flags)?)
            });
            let accepted = match accepted {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                accepted => accepted?,
            };
            let peer: VsockAddr = getpeername(accepted.as_raw_fd())?;
            if is_host(&peer) {
                return UnixStream::from_std(accepted.into());
            }
            let now = Instant::now();
            if is_due(self.refusal_logged.get(), now) {
                self.refusal_logged.set(Some(now));
                eprintln!("refused a connection from vsock address {}", peer.cid());
            }
            // Someone who dials without a pause must not keep the host waiting.
            yield_now().await;
        }
    }
}

fn is_due(logged: Option<Instant>, now: Instant) -> bool {
    logged.is_none_or(|logged| now.duration_since(logged) >= LOG_INTERVAL)
}

fn is_host(peer: &VsockAddr) -> bool {
    peer.cid() == HOST_CID
}

pub async fn connect_to_host(port: u32) -> io::Result<UnixStream> {
    let socket = socket(
        AddressFamily::Vsock,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
        None,
    )?;
    match start_connect(socket.as_raw_fd(), &VsockAddr::new(HOST_CID, port)) {
        Ok(()) | Err(nix::Error::EINPROGRESS) => {}
        Err(error) => return Err(error.into()),
    }
    let stream = UnixStream::from_std(socket.into())?;
    timeout(CONNECT_TIME, stream.writable())
        .await
        .map_err(|_: Elapsed| io::ErrorKind::TimedOut)??;
    match stream.take_error()? {
        Some(error) => Err(error),
        None => Ok(stream),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_host_is_the_host() {
        // Any, hypervisor, this guest's loopback, and another guest.
        for cid in [u32::MAX, 0, 1, 3] {
            assert!(!is_host(&VsockAddr::new(cid, 1000)), "{cid}");
        }
        assert!(is_host(&VsockAddr::new(2, 40_000)));
    }

    #[test]
    fn refusals_do_not_flood_the_log() {
        let first = Instant::now();
        assert!(is_due(None, first));
        assert!(!is_due(Some(first), first + Duration::from_secs(59)));
        assert!(is_due(Some(first), first + LOG_INTERVAL));
    }
}
