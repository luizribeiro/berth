use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::sync::{CancellationToken, DropGuard, WaitForCancellationFutureOwned};

use crate::{BoxIo, Io};

/// Reset both directions when any token is cancelled. The optional guard is dropped
/// only after the stream itself, even when the two halves are held by separate tasks.
pub fn cuttable<const N: usize>(
    stream: impl Io + 'static,
    cuts: [CancellationToken; N],
    closed: Option<DropGuard>,
) -> BoxIo {
    let wait = |cut: CancellationToken| Box::pin(cut.cancelled_owned());
    Box::new(CuttableStream {
        stream,
        read_cut: cuts.clone().map(wait),
        write_cut: cuts.map(wait),
        _closed: closed,
    })
}

// Readers and writers can be different tasks, each needing its own waker.
struct CuttableStream<S, const N: usize> {
    stream: S,
    read_cut: Cut<N>,
    write_cut: Cut<N>,
    _closed: Option<DropGuard>,
}

type Cut<const N: usize> = [Pin<Box<WaitForCancellationFutureOwned>>; N];

fn check<const N: usize>(cuts: &mut Cut<N>, cx: &mut Context<'_>) -> io::Result<()> {
    let cancelled = cuts.each_mut().map(|cut| cut.as_mut().poll(cx).is_ready());
    if cancelled.contains(&true) {
        return Err(io::ErrorKind::ConnectionReset.into());
    }
    Ok(())
}

impl<S: Io, const N: usize> AsyncRead for CuttableStream<S, N> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        check(&mut self.read_cut, cx)?;
        Pin::new(&mut self.stream).poll_read(cx, buffer)
    }
}

impl<S: Io, const N: usize> AsyncWrite for CuttableStream<S, N> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        check(&mut self.write_cut, cx)?;
        Pin::new(&mut self.stream).poll_write(cx, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        check(&mut self.write_cut, cx)?;
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        check(&mut self.write_cut, cx)?;
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}
