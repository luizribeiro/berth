use std::{
    io,
    os::fd::OwnedFd,
    pin::Pin,
    task::{Context, Poll, ready},
};

use rustix::net::{
    AddressFamily, RecvFlags, SendFlags, Shutdown, SocketType, recv, send, shutdown,
    sockopt::{socket_acceptconn, socket_domain, socket_type},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, Interest, ReadBuf},
    net::UnixStream,
    sync::OwnedSemaphorePermit,
};

/// A socket that a proxy handed over. The proxy keeps a duplicate and can make it blocking at any
/// time, so every call here says for itself that it must not wait.
#[derive(Debug)]
pub struct CtlStream {
    socket: UnixStream,
    _slot: Option<OwnedSemaphorePermit>,
}

impl CtlStream {
    /// Refuses everything that is not one end of a stream between two processes.
    pub(super) fn new(fd: OwnedFd, slot: Option<OwnedSemaphorePermit>) -> io::Result<Self> {
        let is_stream = socket_domain(&fd)? == AddressFamily::UNIX
            && socket_type(&fd)? == SocketType::STREAM
            && !socket_acceptconn(&fd)?;
        if !is_stream {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let socket = std::os::unix::net::UnixStream::from(fd);
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket: UnixStream::from_std(socket)?,
            _slot: slot,
        })
    }
}

fn finished(result: io::Result<usize>) -> Option<io::Result<usize>> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => None,
        result => Some(result),
    }
}

impl AsyncRead for CtlStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            ready!(self.socket.poll_read_ready(cx))?;
            let space = buffer.initialize_unfilled();
            let received = self.socket.try_io(Interest::READABLE, || {
                Ok(recv(&self.socket, &mut *space, RecvFlags::DONTWAIT)?.0)
            });
            if let Some(result) = finished(received) {
                return Poll::Ready(result.map(|count| buffer.advance(count)));
            }
        }
    }
}

impl AsyncWrite for CtlStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            ready!(self.socket.poll_write_ready(cx))?;
            let flags = SendFlags::DONTWAIT | SendFlags::NOSIGNAL;
            let sent = self
                .socket
                .try_io(Interest::WRITABLE, || Ok(send(&self.socket, bytes, flags)?));
            if let Some(result) = finished(sent) {
                return Poll::Ready(result);
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(match shutdown(&self.socket, Shutdown::Write) {
            // The other side was faster.
            Err(rustix::io::Errno::NOTCONN) => Ok(()),
            result => result.map_err(Into::into),
        })
    }
}
