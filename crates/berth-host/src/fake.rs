use std::{io, sync::Mutex};

use async_trait::async_trait;
use berth_hostfx::Paths;
use berth_privd_proto::{HostMode, HostRequest, HostResult};
use berth_types::VmId;
use tokio::net::UnixStream;

use crate::HostEffects;

/// Keeps units and volumes in memory. For tests and `--backend fake`.
pub struct FakeEffects {
    paths: Paths,
    requests: Mutex<Vec<HostRequest>>,
}

impl FakeEffects {
    pub fn new(paths: Paths) -> Self {
        Self {
            paths,
            requests: Mutex::new(Vec::new()),
        }
    }

    /// Everything that was asked for, in order.
    pub fn requests(&self) -> Vec<HostRequest> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl HostEffects for FakeEffects {
    async fn call(&self, _request: HostRequest) -> HostResult {
        todo!()
    }

    async fn connect_ctl(&self, _vm: VmId) -> io::Result<UnixStream> {
        todo!()
    }

    fn paths(&self) -> &Paths {
        &self.paths
    }

    fn mode(&self) -> HostMode {
        HostMode::User
    }
}
