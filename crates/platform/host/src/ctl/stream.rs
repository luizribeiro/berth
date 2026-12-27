use std::{
    fmt, io,
    pin::Pin,
    task::{Context, Poll, ready},
};

use tokio::{
    io::{AsyncRead, AsyncWrite, Interest, ReadBuf},
    net::UnixStream,
    sync::OwnedSemaphorePermit,
};

use super::fds::{Closer, Socket};

/// A connection to a proxy that carries a stream of the VM, and no messages.
pub struct CtlStream {
    socket: Socket,
    /// Nothing is read before this is over.
    pause: Option<Pin<Box<dyn Future<Output = ()> + Send + Sync>>>,
    _slot: Option<OwnedSemaphorePermit>,
}

impl CtlStream {
    pub(super) fn new(
        stream: UnixStream,
        closer: Closer,
        slot: Option<OwnedSemaphorePermit>,
    ) -> Self {
        Self {
            socket: Socket::new(stream, closer),
            pause: None,
            _slot: slot,
        }
    }
}

impl fmt::Debug for CtlStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("CtlStream").field(&self.socket).finish()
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
            match stream.try_io(Interest::READABLE, || self.socket.receive(space)) {
                Ok(count) => {
                    buffer.advance(count);
                    return Poll::Ready(Ok(()));
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => {
                    self.socket.close();
                    return Poll::Ready(Err(error));
                }
            }
        }
    }
}

impl AsyncWrite for CtlStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(self.socket.stream_mut()?).poll_write(cx, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(self.socket.stream_mut()?).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match ready!(Pin::new(self.socket.stream_mut()?).poll_shutdown(cx)) {
            // The other side was faster.
            Err(error) if error.kind() == io::ErrorKind::NotConnected => Poll::Ready(Ok(())),
            result => Poll::Ready(result),
        }
    }
}
