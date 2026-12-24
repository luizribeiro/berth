use std::{io, sync::Arc};

use async_trait::async_trait;
use berth_hostfx::{Executor, Paths, Systemctl};
use berth_privd_proto::{HostMode, HostRequest, HostResult};
use berth_types::VmId;
use tokio::net::UnixStream;

use crate::HostEffects;

/// User mode: runs the executor in this process, as the user.
pub struct UserEffects {
    executor: Arc<Executor<Systemctl>>,
}

impl UserEffects {
    pub fn new(executor: Executor<Systemctl>) -> Self {
        Self {
            executor: Arc::new(executor),
        }
    }
}

#[async_trait]
impl HostEffects for UserEffects {
    async fn call(&self, _request: HostRequest) -> HostResult {
        todo!()
    }

    async fn connect_ctl(&self, _vm: VmId) -> io::Result<UnixStream> {
        todo!()
    }

    fn paths(&self) -> &Paths {
        self.executor.paths()
    }

    fn mode(&self) -> HostMode {
        HostMode::User
    }
}
