//! Consoles, commands and ports of a guest: a WebSocket whose binary messages start with a
//! channel byte.

use berth_api::{MAX_MESSAGE, StreamChannel};
use bytes::{BufMut, Bytes, BytesMut};
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use http::{
    HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode,
    header::{CONNECTION, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_VERSION, UPGRADE},
};
use http_body_util::Empty;
use hyper::body::{Body, Incoming as ReceivedBody};
use hyper_util::rt::TokioIo;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        self, Message,
        error::ProtocolError,
        handshake::{client::generate_key, derive_accept_key},
        protocol::{CloseFrame, Role, WebSocketConfig, frame::coding::CloseCode},
    },
};

use crate::{BoxIo, http::exchange};

/// The most data one message can carry besides its channel byte.
pub const MAX_DATA: usize = MAX_MESSAGE - 1;
/// RFC 6455 allows 125 bytes in a control frame, two of which are the code.
const MAX_REASON: usize = 123;

#[derive(Debug, thiserror::Error)]
pub enum StreamError {
    /// Includes a permission that was withdrawn while the stream was open.
    #[error("the other side ended the stream: {0}")]
    Ended(String),
    #[error("the other side broke the stream protocol: {0}")]
    Protocol(String),
    #[error("the connection was lost: {0}")]
    Lost(String),
    #[error("a control message is larger than {MAX_DATA} bytes")]
    TooLarge,
}

impl From<tungstenite::Error> for StreamError {
    fn from(error: tungstenite::Error) -> Self {
        use tungstenite::Error as E;
        match error {
            E::Protocol(
                ProtocolError::ResetWithoutClosingHandshake | ProtocolError::SendAfterClosing,
            )
            | E::ConnectionClosed
            | E::AlreadyClosed
            | E::Io(_) => Self::Lost(error.to_string()),
            _ => Self::Protocol(error.to_string()),
        }
    }
}

/// Both directions of a stream. Split it to send and receive at the same time: when both sides
/// only send, neither makes progress.
pub struct ApiStream {
    sender: StreamSender,
    receiver: StreamReceiver,
}

pub struct StreamSender(SplitSink<WebSocketStream<BoxIo>, Message>);

pub struct StreamReceiver(SplitStream<WebSocketStream<BoxIo>>);

impl ApiStream {
    /// The side that asked for the upgrade.
    pub async fn client(io: BoxIo) -> Self {
        Self::new(io, Role::Client).await
    }

    /// The side that accepted it.
    pub async fn server(io: BoxIo) -> Self {
        Self::new(io, Role::Server).await
    }

    async fn new(io: BoxIo, role: Role) -> Self {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let socket = WebSocketStream::from_raw_socket(io, role, Some(config)).await;
        let (sender, receiver) = socket.split();
        Self {
            sender: StreamSender(sender),
            receiver: StreamReceiver(receiver),
        }
    }

    pub fn split(self) -> (StreamSender, StreamReceiver) {
        (self.sender, self.receiver)
    }

    /// See [`StreamReceiver::recv`].
    pub async fn recv(&mut self) -> Result<Option<(StreamChannel, Bytes)>, StreamError> {
        self.receiver.recv().await
    }

    /// See [`StreamSender::send`].
    pub async fn send(&mut self, channel: StreamChannel, data: Bytes) -> Result<(), StreamError> {
        self.sender.send(channel, data).await
    }

    pub async fn close(self) -> Result<(), StreamError> {
        self.sender.close().await
    }
}

impl StreamSender {
    /// Data larger than a message is split. A control message is not, because it is one document.
    pub async fn send(
        &mut self,
        channel: StreamChannel,
        mut data: Bytes,
    ) -> Result<(), StreamError> {
        if channel == StreamChannel::Control && data.len() > MAX_DATA {
            return Err(StreamError::TooLarge);
        }
        loop {
            let part = data.split_to(data.len().min(MAX_DATA));
            self.0.send(Message::Binary(encode(channel, &part))).await?;
            if data.is_empty() {
                return Ok(());
            }
        }
    }

    /// Ends the stream as finished.
    pub async fn close(self) -> Result<(), StreamError> {
        self.end(CloseCode::Normal, "").await
    }

    /// Ends the stream before it is finished. The other side sees the reason.
    pub async fn abort(self, reason: &str) -> Result<(), StreamError> {
        self.end(CloseCode::Policy, reason).await
    }

    async fn end(mut self, code: CloseCode, reason: &str) -> Result<(), StreamError> {
        let reason = &reason[..reason.floor_char_boundary(MAX_REASON)];
        let frame = CloseFrame {
            code,
            reason: reason.into(),
        };
        Ok(self.0.send(Message::Close(Some(frame))).await?)
    }
}

impl StreamReceiver {
    /// `None` once the other side has finished. A stream that breaks off is an error, so output
    /// that was cut short is never taken for all of it. Cancel safe.
    pub async fn recv(&mut self) -> Result<Option<(StreamChannel, Bytes)>, StreamError> {
        while let Some(message) = self.0.next().await {
            match message? {
                Message::Binary(message) => return decode(message).map(Some),
                Message::Text(_) => return Err(StreamError::Protocol("a text message".into())),
                Message::Close(None) => return Ok(None),
                Message::Close(Some(frame)) if frame.code == CloseCode::Normal => return Ok(None),
                Message::Close(Some(frame)) => {
                    return Err(StreamError::Ended(frame.reason.as_str().to_owned()));
                }
                Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
            }
        }
        Ok(None)
    }
}

fn encode(channel: StreamChannel, data: &[u8]) -> Bytes {
    let mut message = BytesMut::with_capacity(1 + data.len());
    message.put_u8(channel as u8);
    message.put_slice(data);
    message.freeze()
}

fn decode(mut message: Bytes) -> Result<(StreamChannel, Bytes), StreamError> {
    let channel = message
        .first()
        .and_then(|&byte| StreamChannel::from_byte(byte))
        .ok_or_else(|| StreamError::Protocol("a message without a known channel".into()))?;
    Ok((channel, message.split_off(1)))
}

const WEBSOCKET: HeaderValue = HeaderValue::from_static("websocket");
const VERSION: HeaderValue = HeaderValue::from_static("13");

/// The header that asks for a stream, and the only one of the handshake that a proof covers.
/// Whoever signs the request must add it first; [`request_upgrade`] adds the rest.
pub const UPGRADE_HEADER: (HeaderName, HeaderValue) = (UPGRADE, WEBSOCKET);

pub enum UpgradeReply {
    /// The raw stream, for [`ApiStream::client`] or to be copied elsewhere as it is.
    Accepted(BoxIo),
    Refused(Response<ReceivedBody>),
}

#[derive(Debug, thiserror::Error)]
pub enum UpgradeError {
    #[error(transparent)]
    Http(#[from] hyper::Error),
    #[error("the handshake is not valid: {0}")]
    Handshake(&'static str),
}

/// Sends the request and turns the stream into a WebSocket if the other side agrees.
pub async fn request_upgrade<B>(
    io: BoxIo,
    mut request: Request<B>,
) -> Result<UpgradeReply, UpgradeError>
where
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let key = generate_key();
    let headers = request.headers_mut();
    let (name, value) = UPGRADE_HEADER;
    headers.insert(name, value);
    headers.insert(CONNECTION, HeaderValue::from_static("upgrade"));
    headers.insert(SEC_WEBSOCKET_VERSION, VERSION);
    let key_value = HeaderValue::from_str(&key).map_err(|_| UpgradeError::Handshake("the key"))?;
    headers.insert(SEC_WEBSOCKET_KEY, key_value);
    let reply = exchange(io, request).await?;
    if reply.status() != StatusCode::SWITCHING_PROTOCOLS {
        return Ok(UpgradeReply::Refused(reply));
    }
    let accept = reply.headers().get(SEC_WEBSOCKET_ACCEPT);
    if accept.map(HeaderValue::as_bytes) != Some(derive_accept_key(key.as_bytes()).as_bytes()) {
        return Err(UpgradeError::Handshake("the reply is for another request"));
    }
    let upgraded = hyper::upgrade::on(reply).await?;
    Ok(UpgradeReply::Accepted(Box::new(TokioIo::new(upgraded))))
}

/// Answers a request for a stream. The future resolves once the reply has been sent.
pub fn accept_upgrade<B>(
    request: &mut Request<B>,
) -> Result<
    (
        Response<Empty<Bytes>>,
        impl Future<Output = hyper::Result<BoxIo>> + Send + use<B>,
    ),
    UpgradeError,
> {
    let headers = request.headers();
    if request.method() != Method::GET
        || !has_token(headers, &CONNECTION, "upgrade")
        || !has_token(headers, &UPGRADE, "websocket")
    {
        return Err(UpgradeError::Handshake("not a WebSocket request"));
    }
    if headers.get(SEC_WEBSOCKET_VERSION) != Some(&VERSION) {
        return Err(UpgradeError::Handshake("only version 13 is supported"));
    }
    let key = headers
        .get(SEC_WEBSOCKET_KEY)
        .ok_or(UpgradeError::Handshake("no key"))?;
    let accept = HeaderValue::from_str(&derive_accept_key(key.as_bytes()))
        .map_err(|_| UpgradeError::Handshake("the key"))?;
    let mut reply = Response::new(Empty::new());
    *reply.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let headers = reply.headers_mut();
    headers.insert(CONNECTION, HeaderValue::from_static("upgrade"));
    headers.insert(UPGRADE, WEBSOCKET);
    headers.insert(SEC_WEBSOCKET_ACCEPT, accept);
    let upgrade = hyper::upgrade::on(request);
    let io = async { Ok(Box::new(TokioIo::new(upgrade.await?)) as BoxIo) };
    Ok((reply, io))
}

fn has_token(headers: &HeaderMap, name: &HeaderName, token: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|value| value.trim().eq_ignore_ascii_case(token))
}

#[cfg(test)]
mod tests {
    use std::{convert::Infallible, sync::Arc, time::Duration};

    use hyper::service::service_fn;
    use proptest::prelude::*;
    use tokio::{io::duplex, sync::mpsc, time::timeout};

    use super::*;
    use crate::{
        Dialer, MemoryTransport, ServerLimits, send, serve,
        testing::{addr, node},
    };

    const SOON: Duration = Duration::from_secs(5);

    async fn pair() -> (ApiStream, ApiStream) {
        let (ours, theirs) = duplex(4096);
        tokio::join!(
            ApiStream::client(Box::new(ours)),
            ApiStream::server(Box::new(theirs))
        )
    }

    async fn raw_pair() -> (WebSocketStream<BoxIo>, ApiStream) {
        let (ours, theirs) = duplex(1 << 20);
        let ours: BoxIo = Box::new(ours);
        tokio::join!(
            WebSocketStream::from_raw_socket(ours, Role::Client, None),
            ApiStream::server(Box::new(theirs))
        )
    }

    #[tokio::test]
    async fn messages_keep_their_channel_and_order() {
        let (mut client, mut server) = pair().await;
        let sent = [
            (StreamChannel::Stdin, Bytes::from_static(b"ls\n")),
            (StreamChannel::Control, Bytes::from_static(b"{}")),
            (StreamChannel::Stdin, Bytes::new()),
        ];
        for (channel, data) in sent.clone() {
            client.send(channel, data).await.unwrap();
        }
        client.close().await.unwrap();
        for message in sent {
            assert_eq!(server.recv().await.unwrap(), Some(message));
        }
        assert_eq!(server.recv().await.unwrap(), None);
    }

    #[tokio::test]
    async fn both_sides_can_send_more_than_the_buffers_hold() {
        let (client, server) = pair().await;
        let data = Bytes::from(vec![7; 3 * MAX_MESSAGE]);
        let run = |stream: ApiStream, data: Bytes| async move {
            let (mut sender, mut receiver) = stream.split();
            let expected = data.len();
            let sending = async { sender.send(StreamChannel::Stdout, data).await.unwrap() };
            let receiving = async {
                let mut received = 0;
                while received < expected {
                    let (_, data) = receiver.recv().await.unwrap().unwrap();
                    assert!(data.len() <= MAX_DATA);
                    received += data.len();
                }
                received
            };
            tokio::join!(sending, receiving).1
        };
        let both = async { tokio::join!(run(client, data.clone()), run(server, data.clone())) };
        let received = timeout(SOON, both).await.unwrap();
        assert_eq!(received, (data.len(), data.len()));
    }

    #[tokio::test]
    async fn a_stream_that_breaks_off_is_not_a_clean_end() {
        let (client, mut server) = pair().await;
        drop(client);
        assert!(matches!(server.recv().await, Err(StreamError::Lost(_))));
    }

    #[tokio::test]
    async fn the_other_side_learns_why_a_stream_was_ended() {
        let (mut client, server) = pair().await;
        let reason = "é".repeat(MAX_REASON);
        server.split().0.abort(&reason).await.unwrap();
        let Err(StreamError::Ended(received)) = client.recv().await else {
            panic!("the stream did not end");
        };
        assert!(!received.is_empty() && reason.starts_with(&received));
    }

    #[tokio::test]
    async fn text_and_unknown_or_oversized_messages_are_errors() {
        for message in [
            Message::text("{}"),
            Message::binary(vec![]),
            Message::binary(vec![9, 1, 2]),
            Message::binary(vec![0; MAX_MESSAGE + 1]),
        ] {
            let (mut raw, mut server) = raw_pair().await;
            raw.send(message).await.unwrap();
            assert!(matches!(server.recv().await, Err(StreamError::Protocol(_))));
        }
        let (mut raw, mut server) = raw_pair().await;
        raw.send(Message::binary(vec![0; MAX_MESSAGE]))
            .await
            .unwrap();
        assert_eq!(server.recv().await.unwrap().unwrap().1.len(), MAX_DATA);
    }

    #[tokio::test]
    async fn an_oversized_control_message_is_not_sent() {
        let (mut client, _server) = pair().await;
        let data = Bytes::from(vec![b' '; MAX_DATA + 1]);
        let result = client.send(StreamChannel::Control, data).await;
        assert!(matches!(result, Err(StreamError::TooLarge)));
    }

    fn get() -> Request<Empty<Bytes>> {
        let request = Request::get("/v1/vms/x/console").header("host", "berth");
        request.body(Empty::new()).unwrap()
    }

    /// Echoes one message on every upgraded stream.
    async fn echo(
        mut request: Request<ReceivedBody>,
        done: mpsc::Sender<()>,
    ) -> Result<Response<Empty<Bytes>>, Infallible> {
        let Ok((reply, io)) = accept_upgrade(&mut request) else {
            let mut reply = Response::new(Empty::new());
            *reply.status_mut() = StatusCode::BAD_REQUEST;
            return Ok(reply);
        };
        tokio::spawn(async move {
            let mut stream = ApiStream::server(io.await.unwrap()).await;
            let (channel, data) = stream.recv().await.unwrap().unwrap();
            stream.send(channel, data).await.unwrap();
            stream.close().await.unwrap();
            done.send(()).await.unwrap();
        });
        Ok(reply)
    }

    #[tokio::test]
    async fn a_request_becomes_a_stream_over_the_http_glue() {
        let transport = MemoryTransport::default();
        let listener = transport.listen(node(1));
        let (done, mut finished) = mpsc::channel(1);
        tokio::spawn(async move {
            let service = service_fn(move |request| echo(request, done.clone()));
            let never = std::future::pending();
            serve(&*listener, service, ServerLimits::default(), never).await;
        });
        let connection: Arc<_> = transport.dial(&addr(1)).await.unwrap();

        let reply = request_upgrade(connection.open().await.unwrap(), get()).await;
        let UpgradeReply::Accepted(io) = reply.unwrap() else {
            panic!("refused");
        };
        let mut stream = ApiStream::client(io).await;
        let message = (StreamChannel::Stdin, Bytes::from_static(b"hi"));
        stream.send(message.0, message.1.clone()).await.unwrap();
        assert_eq!(stream.recv().await.unwrap(), Some(message));
        assert_eq!(stream.recv().await.unwrap(), None);
        timeout(SOON, finished.recv()).await.unwrap().unwrap();

        // Without the handshake the server answers as usual.
        let reply = send(connection.open().await.unwrap(), get()).await.unwrap();
        assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn upgrade_tokens_are_found_in_any_case_and_position() {
        let mut headers = HeaderMap::new();
        headers.append(CONNECTION, HeaderValue::from_static("keep-alive, Upgrade"));
        assert!(has_token(&headers, &CONNECTION, "upgrade"));
        assert!(!has_token(&headers, &CONNECTION, "up"));
        assert!(!has_token(&headers, &UPGRADE, "upgrade"));
    }

    proptest! {
        #[test]
        fn decoding_never_panics_and_reverses_encoding(bytes in proptest::collection::vec(any::<u8>(), 0..64)) {
            if let Ok((channel, data)) = decode(Bytes::from(bytes.clone())) {
                prop_assert_eq!(encode(channel, &data), bytes);
            }
        }
    }
}
