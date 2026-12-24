use std::io;

use async_trait::async_trait;
use berth_hostfx::Paths;
use berth_privd_proto::{HostMode, HostRequest, HostResult};
use berth_types::VmId;
use tokio::{net::UnixStream, sync::Mutex};

use crate::HostEffects;

/// System mode: sends the same requests to berth-privd, which checks them again.
pub struct PrivdClient {
    paths: Paths,
    connection: Mutex<Option<UnixStream>>,
}

impl PrivdClient {
    /// Connects on first use, and again after berth-privd restarts.
    pub fn new(paths: Paths) -> Self {
        Self {
            paths,
            connection: Mutex::new(None),
        }
    }
}

#[async_trait]
impl HostEffects for PrivdClient {
    async fn call(&self, _request: HostRequest) -> HostResult {
        let _ = &self.connection;
        todo!()
    }

    async fn connect_ctl(&self, _vm: VmId) -> io::Result<UnixStream> {
        todo!()
    }

    fn paths(&self) -> &Paths {
        &self.paths
    }

    fn mode(&self) -> HostMode {
        HostMode::System
    }
}
