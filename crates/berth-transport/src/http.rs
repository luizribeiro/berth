//! HTTP/1.1 over the streams of any transport.

use std::{
    error::Error,
    io,
    pin::{Pin, pin},
    task::{Context, Poll, ready},
    time::Duration,
};

use berth_types::Sha256;
use bytes::Bytes;
use http::{Request, Response};
use hyper::{
    body::{Body, Frame, Incoming as ReceivedBody, SizeHint},
    client, server,
    service::{Service, service_fn},
};
use hyper_util::rt::{TokioIo, TokioTimer};
use sha2::Digest as _;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    task::JoinSet,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use crate::{BoxIo, Incoming, Listener};

type BoxError = Box<dyn Error + Send + Sync>;

/// The most a request or status line and its headers may take together.
pub const MAX_HEAD: usize = 64 << 10;

/// The stream of a request whose answer may come before all of it was sent. The server hangs up
/// after that, so no more can be written, and only reading tells whether there is an answer.
struct ReadsOn {
    io: BoxIo,
    hung_up: bool,
}

impl AsyncRead for ReadsOn {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buffer)
    }
}

impl AsyncWrite for ReadsOn {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        if !self.hung_up {
            let written = ready!(Pin::new(&mut self.io).poll_write(cx, data));
            if written.is_ok() {
                return Poll::Ready(written);
            }
            self.hung_up = true;
        }
        // Whoever waits for the answer is woken by it, or by the end of the stream.
        Poll::Pending
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.hung_up {
            return Poll::Pending;
        }
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// Sends one request over a stream of its own. Dropping the reply or its body ends the stream.
///
/// A server that refuses a request need not read all of it. The reply says so then, although the
/// rest could not be sent.
pub async fn send<B>(io: BoxIo, request: Request<B>) -> hyper::Result<Response<ReceivedBody>>
where
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<BoxError>,
{
    let hung_up = false;
    exchange(Box::new(ReadsOn { io, hung_up }), request).await
}

/// Like [`send`], for a request without a body. The stream may be used for something else later.
pub(crate) async fn exchange<B>(
    io: BoxIo,
    request: Request<B>,
) -> hyper::Result<Response<ReceivedBody>>
where
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<BoxError>,
{
    let (mut sender, connection) = client::conn::http1::Builder::new()
        .max_buf_size(MAX_HEAD)
        .handshake(TokioIo::new(io))
        .await?;
    tokio::spawn(async move {
        if let Err(error) = connection.with_upgrades().await {
            tracing::debug!(%error, "a request ended early");
        }
    });
    sender.send_request(request).await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerLimits {
    /// How long a peer may take to send the head of a request.
    pub head_timeout: Duration,
    /// More connections than this wait in the listener. Streams that were upgraded do not count.
    pub connections: usize,
    /// How long the requests that still run go on once the server is told to end. Their clients
    /// decide how long some of them take.
    pub last_requests: Duration,
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            head_timeout: Duration::from_secs(10),
            connections: 1024,
            last_requests: Duration::from_secs(10),
        }
    }
}

/// Serves what the listener accepts until it closes or `shutdown` resolves, then waits a while for
/// the requests that are still running. Dropping the future drops them.
///
/// Every request has the [`PeerIdentity`](crate::PeerIdentity) of its stream as an extension.
pub async fn serve<S, B>(
    listener: &dyn Listener,
    service: S,
    limits: ServerLimits,
    shutdown: impl Future<Output = ()>,
) where
    S: Service<Request<ReceivedBody>, Response = Response<B>> + Clone + Send + Sync + 'static,
    S::Future: Send,
    S::Error: Into<BoxError>,
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<BoxError>,
{
    let stop = CancellationToken::new();
    let mut connections = JoinSet::new();
    let mut shutdown = pin!(shutdown);
    loop {
        tokio::select! {
            () = &mut shutdown => break,
            Some(_) = connections.join_next() => {}
            incoming = listener.accept(), if connections.len() < limits.connections => {
                let Some(incoming) = incoming else { break };
                let (service, stop) = (service.clone(), stop.clone());
                connections.spawn(async move {
                    serve_stream(incoming, service, limits, stop.cancelled()).await;
                });
            }
        }
    }
    stop.cancel();
    let ended = async { while connections.join_next().await.is_some() {} };
    if timeout(limits.last_requests, ended).await.is_err() {
        tracing::debug!("cutting off the requests that still run");
    }
}

/// Serves one stream. After `shutdown` it finishes the running request and takes no other.
pub async fn serve_stream<S, B>(
    incoming: Incoming,
    service: S,
    limits: ServerLimits,
    shutdown: impl Future<Output = ()>,
) where
    S: Service<Request<ReceivedBody>, Response = Response<B>>,
    S::Future: Send + 'static,
    S::Error: Into<BoxError>,
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<BoxError>,
{
    let Incoming { io, peer } = incoming;
    let service = service_fn(move |mut request: Request<ReceivedBody>| {
        request.extensions_mut().insert(peer);
        service.call(request)
    });
    let connection = server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(limits.head_timeout)
        .max_buf_size(MAX_HEAD)
        .serve_connection(TokioIo::new(io), service)
        .with_upgrades();
    let mut connection = pin!(connection);
    let result = tokio::select! {
        result = &mut connection => result,
        () = shutdown => {
            connection.as_mut().graceful_shutdown();
            connection.await
        }
    };
    if let Err(error) = result {
        tracing::debug!(%error, ?peer, "a connection ended early");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the body does not match its digest")]
pub struct DigestMismatch;

/// A body whose end is an error unless everything before it had the expected digest. Whoever reads
/// it must act only after a clean end.
pub struct DigestBody<B> {
    inner: B,
    hasher: Option<sha2::Sha256>,
    expected: Sha256,
}

impl<B> DigestBody<B> {
    pub fn new(inner: B, expected: Sha256) -> Self {
        Self {
            inner,
            hasher: Some(sha2::Sha256::default()),
            expected,
        }
    }
}

impl<B> Body for DigestBody<B>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: Into<BoxError>,
{
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = &mut *self;
        let Some(hasher) = &mut this.hasher else {
            return Poll::Ready(None);
        };
        Poll::Ready(match ready!(Pin::new(&mut this.inner).poll_frame(cx)) {
            Some(Ok(frame)) => {
                if let Some(data) = frame.data_ref() {
                    hasher.update(data);
                }
                Some(Ok(frame))
            }
            Some(Err(error)) => {
                this.hasher = None;
                Some(Err(error.into()))
            }
            None => {
                let digest = this.hasher.take().map(|hasher| hasher.finalize().into());
                (digest != Some(*this.expected.as_bytes())).then(|| Err(DigestMismatch.into()))
            }
        })
    }

    /// Never skips the check at the end.
    fn is_end_stream(&self) -> bool {
        self.hasher.is_none()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use std::{convert::Infallible, sync::Arc};

    use futures_util::{StreamExt, stream};
    use http_body_util::{BodyExt, Empty, Full, StreamBody};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt, duplex, join},
        sync::{Notify, oneshot},
        task::yield_now,
    };

    use super::*;
    use crate::{
        Dialer, MemoryTransport, PeerIdentity,
        testing::{addr, node},
    };

    const SOON: Duration = Duration::from_secs(5);

    async fn open(transport: &MemoryTransport) -> BoxIo {
        let connection = transport.dial(&addr(1)).await.unwrap();
        connection.open().await.unwrap()
    }

    async fn echo(request: Request<ReceivedBody>) -> Result<Response<Full<Bytes>>, Infallible> {
        let peer = format!("{:?}", request.extensions().get::<PeerIdentity>().unwrap());
        let body = request.into_body().collect().await.unwrap().to_bytes();
        let reply = Response::builder().header("peer", peer);
        Ok(reply.body(Full::new(body)).unwrap())
    }

    fn start(transport: &MemoryTransport, limits: ServerLimits) -> oneshot::Sender<()> {
        let listener = transport.listen(node(1));
        let (stop, stopped) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let shutdown = async { drop(stopped.await) };
            serve(&*listener, service_fn(echo), limits, shutdown).await;
        });
        stop
    }

    fn post(body: &'static str) -> Request<Full<Bytes>> {
        let request = Request::post("/").header("host", "berth");
        request.body(Full::from(body)).unwrap()
    }

    #[tokio::test]
    async fn requests_are_served_and_know_their_peer() {
        let transport = MemoryTransport::default();
        let _stop = start(&transport, ServerLimits::default());
        let reply = send(open(&transport).await, post("hello")).await.unwrap();
        assert_eq!(reply.headers()["peer"], "Memory");
        let body = reply.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body, "hello");
    }

    #[tokio::test]
    async fn an_answer_counts_also_if_the_server_did_not_wait_for_the_request() {
        const REFUSED: &[u8] = b"HTTP/1.1 403 Forbidden\r\ncontent-length: 2\r\n\r\nno";
        for answer in [REFUSED, b""] {
            let (reader, mut answers) = duplex(256);
            let (writer, mut requests) = duplex(256);
            let server = async move {
                requests.read_exact(&mut [0; 256]).await.unwrap();
                drop(requests);
                // The client finds out that it cannot write before there is something to read.
                yield_now().await;
                answers.write_all(answer).await.unwrap();
            };
            let body = Full::new(Bytes::from(vec![0; 1 << 20]));
            let request = Request::post("/").header("host", "berth");
            let client = Box::new(join(reader, writer));
            let request = send(client, request.body(body).unwrap());
            let reply = async { tokio::join!(server, request).1 };
            let reply = timeout(SOON, reply).await.unwrap();
            if answer.is_empty() {
                assert!(reply.unwrap_err().is_incomplete_message());
                continue;
            }
            let reply = reply.unwrap();
            assert_eq!(reply.status(), 403);
            assert_eq!(reply.into_body().collect().await.unwrap().to_bytes(), "no");
        }
    }

    #[tokio::test]
    async fn a_slow_head_ends_the_stream_and_frees_its_slot() {
        let transport = MemoryTransport::default();
        let limits = ServerLimits {
            head_timeout: Duration::from_millis(50),
            connections: 1,
            ..ServerLimits::default()
        };
        let _stop = start(&transport, limits);
        let mut slow = open(&transport).await;
        slow.write_all(b"GET / HTTP/1.1\r\nhost:").await.unwrap();
        let reply = send(open(&transport).await, post("next"));
        assert!(timeout(SOON, reply).await.unwrap().is_ok());
        timeout(SOON, slow.read_to_end(&mut Vec::new()))
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn an_oversized_head_is_refused() {
        let transport = MemoryTransport::default();
        let _stop = start(&transport, ServerLimits::default());
        let request = Request::get("/")
            .header("host", "berth")
            .header("big", "x".repeat(MAX_HEAD))
            .body(Empty::<Bytes>::new())
            .unwrap();
        // The server may also hang up while the head is still being sent.
        if let Ok(reply) = send(open(&transport).await, request).await {
            assert_eq!(reply.status(), 431);
        }
    }

    #[tokio::test]
    async fn shutdown_waits_for_the_request_that_is_running() {
        let transport = MemoryTransport::default();
        let listener = transport.listen(node(1));
        let (arrived, finish) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let service = {
            let (arrived, finish) = (arrived.clone(), finish.clone());
            service_fn(move |_| {
                let (arrived, finish) = (arrived.clone(), finish.clone());
                async move {
                    arrived.notify_one();
                    finish.notified().await;
                    Ok::<_, Infallible>(Response::new(Empty::<Bytes>::new()))
                }
            })
        };
        let (stop, stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let shutdown = async { drop(stopped.await) };
            serve(&*listener, service, ServerLimits::default(), shutdown).await;
        });
        let reply = tokio::spawn(send(open(&transport).await, post("")));
        arrived.notified().await;
        stop.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!server.is_finished());
        finish.notify_one();
        assert!(reply.await.unwrap().is_ok());
        timeout(SOON, server).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn shutdown_does_not_wait_for_an_answer_without_an_end() {
        let transport = MemoryTransport::default();
        let listener = transport.listen(node(1));
        let service = service_fn(async |_| {
            let first = async { Ok::<_, Infallible>(Frame::data(Bytes::from("first"))) };
            let endless = stream::once(first).chain(stream::pending());
            Ok::<_, Infallible>(Response::new(StreamBody::new(Box::pin(endless))))
        });
        let limits = ServerLimits {
            last_requests: Duration::from_millis(50),
            ..ServerLimits::default()
        };
        let (stop, stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let shutdown = async { drop(stopped.await) };
            serve(&*listener, service, limits, shutdown).await;
        });
        let reply = send(open(&transport).await, post("")).await.unwrap();
        let mut body = reply.into_body();
        assert!(body.frame().await.unwrap().is_ok());
        stop.send(()).unwrap();
        timeout(SOON, server).await.unwrap().unwrap();
        assert!(body.frame().await.unwrap().is_err());
    }

    #[tokio::test]
    async fn giving_up_on_a_reply_ends_the_stream() {
        let transport = MemoryTransport::default();
        let listener = transport.listen(node(1));
        let request = tokio::spawn(send(open(&transport).await, post("")));
        let mut server = listener.accept().await.unwrap().io;
        server.read_u8().await.unwrap();
        request.abort();
        timeout(SOON, server.read_to_end(&mut Vec::new()))
            .await
            .unwrap()
            .unwrap();
    }

    fn chunks(
        parts: &[&'static str],
    ) -> StreamBody<impl stream::Stream<Item = Result<Frame<Bytes>, Infallible>> + use<>> {
        let parts: Vec<_> = parts
            .iter()
            .map(|part| Ok(Frame::data(Bytes::from_static(part.as_bytes()))))
            .collect();
        StreamBody::new(stream::iter(parts))
    }

    #[tokio::test]
    async fn a_body_ends_cleanly_only_when_its_digest_matches() {
        let digest = Sha256::of(b"one two");
        let good = DigestBody::new(chunks(&["one", " ", "two"]), digest);
        assert_eq!(good.collect().await.unwrap().to_bytes(), "one two");
        for parts in [&["one", "two"][..], &["one two", "!"], &["one "], &[]] {
            let error = DigestBody::new(chunks(parts), digest).collect().await;
            assert!(error.unwrap_err().is::<DigestMismatch>(), "{parts:?}");
        }
    }

    #[tokio::test]
    async fn the_check_is_not_skipped_when_the_length_is_known() {
        let mut body = DigestBody::new(Full::from("evil"), Sha256::of(b"good"));
        assert!(body.frame().await.unwrap().is_ok());
        assert!(!body.is_end_stream());
        assert!(body.frame().await.unwrap().is_err());
        assert!(body.frame().await.is_none());
        assert!(body.is_end_stream());
    }
}
