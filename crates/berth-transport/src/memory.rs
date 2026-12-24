use std::{collections::BTreeMap, sync::Arc, sync::Mutex};

use async_trait::async_trait;
use berth_fleet_core::NodeAddr;
use berth_types::NodeId;
use tokio::sync::mpsc;

use crate::{Connection, DialError, Dialer, Incoming, Listener};

/// Connects nodes inside one process, for tests of everything above the transport.
#[derive(Clone, Default)]
pub struct MemoryTransport {
    nodes: Arc<Mutex<BTreeMap<NodeId, mpsc::Sender<Incoming>>>>,
}

impl MemoryTransport {
    pub fn listen(&self, _node: NodeId) -> Arc<dyn Listener> {
        let _ = &self.nodes;
        todo!()
    }

    /// Makes a node unreachable, as if it lost power.
    pub fn disconnect(&self, _node: &NodeId) {
        todo!()
    }
}

#[async_trait]
impl Dialer for MemoryTransport {
    async fn dial(&self, _to: &NodeAddr) -> Result<Arc<dyn Connection>, DialError> {
        todo!()
    }
}
