use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    task::{Context, Poll},
    time::{Duration, Instant},
};

use iroh::endpoint::{RecvStream, SendStream};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Counts the open streams of a connection, so that an idle one can be closed.
#[derive(Clone)]
pub(crate) struct Usage(Arc<Mutex<State>>);

struct State {
    streams: usize,
    since: Instant,
    closed: bool,
}

impl Usage {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Mutex::new(State {
            streams: 0,
            since: Instant::now(),
            closed: false,
        })))
    }

    fn with<T>(&self, act: impl FnOnce(&mut State) -> T) -> T {
        act(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// `None` once the connection is being closed.
    pub(crate) fn enter(&self) -> Option<InUse> {
        self.with(|state| {
            (!state.closed).then(|| {
                state.streams += 1;
                InUse(self.clone())
            })
        })
    }

    /// Whether nobody has used the connection for this long. If so, nobody can start to.
    pub(crate) fn retire(&self, after: Duration) -> bool {
        self.with(|state| {
            state.closed |= state.streams == 0 && state.since.elapsed() >= after;
            state.closed
        })
    }
}

pub(crate) struct InUse(Usage);

impl Drop for InUse {
    fn drop(&mut self) {
        self.0.with(|state| {
            state.streams -= 1;
            state.since = Instant::now();
        });
    }
}

/// Both directions of a QUIC stream. Dropping it ends both.
pub(crate) struct Stream {
    pub(crate) send: SendStream,
    pub(crate) receive: RecvStream,
    /// Held for the connections that this side dialed, because it closes them when they are idle.
    pub(crate) _in_use: Option<InUse>,
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        AsyncRead::poll_read(Pin::new(&mut self.receive), cx, buf)
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.send), cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.send), cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.send), cx)
    }
}
