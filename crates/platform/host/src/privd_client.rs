use std::{io, path::PathBuf};

use async_trait::async_trait;
use berth_hostfx::Paths;
use berth_privd_proto::{
    CoreRequest, FrameBuffer, HostRefusal, HostReply, HostRequest, HostResult, PROTO, RefusalKind,
    StorageRequest, encode,
};
use berth_types::VmId;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::Mutex,
};

use crate::{HostEffects, looks::Looks, peer};

const ROOT: u32 = 0;

/// System mode: sends the same requests to berth-privd, which checks them again.
pub struct PrivdClient {
    paths: Paths,
    core: Half,
    storage: Half,
    looks: Looks,
}

impl PrivdClient {
    /// Connects on first use, and again after berth-privd restarts.
    pub fn new(paths: Paths) -> Self {
        Self::served_by(paths, ROOT)
    }

    fn served_by(paths: Paths, server: u32) -> Self {
        let half = |socket, hello| Half {
            socket,
            server,
            hello,
            connection: Mutex::new(None),
        };
        Self {
            core: half(
                paths.privd_core_socket(),
                CoreRequest::Hello { proto: PROTO }.into(),
            ),
            storage: half(
                paths.privd_storage_socket(),
                StorageRequest::Hello { proto: PROTO }.into(),
            ),
            looks: Looks::default(),
            paths,
        }
    }
}

#[async_trait]
impl HostEffects for PrivdClient {
    async fn call(&self, request: HostRequest) -> HostResult {
        let half = match &request {
            HostRequest::Core(_) => &self.core,
            HostRequest::Storage(_) => &self.storage,
        };
        let reply = half.call(&request);
        if matches!(request, HostRequest::Core(CoreRequest::UnitStates)) {
            self.looks.share(reply).await
        } else {
            reply.await
        }
    }

    async fn connect_ctl(&self, vm: VmId) -> io::Result<UnixStream> {
        peer::connect_ctl(&self.paths, &vm).await
    }

    async fn connect_archive(&self, vm: VmId) -> io::Result<UnixStream> {
        peer::connect_archive(&self.paths, &vm).await
    }

    fn paths(&self) -> &Paths {
        &self.paths
    }
}

/// One of the two instances of berth-privd.
struct Half {
    socket: PathBuf,
    server: u32,
    hello: HostRequest,
    /// Absent while a request is in flight, so a cancelled one leaves no connection with a stray
    /// answer behind.
    connection: Mutex<Option<UnixStream>>,
}

impl Half {
    async fn call(&self, request: &HostRequest) -> HostResult {
        let frame = encode(request).map_err(|error| {
            HostRefusal::new(RefusalKind::Invalid, format!("the request: {error}"))
        })?;
        let mut connection = self.connection.lock().await;
        if let Some(stream) = connection.take()
            && let Ok((stream, result)) = exchange(stream, &frame).await
        {
            *connection = Some(stream);
            return result;
        }
        // berth-privd leaves when it is idle. A request that it did see may be repeated.
        let stream = self.connect().await?;
        let (stream, result) = exchange(stream, &frame)
            .await
            .map_err(|error| self.lost(&error))?;
        *connection = Some(stream);
        result
    }

    async fn connect(&self) -> Result<UnixStream, HostRefusal> {
        let stream = peer::connect(&self.socket, self.server)
            .await
            .map_err(|error| self.lost(&error))?;
        let hello = encode(&self.hello).map_err(|error| self.lost(&io::Error::other(error)))?;
        let (stream, result) = exchange(stream, &hello)
            .await
            .map_err(|error| self.lost(&error))?;
        match result {
            Ok(HostReply::Hello { proto: PROTO, .. }) => Ok(stream),
            Ok(HostReply::Hello { proto, version, .. }) => Err(another_version(&format!(
                "berth-privd {version} speaks protocol {proto}, and berthd {PROTO}"
            ))),
            Err(refusal) if refusal.kind == RefusalKind::Unsupported => {
                Err(another_version(&refusal.message))
            }
            Ok(_) => Err(another_version("berth-privd did not answer the hello")),
            Err(refusal) => Err(refusal),
        }
    }

    fn lost(&self, error: &io::Error) -> HostRefusal {
        HostRefusal::new(
            RefusalKind::Io,
            format!("berth-privd at {}: {error}", self.socket.display()),
        )
    }
}

/// After an update, until both run the version that is installed. So it is as temporary as a
/// berth-privd that cannot be reached, and no request may fail for good because of it.
fn another_version(difference: &str) -> HostRefusal {
    let message = format!(
        "{difference}. An update has not reached both of them: run `systemctl restart \
         berth-privd-core berth-privd-storage berthd`, which leaves the VMs running"
    );
    HostRefusal::new(RefusalKind::Io, message)
}

async fn exchange(mut stream: UnixStream, frame: &[u8]) -> io::Result<(UnixStream, HostResult)> {
    stream.write_all(frame).await?;
    let mut replies = FrameBuffer::default();
    let mut chunk = vec![0; 16 << 10];
    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        replies.push(&chunk[..read]);
        if let Some(result) = replies.take().map_err(io::Error::other)? {
            if !replies.is_empty() {
                return Err(io::Error::other("more than one answer"));
            }
            return Ok((stream, result));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use berth_privd_proto::{HostMode, VolumeOp};
    use tokio::net::UnixListener;

    use super::*;

    fn paths(root: &Path) -> Paths {
        let paths = Paths::new(HostMode::System, None, &BTreeMap::new())
            .unwrap()
            .under(root);
        std::fs::create_dir_all(paths.runtime()).unwrap();
        paths
    }

    fn me() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    /// Answers `per_connection` requests, the hello included, and hangs up on the next one.
    fn serve(socket: PathBuf, per_connection: usize) -> Arc<AtomicUsize> {
        let listener = UnixListener::bind(socket).unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&connections);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::Relaxed);
                let mut requests = FrameBuffer::default();
                let mut answered = 0;
                let mut chunk = [0; 4096];
                while let Ok(read @ 1..) = stream.read(&mut chunk).await {
                    requests.push(&chunk[..read]);
                    let Some(request) = requests.take::<HostRequest>().unwrap() else {
                        continue;
                    };
                    if answered == per_connection {
                        break;
                    }
                    answered += 1;
                    let reply: HostResult = match request {
                        HostRequest::Core(CoreRequest::Hello { proto })
                        | HostRequest::Storage(StorageRequest::Hello { proto }) => {
                            Ok(HostReply::Hello {
                                proto,
                                mode: HostMode::System,
                                version: "test".into(),
                            })
                        }
                        HostRequest::Core(_) => Ok(HostReply::Units(Vec::new())),
                        HostRequest::Storage(_) => {
                            Err(HostRefusal::new(RefusalKind::Missing, "no such volume"))
                        }
                    };
                    stream.write_all(&encode(&reply).unwrap()).await.unwrap();
                }
            }
        });
        connections
    }

    #[tokio::test]
    async fn each_half_has_its_own_connection_and_keeps_it() {
        let root = tempfile::tempdir().unwrap();
        let paths = paths(root.path());
        let core = serve(paths.privd_core_socket(), 100);
        let storage = serve(paths.privd_storage_socket(), 100);
        let client = PrivdClient::served_by(paths, me());
        assert_eq!(client.mode(), HostMode::System);
        for _ in 0..3 {
            let reply = client.call(CoreRequest::UnitStates.into()).await;
            assert_eq!(reply, Ok(HostReply::Units(Vec::new())));
            let remove = VolumeOp::Remove {
                id: berth_types::VolumeId::new(berth_types::UnixMillis(1), [1; 10]),
            };
            let refusal = client.call(remove.into()).await.unwrap_err();
            assert_eq!(refusal.kind, RefusalKind::Missing);
        }
        assert_eq!(core.load(Ordering::Relaxed), 1);
        assert_eq!(storage.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn a_restart_of_the_server_is_not_noticed() {
        let root = tempfile::tempdir().unwrap();
        let paths = paths(root.path());
        let connections = serve(paths.privd_core_socket(), 3);
        let client = PrivdClient::served_by(paths, me());
        for _ in 0..5 {
            client.call(CoreRequest::UnitStates.into()).await.unwrap();
        }
        assert_eq!(connections.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn a_server_of_another_version_is_a_problem_that_passes() {
        let hello = HostReply::Hello {
            proto: PROTO + 1,
            mode: HostMode::System,
            version: "9.0.0".into(),
        };
        let refusal = HostRefusal::new(RefusalKind::Unsupported, "berth-privd 9.0.0 speaks 2");
        for answer in [Ok(hello), Err(refusal)] {
            let root = tempfile::tempdir().unwrap();
            let paths = paths(root.path());
            let listener = UnixListener::bind(paths.privd_core_socket()).unwrap();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let frame = encode::<HostResult>(&answer).unwrap();
                stream.write_all(&frame).await.unwrap();
                stream.read_to_end(&mut Vec::new()).await.unwrap();
            });
            let client = PrivdClient::served_by(paths, me());
            let asked = client.call(CoreRequest::UnitStates.into()).await;
            let refusal = asked.unwrap_err();
            assert_eq!(refusal.kind, RefusalKind::Io);
            for part in ["9.0.0", "systemctl restart berth-privd-core"] {
                assert!(refusal.message.contains(part), "{refusal}");
            }
        }
    }

    #[tokio::test]
    async fn only_the_expected_account_is_believed() {
        let root = tempfile::tempdir().unwrap();
        let paths = paths(root.path());
        serve(paths.privd_core_socket(), 100);
        let client = PrivdClient::served_by(paths.clone(), me() + 1);
        let refusal = client
            .call(CoreRequest::UnitStates.into())
            .await
            .unwrap_err();
        assert_eq!(refusal.kind, RefusalKind::Io);
        assert!(refusal.message.contains("served by"), "{refusal}");

        std::fs::remove_file(paths.privd_core_socket()).unwrap();
        let client = PrivdClient::served_by(paths, me());
        client
            .call(CoreRequest::UnitStates.into())
            .await
            .unwrap_err();
    }
}
