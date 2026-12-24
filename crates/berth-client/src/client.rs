use std::{path::Path, sync::Arc, time::Duration};

use berth_api::{Op, Operation, PathParams, Payload, StreamChannel};
use berth_auth::Signer;
use berth_fleet_core::NodeAddr;
use berth_transport::{BoxIo, Dialer, PathInfo};
use berth_types::{Name, NodeId, VmRef};
use bytes::Bytes;
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::AsyncRead;
use tokio_tungstenite::WebSocketStream;

use crate::{ClientError, Context};

#[derive(Clone, Debug, Default)]
pub struct ConnectOptions {
    /// Never talk to a node directly.
    pub relay_only: bool,
    /// Ask this node instead of the first one that answers.
    pub node: Option<NodeId>,
    pub manager: Option<Name>,
    pub timeout: Option<Duration>,
}

/// Cheap to clone. Clones share connections.
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

struct Inner {
    dialer: Arc<dyn Dialer>,
    /// Absent on a Unix socket, where the kernel says who is calling.
    signer: Option<Arc<dyn Signer>>,
    context: Option<Context>,
    options: ConnectOptions,
}

/// A body of known length.
pub struct Upload<R: AsyncRead + Send + Unpin> {
    pub bytes: R,
    pub len: u64,
}

impl Client {
    pub async fn local(_socket: &Path) -> Result<Self, ClientError> {
        todo!()
    }

    pub async fn fleet(_context: &Context, _options: ConnectOptions) -> Result<Self, ClientError> {
        todo!()
    }

    /// Uses a transport the caller already has.
    pub fn with_dialer(
        dialer: Arc<dyn Dialer>,
        signer: Option<Arc<dyn Signer>>,
        context: Option<Context>,
        options: ConnectOptions,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                dialer,
                signer,
                context,
                options,
            }),
        }
    }

    pub fn context(&self) -> Option<&Context> {
        self.inner.context.as_ref()
    }

    pub fn options(&self) -> &ConnectOptions {
        &self.inner.options
    }

    /// Picks the node from the operation's scope, and signs the request for that node.
    pub async fn call<P, Q, B, R>(
        &self,
        _op: &Op<P, Q, B, R>,
        _path: P,
        _query: Q,
        _body: B,
    ) -> Result<R, ClientError>
    where
        P: PathParams,
        Q: Serialize,
        B: Payload + Serialize,
        R: Payload + DeserializeOwned,
    {
        let _ = (&self.inner.dialer, &self.inner.signer);
        todo!()
    }

    pub async fn upload<P, Q, R, S>(
        &self,
        _op: &Op<P, Q, berth_api::Bytes, R>,
        _path: P,
        _query: Q,
        _body: Upload<S>,
    ) -> Result<R, ClientError>
    where
        P: PathParams,
        Q: Serialize,
        R: Payload + DeserializeOwned,
        S: AsyncRead + Send + Unpin,
    {
        todo!()
    }

    pub async fn stream<P, Q>(
        &self,
        _op: &Op<P, Q, berth_api::NoBody, berth_api::Upgrade>,
        _path: P,
        _query: Q,
    ) -> Result<ApiStream, ClientError>
    where
        P: PathParams,
        Q: Serialize,
    {
        todo!()
    }

    pub async fn locate(&self, _vm: &VmRef, _project: &Name) -> Result<NodeAddr, ClientError> {
        todo!()
    }

    /// Returns the finished operation, whether it succeeded or not.
    pub async fn wait(
        &self,
        _operation: &Operation,
        _timeout: Duration,
    ) -> Result<Operation, ClientError> {
        todo!()
    }

    /// How this client reaches a node now, or `None` before the first request.
    pub fn path(&self, _node: &NodeId) -> Option<PathInfo> {
        todo!()
    }
}

/// A console, a command or a port in a guest.
pub struct ApiStream {
    socket: WebSocketStream<BoxIo>,
}

impl ApiStream {
    pub fn new(socket: WebSocketStream<BoxIo>) -> Self {
        Self { socket }
    }

    /// `None` once the other side has closed the stream.
    pub async fn recv(&mut self) -> Result<Option<(StreamChannel, Bytes)>, ClientError> {
        let _ = &self.socket;
        todo!()
    }

    pub async fn send(&mut self, _channel: StreamChannel, _data: Bytes) -> Result<(), ClientError> {
        todo!()
    }

    pub async fn close(self) -> Result<(), ClientError> {
        todo!()
    }
}
