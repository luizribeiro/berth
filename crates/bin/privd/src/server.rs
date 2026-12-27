use std::{
    io::{self, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use roost_hostfx::{Executor, UnitManager};
use roost_privd_proto::{
    CoreRequest, FrameBuffer, HostRefusal, HostRequest, HostResult, RefusalKind, StorageRequest,
    encode,
};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    net::sockopt::socket_peercred,
};

use crate::log::{self, Journal, Level, Log};

/// Which requests this process serves. Each half has its own unit with its own capabilities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Half {
    Core,
    Storage,
}

impl Half {
    fn serves(self, request: &HostRequest) -> bool {
        matches!(
            (self, request),
            (Self::Core, HostRequest::Core(_)) | (Self::Storage, HostRequest::Storage(_))
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// After this long without a request a connection is closed, and after this long without a
    /// connection the process ends. systemd keeps the socket and starts it again.
    pub idle: Duration,
    /// roostd uses one. A second one appears when roostd was restarted.
    pub connections: usize,
    /// How soon after its start the process may make room for the version that is installed. systemd
    /// gives a socket up whose service starts too often.
    pub settled: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            idle: Duration::from_secs(60),
            connections: 8,
            settled: Duration::from_secs(10),
        }
    }
}

pub struct Server<U: UnitManager> {
    shared: Arc<Shared<U>>,
}

struct Shared<U: UnitManager> {
    executor: Executor<U>,
    /// The executor expects one request at a time.
    turn: Mutex<()>,
    half: Half,
    client: u32,
    limits: Limits,
    connections: AtomicUsize,
    requests: AtomicU64,
    /// roostd speaks another protocol, so one of the two was updated and still runs the old version.
    is_outdated: AtomicBool,
    log: Box<dyn Log>,
}

impl<U: UnitManager + 'static> Server<U> {
    /// Serves only `client`, the account of roostd.
    pub fn new(executor: Executor<U>, half: Half, client: u32, limits: Limits) -> Self {
        Self::logging_to(executor, half, client, limits, Box::new(Journal))
    }

    fn logging_to(
        executor: Executor<U>,
        half: Half,
        client: u32,
        limits: Limits,
        log: Box<dyn Log>,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                executor,
                turn: Mutex::new(()),
                half,
                client,
                limits,
                connections: AtomicUsize::new(0),
                requests: AtomicU64::new(0),
                is_outdated: AtomicBool::new(false),
                log,
            }),
        }
    }

    /// Returns when nobody has needed it for a while, or when roostd needs another version. systemd
    /// then starts the one that is installed for whoever connects next.
    pub fn serve(&self, listener: &UnixListener) -> io::Result<()> {
        let shared = &self.shared;
        let start = Instant::now();
        loop {
            if wait_for(listener, shared.limits.idle)? {
                if shared.is_outdated.load(Ordering::Acquire)
                    && start.elapsed() >= shared.limits.settled
                {
                    shared.log.line(
                        Level::Warning,
                        "makes room for the version that is installed",
                    );
                    // The end of the process must not cut a request of another connection short.
                    std::mem::forget(shared.turn.lock());
                    return Ok(());
                }
                let (stream, _) = listener.accept()?;
                shared.admit(stream)?;
            } else if shared.connections.load(Ordering::Acquire) == 0 {
                return Ok(());
            }
        }
    }
}

/// Whether a client is waiting. One that comes after `false` finds the socket open all the same.
fn wait_for(listener: &UnixListener, idle: Duration) -> io::Result<bool> {
    let timeout = Timespec::try_from(idle).map_err(io::Error::other)?;
    loop {
        match poll(&mut [PollFd::new(listener, PollFlags::IN)], Some(&timeout)) {
            Err(Errno::INTR) => {}
            ready => return Ok(ready? > 0),
        }
    }
}

/// Counts a connection for as long as its thread lives, also when that panics.
struct Connection<U: UnitManager>(Arc<Shared<U>>);

impl<U: UnitManager> Drop for Connection<U> {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::Release);
    }
}

impl<U: UnitManager + 'static> Shared<U> {
    fn admit(self: &Arc<Self>, stream: UnixStream) -> io::Result<()> {
        // The kernel says who connected, and the permissions of the socket are only the first check.
        let peer = socket_peercred(&stream)?;
        let (uid, pid) = (peer.uid.as_raw(), peer.pid.as_raw_nonzero());
        if uid != self.client {
            self.log.line(
                Level::Warning,
                &format!("turned away pid={pid} uid={uid}: only roostd is served"),
            );
            return Ok(());
        }
        self.connections.fetch_add(1, Ordering::Acquire);
        let connection = Connection(Arc::clone(self));
        if self.connections.load(Ordering::Acquire) > self.limits.connections {
            self.log
                .line(Level::Warning, "turned away: too many connections");
            return Ok(());
        }
        std::thread::Builder::new().spawn(move || {
            let shared = &connection.0;
            if let Err(error) = shared.converse(stream) {
                shared
                    .log
                    .line(Level::Debug, &format!("connection lost: {error}"));
            }
        })?;
        Ok(())
    }

    fn converse(&self, mut stream: UnixStream) -> io::Result<()> {
        stream.set_read_timeout(Some(self.limits.idle))?;
        stream.set_write_timeout(Some(self.limits.idle))?;
        let mut frames = FrameBuffer::default();
        let mut chunk = vec![0; 64 << 10];
        let mut greeted = false;
        loop {
            match frames.take::<HostRequest>() {
                Ok(None) => {}
                Ok(Some(request)) => {
                    let result = self.answer(request, &mut greeted);
                    stream.write_all(&encode(&result).map_err(io::Error::other)?)?;
                    continue;
                }
                Err(error) => {
                    let refusal = HostRefusal::new(RefusalKind::Invalid, error.to_string());
                    self.log
                        .line(Level::Warning, &format!("hung up: {refusal}"));
                    let result: HostResult = Err(refusal);
                    stream.write_all(&encode(&result).map_err(io::Error::other)?)?;
                    // Where the next request begins is not known any more.
                    return Ok(());
                }
            }
            match stream.read(&mut chunk) {
                Ok(0) => return Ok(()),
                Ok(read) => frames.push(&chunk[..read]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                // What `SO_RCVTIMEO` gives.
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    }

    fn answer(&self, request: HostRequest, greeted: &mut bool) -> HostResult {
        let number = self.requests.fetch_add(1, Ordering::Relaxed) + 1;
        let level = log::level(&request);
        // Written first, so the request that a crash cut short can be found.
        self.log
            .line(level, &format!("#{number} {}", log::describe(&request)));
        let result = self.decide(request, greeted);
        let (level, outcome) = log::outcome(level, &result);
        self.log.line(level, &format!("#{number} {outcome}"));
        result
    }

    fn decide(&self, request: HostRequest, greeted: &mut bool) -> HostResult {
        if !self.half.serves(&request) {
            return Err(HostRefusal::new(
                RefusalKind::WrongInstance,
                format!("this instance serves {:?} requests only", self.half),
            ));
        }
        let is_hello = matches!(
            request,
            HostRequest::Core(CoreRequest::Hello { .. })
                | HostRequest::Storage(StorageRequest::Hello { .. })
        );
        if !is_hello && !*greeted {
            return Err(HostRefusal::new(
                RefusalKind::Unsupported,
                "the first request must be a hello",
            ));
        }
        let result = {
            let _turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
            self.executor.handle(request)
        };
        *greeted |= is_hello && result.is_ok();
        if is_hello && result.is_err() {
            self.is_outdated.store(true, Ordering::Release);
        }
        result
    }
}

#[cfg(test)]
mod tests;
