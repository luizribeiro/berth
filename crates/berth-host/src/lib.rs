//! The only two ways to change the host. Nothing above this crate knows which one is in use.
#![allow(clippy::todo)]

mod fake;
mod local;
mod peer;
mod privd_client;
mod user;
pub mod user_session;

use std::io;

use async_trait::async_trait;
use berth_hostfx::Paths;
use berth_privd_proto::{HostMode, HostRequest, HostResult};
use berth_types::VmId;
use tokio::net::UnixStream;

pub use fake::FakeEffects;
pub use privd_client::PrivdClient;
pub use user::UserEffects;

#[async_trait]
pub trait HostEffects: Send + Sync {
    async fn call(&self, request: HostRequest) -> HostResult;
    /// Connects to the VM's proxy and checks that it runs as the VM's account.
    async fn connect_ctl(&self, vm: VmId) -> io::Result<UnixStream>;
    fn paths(&self) -> &Paths;

    fn mode(&self) -> HostMode {
        self.paths().mode()
    }
}
