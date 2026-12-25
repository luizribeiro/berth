use std::{
    collections::BTreeMap,
    io,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll},
};

use async_trait::async_trait;
use berth_fleet_core::NodeAddr;
use berth_types::NodeId;
use tokio::{
    io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf, duplex},
    sync::{Mutex as AsyncMutex, mpsc},
};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use crate::{BoxIo, Connection, DialError, Dialer, Incoming, Listener, PathInfo, PeerIdentity};

const STREAM_BUFFER: usize = 64 << 10;
const BACKLOG: usize = 64;

/// Connects nodes inside one process, for tests of everything above the transport.
#[derive(Clone, Default)]
pub struct MemoryTransport {
    nodes: Arc<Mutex<BTreeMap<NodeId, Node>>>,
}

#[derive(Clone)]
struct Node {
    incoming: mpsc::Sender<Incoming>,
    lost: CancellationToken,
}

impl MemoryTransport {
    /// Makes the node reachable, also again after [`Self::disconnect`].
    pub fn listen(&self, node: NodeId) -> Arc<dyn Listener> {
        let (sender, incoming) = mpsc::channel(BACKLOG);
        let lost = CancellationToken::new();
        let replaced = self.lock().insert(
            node,
            Node {
                incoming: sender,
                lost: lost.clone(),
            },
        );
        if let Some(replaced) = replaced {
            replaced.lost.cancel();
        }
        Arc::new(MemoryListener {
            incoming: AsyncMutex::new(incoming),
            lost,
        })
    }

    /// Makes a node unreachable and cuts its open streams in both directions, as if it lost power.
    pub fn disconnect(&self, node: &NodeId) {
        if let Some(node) = self.lock().remove(node) {
            node.lost.cancel();
        }
    }

    /// A dialer whose streams arrive as if they came from `peer`.
    pub fn dialer(&self, peer: PeerIdentity) -> Arc<dyn Dialer> {
        Arc::new(MemoryDialer {
            transport: self.clone(),
            peer,
        })
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<NodeId, Node>> {
        self.nodes.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl Dialer for MemoryTransport {
    async fn dial(&self, to: &NodeAddr) -> Result<Arc<dyn Connection>, DialError> {
        self.dialer(PeerIdentity::Memory).dial(to).await
    }
}

struct MemoryDialer {
    transport: MemoryTransport,
    peer: PeerIdentity,
}

#[async_trait]
impl Dialer for MemoryDialer {
    async fn dial(&self, to: &NodeAddr) -> Result<Arc<dyn Connection>, DialError> {
        let nodes = self.transport.lock();
        let node = nodes.get(&to.node).cloned();
        let node = node.ok_or_else(|| DialError::Unreachable(to.node.to_string()))?;
        let own = self.peer.node().and_then(|own| nodes.get(&own));
        Ok(Arc::new(MemoryConnection {
            cuts: [
                node.lost.clone(),
                own.map_or_else(CancellationToken::new, |own| own.lost.clone()),
            ],
            incoming: node.incoming,
            as_peer: self.peer,
        }))
    }
}

struct MemoryConnection {
    incoming: mpsc::Sender<Incoming>,
    /// Of the node that was dialed and of the one that dials.
    cuts: Cuts,
    as_peer: PeerIdentity,
}

#[async_trait]
impl Connection for MemoryConnection {
    fn peer(&self) -> &PeerIdentity {
        &PeerIdentity::Memory
    }

    async fn open(&self) -> io::Result<BoxIo> {
        if self.cuts.iter().any(CancellationToken::is_cancelled) {
            return Err(io::ErrorKind::ConnectionReset.into());
        }
        let (ours, theirs) = duplex(STREAM_BUFFER);
        let incoming = Incoming {
            io: Box::new(CuttableStream::new(theirs, &self.cuts)),
            peer: self.as_peer,
        };
        self.incoming
            .send(incoming)
            .await
            .map_err(|_| io::ErrorKind::ConnectionRefused)?;
        Ok(Box::new(CuttableStream::new(ours, &self.cuts)))
    }

    fn path(&self) -> PathInfo {
        PathInfo::Local
    }
}

struct MemoryListener {
    incoming: AsyncMutex<mpsc::Receiver<Incoming>>,
    lost: CancellationToken,
}

#[async_trait]
impl Listener for MemoryListener {
    async fn accept(&self) -> Option<Incoming> {
        let mut incoming = self.incoming.lock().await;
        tokio::select! {
            biased;
            () = self.lost.cancelled() => None,
            next = incoming.recv() => next,
        }
    }
}

/// Each direction waits for the cut on its own, because they may be polled by different tasks.
struct CuttableStream {
    stream: DuplexStream,
    read_cut: Cut,
    write_cut: Cut,
}

type Cuts = [CancellationToken; 2];
type Cut = [Pin<Box<WaitForCancellationFutureOwned>>; 2];

impl CuttableStream {
    fn new(stream: DuplexStream, cuts: &Cuts) -> Self {
        let cut = || cuts.clone().map(|cut| Box::pin(cut.cancelled_owned()));
        Self {
            stream,
            read_cut: cut(),
            write_cut: cut(),
        }
    }
}

fn check(cut: &mut Cut, cx: &mut Context<'_>) -> io::Result<()> {
    // Each has to be polled, or it would not wake this task.
    let is_cut = cut.each_mut().map(|cut| cut.as_mut().poll(cx).is_ready());
    if is_cut.contains(&true) {
        return Err(io::ErrorKind::ConnectionReset.into());
    }
    Ok(())
}

impl AsyncRead for CuttableStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        check(&mut self.read_cut, cx)?;
        Pin::new(&mut self.stream).poll_read(cx, buffer)
    }
}

impl AsyncWrite for CuttableStream {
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

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::testing::{addr, node};

    async fn pair(transport: &MemoryTransport) -> (BoxIo, BoxIo) {
        let listener = transport.listen(node(1));
        let connection = transport.dial(&addr(1)).await.unwrap();
        let ours = connection.open().await.unwrap();
        (ours, listener.accept().await.unwrap().io)
    }

    #[tokio::test]
    async fn streams_reach_the_node_that_was_dialed() {
        let transport = MemoryTransport::default();
        let first = transport.listen(node(1));
        let _second = transport.listen(node(2));
        let connection = transport.dial(&addr(1)).await.unwrap();
        connection
            .open()
            .await
            .unwrap()
            .write_all(b"hello")
            .await
            .unwrap();
        let mut incoming = first.accept().await.unwrap();
        assert_eq!(incoming.peer, PeerIdentity::Memory);
        let mut text = String::new();
        incoming.io.read_to_string(&mut text).await.unwrap();
        assert_eq!(text, "hello");
    }

    #[tokio::test]
    async fn the_listener_sees_the_identity_the_dialer_was_given() {
        let transport = MemoryTransport::default();
        let listener = transport.listen(node(1));
        let peer = PeerIdentity::Endpoint {
            key: [7; 32],
            admitted: berth_fleet_core::Admitted::Node(node(2)),
        };
        let connection = transport.dialer(peer).dial(&addr(1)).await.unwrap();
        let _stream = connection.open().await.unwrap();
        let incoming = listener.accept().await.unwrap();
        assert_eq!(incoming.peer.node(), Some(node(2)));
    }

    #[tokio::test]
    async fn a_node_without_power_loses_the_streams_that_it_opened() {
        let transport = MemoryTransport::default();
        let there = transport.listen(node(1));
        let _here = transport.listen(node(2));
        let peer = PeerIdentity::Endpoint {
            key: [7; 32],
            admitted: berth_fleet_core::Admitted::Node(node(2)),
        };
        let connection = transport.dialer(peer).dial(&addr(1)).await.unwrap();
        let mut ours = connection.open().await.unwrap();
        let mut theirs = there.accept().await.unwrap().io;
        let answer = tokio::spawn(async move { ours.read_u8().await });
        tokio::task::yield_now().await;
        transport.disconnect(&node(2));
        assert!(theirs.write_all(b"late").await.is_err());
        assert!(answer.await.unwrap().is_err());
        assert!(connection.open().await.is_err());
    }

    #[tokio::test]
    async fn an_unknown_node_is_unreachable() {
        let transport = MemoryTransport::default();
        assert!(matches!(
            transport.dial(&addr(1)).await,
            Err(DialError::Unreachable(_))
        ));
    }

    #[tokio::test]
    async fn losing_a_node_cuts_its_streams_and_wakes_their_readers() {
        let transport = MemoryTransport::default();
        let (mut ours, theirs) = pair(&transport).await;
        let connection = transport.dial(&addr(1)).await.unwrap();
        let reader = tokio::spawn(async move { ours.read_u8().await });
        tokio::task::yield_now().await;

        transport.disconnect(&node(1));

        let error = reader.await.unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        assert!(connection.open().await.is_err());
        assert!(transport.dial(&addr(1)).await.is_err());
        drop(theirs);
    }

    #[tokio::test]
    async fn a_node_that_comes_back_is_reachable_again() {
        let transport = MemoryTransport::default();
        let before = transport.listen(node(1));
        transport.disconnect(&node(1));
        assert!(before.accept().await.is_none());
        let (mut ours, mut theirs) = pair(&transport).await;
        ours.write_all(b"x").await.unwrap();
        assert_eq!(theirs.read_u8().await.unwrap(), b'x');
    }
}
