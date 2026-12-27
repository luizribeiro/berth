use std::{
    fs, io,
    os::{fd::AsFd, unix::fs::PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt, copy, sink},
    net::{UnixListener, UnixStream},
    sync::oneshot,
    time::{sleep, timeout},
};

/// Longer than a guest that is up needs.
const HANDSHAKE: Duration = Duration::from_secs(3);
/// `OK ` and a port.
const MAX_ANSWER: usize = 32;
const LOOK_AGAIN: Duration = Duration::from_secs(1);
/// Longer than berthd tries to connect.
const FETCH_TIME: Duration = Duration::from_secs(10);
/// For the guest to take what a client sent just before it left.
const LAST_INPUT: Duration = Duration::from_secs(5);

/// Replaces what an earlier proxy left there.
pub fn bind(path: &Path, mode: u32) -> io::Result<UnixListener> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(listener)
}

/// Takes the connection over which a client fetches a stream. Without one the stream ends.
pub type Offer = oneshot::Sender<UnixStream>;

/// What waits for an [`Offer`] to be taken.
pub struct Offered(oneshot::Receiver<UnixStream>);

pub fn offer() -> (Offer, Offered) {
    let (offer, offered) = oneshot::channel();
    (offer, Offered(offered))
}

impl Offered {
    /// `None` when the client does not come.
    pub async fn fetched(self) -> Option<UnixStream> {
        timeout(FETCH_TIME, self.0).await.ok()?.ok()
    }
}

/// Returns when the other side has closed the socket altogether. The end of what it sends does not
/// say so, because it may still want to read. Once this side has ended its own direction as well, the
/// two cannot be told apart.
pub async fn hung_up(socket: &impl AsFd) {
    loop {
        // Darwin reports HUP only for a requested direction. A peer that has only
        // stopped writing still wants our output.
        let interest = if cfg!(target_os = "macos") {
            PollFlags::OUT
        } else {
            PollFlags::empty()
        };
        let mut state = [PollFd::new(socket, interest)];
        let now = Timespec::default();
        match poll(&mut state, Some(&now)) {
            Ok(_)
                if state[0]
                    .revents()
                    .intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL) =>
            {
                return;
            }
            _ => sleep(LOOK_AGAIN).await,
        }
    }
}

/// Returns when a client has left and its input will never end. Whoever carries that input does not
/// notice while the guest takes none.
pub async fn abandoned(client: &impl AsFd, input_ended: impl Future<Output = ()>) {
    hung_up(client).await;
    let _ = timeout(LAST_INPUT, input_ended).await;
}

/// Reads until the other side has nothing more to send.
pub async fn drain(reader: &mut (impl AsyncRead + Unpin)) {
    // Whether it ended well does not matter.
    let _ = copy(reader, &mut sink()).await;
}

/// A port of the guest, behind the socket of the vsock sidecar.
#[derive(Clone, Debug)]
pub struct VsockPort {
    pub socket: PathBuf,
    pub port: u32,
}

#[derive(Debug)]
pub enum DialError {
    /// Nobody listens on the sidecar's socket.
    NoSidecar,
    /// The sidecar may be there, but this process or the sidecar has no room for a connection.
    Busy,
    /// Nobody in the guest does.
    NoGuest,
}

impl VsockPort {
    pub async fn dial(&self) -> Result<UnixStream, DialError> {
        let connected = UnixStream::connect(&self.socket).await;
        let mut stream = connected.map_err(|error| match error.kind() {
            io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound => DialError::NoSidecar,
            _ => DialError::Busy,
        })?;
        let answer = timeout(HANDSHAKE, self.shake_hands(&mut stream)).await;
        match answer {
            Ok(Ok(true)) => Ok(stream),
            _ => Err(DialError::NoGuest),
        }
    }

    async fn shake_hands(&self, stream: &mut UnixStream) -> io::Result<bool> {
        let request = format!("CONNECT {}\n", self.port);
        stream.write_all(request.as_bytes()).await?;
        let mut answer = Vec::new();
        // What follows the line belongs to the guest's service already.
        while answer.last() != Some(&b'\n') && answer.len() < MAX_ANSWER {
            answer.push(stream.read_u8().await?);
        }
        Ok(answer.starts_with(b"OK ") && answer.ends_with(b"\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_half_close_still_leaves_a_reader() {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        peer.shutdown().await.unwrap();
        assert!(timeout(LOOK_AGAIN * 2, hung_up(&socket)).await.is_err());
        drop(peer);
        timeout(LOOK_AGAIN * 2, hung_up(&socket)).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_that_nobody_fetches_ends() {
        let (offer, offered) = offer();
        assert!(offered.fetched().await.is_none());
        assert!(offer.is_closed());
    }
}
