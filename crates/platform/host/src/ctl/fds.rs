//! No part of the protocol has a descriptor in it, but a proxy can send any all the same. If the last
//! one of a file closes, that can take as long as whoever opened it likes: a TCP socket may linger. The
//! kernel does this in the thread that closes the descriptor, that reads past it without taking it, or
//! that closes a socket with it still inside. None of these may be a thread of the runtime.
//!
//! berthd therefore makes every socket that it reads from itself. With a duplicate of one, a proxy could
//! change its options, and so which descriptors a read takes.

use std::{
    collections::BTreeMap,
    io::{self, IoSliceMut},
    mem::MaybeUninit,
    os::fd::OwnedFd,
    sync::{Arc, Mutex, OnceLock, PoisonError},
    thread,
};

use berth_types::VmId;
use rustix::{
    cmsg_space,
    net::{
        RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, Shutdown, recvmsg, shutdown,
        sockopt::set_socket_oobinline,
    },
};
use tokio::{
    net::UnixStream,
    sync::{mpsc, watch},
};

/// The most descriptors that Linux sends at once. It would close here what does not fit.
const MOST: usize = 253;
/// How many may wait to be closed before nothing more is read from the VM's proxy.
const WAITING: usize = 32;

/// Closes descriptors in a thread of its own, which starts when it is needed. One for each VM, so that
/// a hostile proxy only stops itself.
#[derive(Clone, Debug, Default)]
pub struct Closer(Arc<OnceLock<Queue>>);

#[derive(Debug)]
struct Queue {
    fds: mpsc::UnboundedSender<OwnedFd>,
    waiting: watch::Sender<usize>,
}

impl Closer {
    // Darwin can finish a lingering close immediately, even when the peer never reads.
    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn stall(&self) -> mpsc::UnboundedReceiver<OwnedFd> {
        let (fds, receiver) = mpsc::unbounded_channel();
        let waiting = watch::Sender::new(0);
        self.0.set(Queue { fds, waiting }).expect("a fresh closer");
        receiver
    }

    /// Whether too much waits to read anything more.
    pub(super) fn is_full(&self) -> bool {
        let queue = self.0.get();
        queue.is_some_and(|queue| *queue.waiting.borrow() >= WAITING)
    }

    /// Wait for this before reading from a socket, because any read can bring more descriptors.
    pub(super) fn ready(&self) -> impl Future<Output = ()> + Send + Sync + use<> {
        let waiting = self.0.get().map(|queue| queue.waiting.subscribe());
        async move {
            if let Some(mut waiting) = waiting {
                let _ = waiting.wait_for(|waiting| *waiting < WAITING).await;
            }
        }
    }

    /// Whether anybody else has it, or something still waits in it.
    fn is_needed(&self) -> bool {
        let is_busy = |queue: &Queue| *queue.waiting.borrow() > 0;
        Arc::strong_count(&self.0) > 1 || self.0.get().is_some_and(is_busy)
    }

    pub(super) fn close(&self, fd: OwnedFd) {
        let queue = self.0.get_or_init(start);
        queue.waiting.send_modify(|waiting| *waiting += 1);
        // It fails only if no thread could be started, and then the descriptor closes here.
        if queue.fds.send(fd).is_err() {
            queue.waiting.send_modify(|waiting| *waiting -= 1);
        }
    }
}

/// The [`Closer`] of each VM. It outlives the clients of the VM, or its proxy would get another thread
/// and another queue with every start.
#[derive(Debug, Default)]
pub struct Closers(Mutex<BTreeMap<VmId, Closer>>);

impl Closers {
    pub fn of(&self, vm: VmId) -> Closer {
        let mut closers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        closers.retain(|_, closer| closer.is_needed());
        closers.entry(vm).or_default().clone()
    }
}

fn start() -> Queue {
    let (fds, mut queue) = mpsc::unbounded_channel();
    let waiting = watch::Sender::new(0);
    let closed = waiting.clone();
    let close = move || {
        while let Some(fd) = queue.blocking_recv() {
            drop(fd);
            closed.send_modify(|waiting| *waiting -= 1);
        }
    };
    let thread = thread::Builder::new().name("ctl-close".to_owned());
    if let Err(error) = thread.spawn(close) {
        tracing::warn!(%error, "no thread to close descriptors");
    }
    Queue { fds, waiting }
}

fn closed() -> io::Error {
    io::ErrorKind::NotConnected.into()
}

/// A socket whose other end a proxy has.
#[derive(Debug)]
pub(super) struct Socket {
    /// `None` only after [`Self::close`].
    stream: Option<UnixStream>,
    closer: Closer,
}

impl Socket {
    pub fn new(stream: UnixStream, closer: Closer) -> Self {
        // A read passes by an urgent byte otherwise, and closes what came with it.
        let _ = set_socket_oobinline(&stream, true);
        let stream = Some(stream);
        Self { stream, closer }
    }

    pub const fn closer(&self) -> &Closer {
        &self.closer
    }

    pub fn stream(&self) -> io::Result<&UnixStream> {
        self.stream.as_ref().ok_or_else(closed)
    }

    pub fn stream_mut(&mut self) -> io::Result<&mut UnixStream> {
        self.stream.as_mut().ok_or_else(closed)
    }

    /// Does not wait. After a descriptor, which nobody sends but to do harm, the socket must be closed.
    pub fn receive(&self, buffer: &mut [u8]) -> io::Result<usize> {
        let mut space = [MaybeUninit::uninit(); cmsg_space!(ScmRights(MOST))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let flags = RecvFlags::DONTWAIT;
        #[cfg(not(target_os = "macos"))]
        let flags = flags | RecvFlags::CMSG_CLOEXEC;
        let message = recvmsg(
            self.stream()?,
            &mut [IoSliceMut::new(buffer)],
            &mut control,
            flags,
        )?;
        let mut is_clean = true;
        for part in control.drain() {
            is_clean = false;
            if let RecvAncillaryMessage::ScmRights(fds) = part {
                fds.for_each(|fd| {
                    #[cfg(target_os = "macos")]
                    let _ = rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC);
                    self.closer.close(fd);
                });
            }
        }
        match is_clean {
            true => Ok(message.bytes),
            false => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the proxy sent a descriptor",
            )),
        }
    }

    pub fn close(&mut self) {
        let Some(stream) = self.stream.take() else {
            return;
        };
        // The other side should not have to wait for the thread to learn of it.
        let _ = shutdown(&stream, Shutdown::Both);
        if let Ok(stream) = stream.into_std() {
            self.closer.close(stream.into());
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.close();
    }
}
