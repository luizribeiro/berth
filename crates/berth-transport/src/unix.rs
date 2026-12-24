use std::{io, path::Path, path::PathBuf, sync::Arc};

use async_trait::async_trait;
use berth_fleet_core::NodeAddr;
use tokio::net::UnixListener;

use crate::{Connection, DialError, Dialer, Incoming, Listener};

/// Accepts local clients and identifies them by their kernel credentials.
pub struct UnixTransport {
    listener: UnixListener,
}

impl UnixTransport {
    /// Replaces a stale socket, but never one that something still answers on.
    pub fn bind(_path: &Path, _mode: u32) -> io::Result<Self> {
        todo!()
    }

    pub fn from_listener(listener: UnixListener) -> Self {
        Self { listener }
    }
}

#[async_trait]
impl Listener for UnixTransport {
    async fn accept(&self) -> Option<Incoming> {
        let _ = &self.listener;
        todo!()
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
        todo!()
    }
}
