use std::{
    fmt, io,
    pin::Pin,
    task::{Context, Poll, ready},
};

use rustix::net::{SendFlags, Shutdown, send, shutdown};
use tokio::{
    io::{AsyncRead, AsyncWrite, Interest, ReadBuf},
    sync::OwnedSemaphorePermit,
};

use super::fds::{ReceivedFd, Socket};

/// A socket that a proxy handed over. The proxy keeps a duplicate and can make it blocking at any
/// time, so every call here says for itself that it must not wait.
pub struct CtlStream {
    socket: Socket,
    /// Nothing is read before this is over.
    pause: Option<Pin<Box<dyn Future<Output = ()> + Send + Sync>>>,
    _slot: Option<OwnedSemaphorePermit>,
}

impl CtlStream {
    pub(super) fn new(fd: ReceivedFd, slot: Option<OwnedSemaphorePermit>) -> io::Result<Self> {
        Ok(Self {
            socket: fd.into_socket()?,
            pause: None,
            _slot: slot,
        })
    }
}

impl fmt::Debug for CtlStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("CtlStream").field(&self.socket).finish()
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
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            if self.pause.is_none() && self.socket.closer().is_full() {
                self.pause = Some(Box::pin(self.socket.closer().ready()));
            }
            if let Some(pause) = &mut self.pause {
                ready!(pause.as_mut().poll(cx));
                self.pause = None;
            }
            let stream = self.socket.stream()?;
            ready!(stream.poll_read_ready(cx))?;
            let space = buffer.initialize_unfilled();
            let mut fds = Vec::new();
            let received =
                stream.try_io(Interest::READABLE, || self.socket.receive(space, &mut fds));
            if !fds.is_empty() {
                // Nobody sends any here but to do harm.
                self.socket.close();
                return Poll::Ready(Err(io::ErrorKind::InvalidData.into()));
            }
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
        let stream = self.socket.stream()?;
        loop {
            ready!(stream.poll_write_ready(cx))?;
            let flags = SendFlags::DONTWAIT | SendFlags::NOSIGNAL;
            let sent = stream.try_io(Interest::WRITABLE, || Ok(send(stream, bytes, flags)?));
            if let Some(result) = finished(sent) {
                return Poll::Ready(result);
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(match shutdown(self.socket.stream()?, Shutdown::Write) {
            // The other side was faster.
            Err(rustix::io::Errno::NOTCONN) => Ok(()),
            result => result.map_err(Into::into),
        })
    }
}
