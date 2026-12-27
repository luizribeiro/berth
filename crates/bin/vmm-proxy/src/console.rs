//! The guest's serial port. A VMM serves one reader at a time and drops what nobody reads, so the
//! proxy is that reader, from before the guest starts, and everyone else reads from the ring.

use std::{
    future::pending,
    io,
    os::fd::AsFd,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use roost_hostfx::Ring;
use roost_vmm_proto::CloseReason;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{mpsc, watch},
    time::sleep,
};

use crate::sockets::{Offered, abandoned, hung_up};

const FIRST_RETRY: Duration = Duration::from_millis(20);
const MAX_RETRY: Duration = Duration::from_secs(1);
/// QEMU writes every byte on its own. Without a pause a busy guest would wake up roostd and all
/// clients for each of them.
const GATHER: Duration = Duration::from_millis(2);
/// What people and scripts type while the guest does not read.
const MAX_TYPED: usize = 64;
const TYPED_PIECE: usize = 1 << 10;

#[derive(Clone)]
pub struct Console {
    shared: Arc<Shared>,
    typed: mpsc::Sender<Vec<u8>>,
}

struct Shared {
    ring: Mutex<Ring>,
    /// The end of the ring.
    end: watch::Sender<u64>,
}

impl Shared {
    fn ring(&self) -> MutexGuard<'_, Ring> {
        self.ring.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// How the stream of one reader ended.
#[derive(Debug, PartialEq, Eq)]
pub struct Ended {
    pub reason: CloseReason,
    /// Output that the reader did not get because it was too slow.
    pub lost: u64,
}

impl Console {
    /// The second part keeps the connection to the VMM, and must run for as long as the console.
    /// `connected` tells once there is one.
    pub fn new(
        socket: PathBuf,
        ring: Ring,
        connected: watch::Sender<bool>,
    ) -> (Self, impl Future<Output = ()> + Send) {
        let (console, input) = Self::channel(ring);
        let link = link(socket, Arc::clone(&console.shared), input, connected);
        (console, link)
    }

    #[cfg(target_os = "macos")]
    pub fn direct(
        serial: UnixStream,
        ring: Ring,
    ) -> (Self, impl Future<Output = io::Error> + Send) {
        let (console, mut input) = Self::channel(ring);
        let shared = Arc::clone(&console.shared);
        (
            console,
            async move { carry(serial, &shared, &mut input).await },
        )
    }

    fn channel(ring: Ring) -> (Self, mpsc::Receiver<Vec<u8>>) {
        let (typed, input) = mpsc::channel(MAX_TYPED);
        let shared = Arc::new(Shared {
            end: watch::Sender::new(ring.end()),
            ring: Mutex::new(ring),
        });
        (Self { shared, typed }, input)
    }

    /// Serves a stream that begins with up to `replay` bytes of the past, once its client comes.
    pub fn attach(
        &self,
        replay: u32,
        client: Offered,
    ) -> impl Future<Output = Ended> + Send + 'static {
        let console = self.clone();
        let from = self.shared.ring().replay(replay.into());
        async move {
            let ended = |reason| Ended { reason, lost: 0 };
            let Some(client) = client.fetched().await else {
                return ended(CloseReason::Requested);
            };
            let state = match client.as_fd().try_clone_to_owned() {
                Ok(state) => state,
                Err(error) => return ended(CloseReason::Io(error.to_string())),
            };
            let (reader, writer) = client.into_split();
            tokio::select! {
                ended = console.output(writer, from) => ended,
                reason = console.input(reader) => ended(reason),
                () = abandoned(&state, pending()) => ended(CloseReason::Requested),
            }
        }
    }

    async fn output(&self, mut client: OwnedWriteHalf, mut at: u64) -> Ended {
        let ended = |reason| Ended { reason, lost: 0 };
        let mut end = self.shared.end.subscribe();
        let mut buffer = vec![0; Ring::PIECE];
        loop {
            end.borrow_and_update();
            let count = {
                let ring = self.shared.ring();
                if at < ring.start() {
                    let lost = ring.end() - at;
                    let reason = CloseReason::TooSlow;
                    return Ended { reason, lost };
                }
                match ring.read(at, &mut buffer) {
                    Ok(count) => count,
                    Err(error) => return ended(CloseReason::Io(error.to_string())),
                }
            };
            if count == 0 {
                if end.changed().await.is_err() {
                    return ended(CloseReason::PeerClosed);
                }
                continue;
            }
            let mut piece = &buffer[..count];
            while !piece.is_empty() {
                tokio::select! {
                    written = client.write(piece) => match written {
                        Ok(count) => {
                            piece = &piece[count..];
                            at += count as u64;
                        }
                        Err(_) => return ended(CloseReason::Requested),
                    },
                    // A reader that has stopped is given up as well.
                    lost = self.overtaken(at) => {
                        let reason = CloseReason::TooSlow;
                        return Ended { reason, lost };
                    }
                }
            }
        }
    }

    /// Returns when the ring no longer holds what comes at this position.
    async fn overtaken(&self, at: u64) -> u64 {
        let mut end = self.shared.end.subscribe();
        loop {
            {
                end.borrow_and_update();
                let ring = self.shared.ring();
                if at < ring.start() {
                    return ring.end() - at;
                }
            }
            if end.changed().await.is_err() {
                pending::<()>().await;
            }
        }
    }

    async fn input(&self, mut client: OwnedReadHalf) -> CloseReason {
        let mut buffer = vec![0; TYPED_PIECE];
        loop {
            match client.read(&mut buffer).await {
                Ok(0) => {
                    hung_up(client.as_ref()).await;
                    return CloseReason::Requested;
                }
                Ok(count) => {
                    if self.typed.send(buffer[..count].to_vec()).await.is_err() {
                        return CloseReason::PeerClosed;
                    }
                }
                Err(error) => return CloseReason::Io(error.to_string()),
            }
        }
    }
}

async fn link(
    socket: PathBuf,
    shared: Arc<Shared>,
    mut typed: mpsc::Receiver<Vec<u8>>,
    connected: watch::Sender<bool>,
) {
    let mut retry = FIRST_RETRY;
    loop {
        if let Ok(serial) = UnixStream::connect(&socket).await {
            connected.send_replace(true);
            let error = carry(serial, &shared, &mut typed).await;
            tracing::debug!(%error, "lost the serial port");
            retry = FIRST_RETRY;
        }
        sleep(retry).await;
        retry = (retry * 2).min(MAX_RETRY);
    }
}

async fn carry(
    serial: UnixStream,
    shared: &Shared,
    typed: &mut mpsc::Receiver<Vec<u8>>,
) -> io::Error {
    let (mut reader, mut writer) = serial.into_split();
    let output = async {
        let mut buffer = vec![0; Ring::PIECE];
        loop {
            let count = reader.read(&mut buffer).await?;
            if count == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let end = {
                let mut ring = shared.ring();
                ring.append(&buffer[..count])?;
                ring.end()
            };
            shared.end.send_replace(end);
            sleep(GATHER).await;
        }
    };
    let input = async {
        while let Some(bytes) = typed.recv().await {
            writer.write_all(&bytes).await?;
        }
        pending().await
    };
    let result: Result<(), io::Error> = tokio::select! {
        result = output => result,
        result = input => result,
    };
    result
        .err()
        .unwrap_or_else(|| io::ErrorKind::UnexpectedEof.into())
}
