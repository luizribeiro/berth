use std::{
    fs::{self, File, Permissions},
    io,
    os::unix::{
        fs::{FileTypeExt, PermissionsExt},
        net::UnixStream as StdUnixStream,
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use async_trait::async_trait;
use roost_fleet_core::NodeAddr;
use tokio::net::{UnixListener, UnixSocket, UnixStream, unix::UCred};

use crate::{BoxIo, Connection, DialError, Dialer, Incoming, Listener, PathInfo, PeerIdentity};

const BACKLOG: u32 = 1024;

/// Accepts local clients and identifies them by their kernel credentials.
pub struct UnixTransport {
    listener: UnixListener,
}

impl UnixTransport {
    /// Replaces a stale socket, but never one that something still answers on.
    pub fn bind(path: &Path, mode: u32) -> io::Result<Self> {
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let directory = File::open(directory)?;
        // Of two daemons that find the same stale socket, the second must see the first one's.
        directory.lock()?;
        remove_stale(path)?;
        let socket = UnixSocket::new_stream()?;
        socket.bind(path)?;
        // Nobody can connect before `listen`, so the socket is never reachable with a wider mode.
        fs::set_permissions(path, Permissions::from_mode(mode))?;
        socket.listen(BACKLOG).map(Self::from_listener)
    }

    pub fn from_listener(listener: UnixListener) -> Self {
        Self { listener }
    }
}

fn remove_stale(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
        Ok(metadata) if !metadata.file_type().is_socket() => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a socket", path.display()),
            ));
        }
        Ok(_) => {}
    }
    match StdUnixStream::connect(path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("another process listens on {}", path.display()),
        )),
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(path),
        Err(error) => Err(error),
    }
}

#[async_trait]
impl Listener for UnixTransport {
    async fn accept(&self) -> Option<Incoming> {
        loop {
            let accepted = self.listener.accept().await;
            match accepted.and_then(|(stream, _)| incoming(stream)) {
                Ok(Some(client)) => return Some(client),
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(%error, "cannot accept a local connection");
                    // Running out of file descriptors fails at once and would spin.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }
}

fn incoming(stream: UnixStream) -> io::Result<Option<Incoming>> {
    let credentials = stream.peer_cred();
    // Darwin loses the peer credentials if a liveness probe closes before accept.
    #[cfg(target_os = "macos")]
    if credentials
        .as_ref()
        .is_err_and(|error| error.kind() == io::ErrorKind::NotConnected)
    {
        return Ok(None);
    }
    Ok(Some(Incoming {
        io: Box::new(stream),
        peer: identity(credentials?),
    }))
}

fn identity(credentials: UCred) -> PeerIdentity {
    PeerIdentity::Unix {
        uid: credentials.uid(),
        gid: credentials.gid(),
        pid: credentials.pid().and_then(|pid| pid.try_into().ok()),
    }
}

/// Reaches one local node, whatever address is asked for.
pub struct UnixDialer {
    path: PathBuf,
}

impl UnixDialer {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[async_trait]
impl Dialer for UnixDialer {
    async fn dial(&self, _to: &NodeAddr) -> Result<Arc<dyn Connection>, DialError> {
        let stream = UnixStream::connect(&self.path).await.map_err(|error| {
            let why = format!("{}: {error}", self.path.display());
            match error.kind() {
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                    DialError::Unreachable(why)
                }
                // An inaccessible socket can belong to a running daemon.
                kind => DialError::Io(io::Error::new(kind, why)),
            }
        })?;
        Ok(Arc::new(UnixConnection {
            path: self.path.clone(),
            peer: identity(stream.peer_cred()?),
            unused: Mutex::new(Some(stream)),
        }))
    }
}

struct UnixConnection {
    path: PathBuf,
    peer: PeerIdentity,
    /// The stream that asked who the peer is, for the first caller.
    unused: Mutex<Option<UnixStream>>,
}

#[async_trait]
impl Connection for UnixConnection {
    fn peer(&self) -> &PeerIdentity {
        &self.peer
    }

    async fn open(&self) -> io::Result<BoxIo> {
        let unused = self
            .unused
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        Ok(Box::new(match unused {
            Some(stream) => stream,
            None => UnixStream::connect(&self.path).await?,
        }))
    }

    fn path(&self) -> PathInfo {
        PathInfo::Local
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::testing::addr;

    fn socket() -> (TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("api.sock");
        (dir, path)
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_disconnected_probe_is_skipped() {
        let (_dir, path) = socket();
        let listener = UnixTransport::bind(&path, 0o600).unwrap();
        drop(StdUnixStream::connect(&path).unwrap());
        let (probe, _) = listener.listener.accept().await.unwrap();
        assert!(incoming(probe).unwrap().is_none());
    }

    #[tokio::test]
    async fn both_ends_learn_who_the_kernel_says_the_other_is() {
        let (dir, path) = socket();
        let listener = UnixTransport::bind(&path, 0o600).unwrap();
        let connection = UnixDialer::new(&path).dial(&addr(1)).await.unwrap();
        let mut stream = connection.open().await.unwrap();
        stream.write_all(b"hi").await.unwrap();
        let mut incoming = listener.accept().await.unwrap();
        drop(stream);
        let mut text = String::new();
        incoming.io.read_to_string(&mut text).await.unwrap();
        assert_eq!(text, "hi");
        let owner = std::os::unix::fs::MetadataExt::uid(&fs::metadata(dir.path()).unwrap());
        for peer in [&incoming.peer, connection.peer()] {
            let PeerIdentity::Unix { uid, pid, .. } = peer else {
                panic!("{peer:?}");
            };
            assert_eq!((*uid, *pid), (owner, Some(std::process::id())));
        }
    }

    #[tokio::test]
    async fn every_stream_is_a_connection_of_its_own() {
        let (_dir, path) = socket();
        let listener = UnixTransport::bind(&path, 0o600).unwrap();
        let connection = UnixDialer::new(&path).dial(&addr(1)).await.unwrap();
        for byte in [1, 2] {
            let mut stream = connection.open().await.unwrap();
            stream.write_u8(byte).await.unwrap();
            let mut incoming = listener.accept().await.unwrap();
            assert_eq!(incoming.io.read_u8().await.unwrap(), byte);
        }
    }

    #[tokio::test]
    async fn the_socket_gets_the_requested_mode() {
        let (_dir, path) = socket();
        let _listener = UnixTransport::bind(&path, 0o660).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o660);
    }

    #[tokio::test]
    async fn a_stale_socket_is_replaced_but_a_live_one_is_not() {
        let (_dir, path) = socket();
        let first = UnixTransport::bind(&path, 0o600).unwrap();
        let error = UnixTransport::bind(&path, 0o600).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        drop(first);
        assert!(path.exists());
        UnixTransport::bind(&path, 0o600).unwrap();
    }

    #[tokio::test]
    async fn a_file_that_is_not_a_socket_is_left_alone() {
        let (_dir, path) = socket();
        fs::write(&path, "precious").unwrap();
        assert!(UnixTransport::bind(&path, 0o600).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "precious");
    }

    #[tokio::test]
    async fn dialing_nobody_names_the_socket() {
        let (_dir, path) = socket();
        let dialer = UnixDialer::new(&path);
        let unreachable = async || {
            let error = dialer.dial(&addr(1)).await.err().unwrap();
            assert!(matches!(error, DialError::Unreachable(_)), "{error:?}");
            assert!(error.to_string().contains("api.sock"), "{error}");
        };
        unreachable().await;
        drop(UnixTransport::bind(&path, 0o600).unwrap());
        unreachable().await;
    }

    #[tokio::test]
    async fn dialing_an_inaccessible_socket_preserves_permission_denied() {
        let (dir, path) = socket();
        let _listener = UnixTransport::bind(&path, 0o600).unwrap();
        let mode = |mode| fs::set_permissions(dir.path(), Permissions::from_mode(mode)).unwrap();
        mode(0o000);
        let dialed = UnixDialer::new(&path).dial(&addr(1)).await;
        // Root may search any directory.
        let is_closed = fs::metadata(&path).is_err();
        mode(0o700);
        if is_closed {
            let error = dialed.err().unwrap();
            let DialError::Io(cause) = &error else {
                panic!("{error:?}");
            };
            assert_eq!(cause.kind(), io::ErrorKind::PermissionDenied);
            assert!(error.to_string().contains("api.sock"), "{error}");
        }
    }
}
