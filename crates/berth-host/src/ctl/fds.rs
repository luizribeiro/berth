//! What a proxy sends over a socket may be any descriptor. If the last one of a file closes, that can
//! take as long as whoever opened it likes: a TCP socket may linger. The kernel does this in the thread
//! that closes the descriptor, that reads past it without taking it, or that closes a socket with it
//! still inside. None of these may be a thread of the runtime.
//!
//! The proxy keeps a duplicate of a stream that it hands over, so it can change the options of the
//! socket at any time. One thing stays open to it: a stream on which it switches `SO_OOBINLINE` off
//! again drops a descriptor that came with an urgent byte in the thread that reads.

use std::{
    io::{self, IoSliceMut},
    mem::MaybeUninit,
    os::fd::{FromRawFd, OwnedFd},
    sync::{Arc, OnceLock},
    thread,
};

use rustix::{
    cmsg_space,
    net::{
        AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, Shutdown,
        SocketType, recvmsg, shutdown,
        sockopt::{set_socket_oobinline, socket_acceptconn, socket_domain, socket_type},
    },
};
use tokio::{
    net::UnixStream,
    sync::{mpsc, watch},
};

/// The most that Linux sends at once. It would close here what does not fit.
const MOST: usize = 253;
/// What the options of the socket can add to them: the credentials of the sender, its security label,
/// a descriptor of its process and the number of bytes that are left.
const LABEL: usize = 4096 + 16;
const SPACE: usize = cmsg_space!(
    ScmRights(MOST),
    ScmCredentials(1),
    ScmRights(1),
    ScmRights(1)
) + LABEL;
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

    fn close(&self, fd: OwnedFd) {
        // The other side should not have to wait for the thread to learn of it.
        if is_stream(&fd).unwrap_or(false) {
            let _ = shutdown(&fd, Shutdown::Both);
        }
        let queue = self.0.get_or_init(start);
        queue.waiting.send_modify(|waiting| *waiting += 1);
        // It fails only if no thread could be started, and then the descriptor closes here.
        if queue.fds.send(fd).is_err() {
            queue.waiting.send_modify(|waiting| *waiting -= 1);
        }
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

fn is_stream(fd: &OwnedFd) -> rustix::io::Result<bool> {
    Ok(socket_domain(fd)? == AddressFamily::UNIX
        && socket_type(fd)? == SocketType::STREAM
        && !socket_acceptconn(fd)?)
}

/// The descriptor that `SO_PASSPIDFD` adds. rustix does not know it and would leave it open.
fn pidfd(space: &[MaybeUninit<u8>; SPACE]) -> Option<OwnedFd> {
    const SOL_SOCKET: i32 = 1;
    const SCM_PIDFD: i32 = 4;
    const WORD: usize = size_of::<usize>();
    // SAFETY: the only caller fills all of it with zeros before the kernel writes there.
    #[allow(unsafe_code)]
    let space = unsafe { &*space.as_ptr().cast::<[u8; SPACE]>() };
    let mut rest = &space[..];
    loop {
        let (length, message) = rest.split_first_chunk::<WORD>()?;
        let (level, message) = message.split_first_chunk()?;
        let (kind, data) = message.split_first_chunk()?;
        if (i32::from_ne_bytes(*level), i32::from_ne_bytes(*kind)) == (SOL_SOCKET, SCM_PIDFD) {
            let fd = i32::from_ne_bytes(*data.first_chunk()?);
            // SAFETY: the kernel has just opened it for this process, and nobody else looks here. An
            // error of the kernel is negative.
            #[allow(unsafe_code)]
            return (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) });
        }
        // Zero after the last message.
        let length = usize::from_ne_bytes(*length).next_multiple_of(WORD);
        rest = rest.get(length..).filter(|_| length > 0)?;
    }
}

/// A descriptor that came over a control socket.
#[derive(Debug)]
pub struct ReceivedFd {
    /// `None` only while it is dropped.
    fd: Option<OwnedFd>,
    closer: Closer,
}

impl ReceivedFd {
    pub(super) const fn new(fd: OwnedFd, closer: Closer) -> Self {
        let fd = Some(fd);
        Self { fd, closer }
    }

    /// Refuses everything that is not one end of a stream between two processes.
    pub(super) fn into_socket(mut self) -> io::Result<Socket> {
        let fd = self.fd.take_if(|fd| is_stream(fd).unwrap_or(false));
        let socket = std::os::unix::net::UnixStream::from(fd.ok_or(io::ErrorKind::InvalidInput)?);
        socket.set_nonblocking(true)?;
        Ok(Socket::new(
            UnixStream::from_std(socket)?,
            self.closer.clone(),
        ))
    }
}

impl Drop for ReceivedFd {
    fn drop(&mut self) {
        if let Some(fd) = self.fd.take() {
            self.closer.close(fd);
        }
    }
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
        let closed = || io::ErrorKind::NotConnected.into();
        self.stream.as_ref().ok_or_else(closed)
    }

    /// Does not wait.
    pub fn receive(
        &self,
        buffer: &mut [u8],
        fds: &mut impl Extend<ReceivedFd>,
    ) -> io::Result<usize> {
        let mut space = [MaybeUninit::new(0); SPACE];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let message = recvmsg(
            self.stream()?,
            &mut [IoSliceMut::new(buffer)],
            &mut control,
            RecvFlags::CMSG_CLOEXEC | RecvFlags::DONTWAIT,
        )?;
        for part in control.drain() {
            if let RecvAncillaryMessage::ScmRights(received) = part {
                fds.extend(received.map(|fd| ReceivedFd::new(fd, self.closer.clone())));
            }
        }
        drop(control);
        fds.extend(pidfd(&space).map(|fd| ReceivedFd::new(fd, self.closer.clone())));
        if message.flags.contains(ReturnFlags::CTRUNC) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(message.bytes)
    }

    pub fn close(&mut self) {
        if let Some(stream) = self.stream.take()
            && let Ok(stream) = stream.into_std()
        {
            self.closer.close(stream.into());
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.close();
    }
}
