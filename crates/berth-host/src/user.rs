use std::io;

use async_trait::async_trait;
use berth_hostfx::{Executor, HostError, Paths, Systemctl, prepare_user, storage_roots};
use berth_privd_proto::{HostRequest, HostResult};
use berth_types::VmId;
use tokio::net::UnixStream;

use crate::{HostEffects, local::Local, peer};

/// User mode: runs the executor in this process, as the user.
pub struct UserEffects {
    local: Local<Systemctl>,
}

impl UserEffects {
    pub fn new(executor: Executor<Systemctl>) -> Result<Self, HostError> {
        prepare_user(executor.paths())?;
        let roots = storage_roots(executor.paths())?;
        Ok(Self {
            local: Local::new(executor.with_storage_roots(roots)),
        })
    }
}

#[async_trait]
impl HostEffects for UserEffects {
    async fn call(&self, request: HostRequest) -> HostResult {
        self.local.call(request).await
    }

    async fn connect_ctl(&self, vm: VmId) -> io::Result<UnixStream> {
        peer::connect_ctl(self.paths(), &vm).await
    }

    fn paths(&self) -> &Paths {
        self.local.executor().paths()
    }
}
