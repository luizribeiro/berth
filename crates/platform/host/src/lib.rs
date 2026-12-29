//! The only two ways to change the host. Nothing above this crate knows which one is in use.

mod backend_args;
pub mod ctl;
mod encrypt;
mod fake;
mod local;
mod looks;
mod peer;
mod privd_client;
mod user;
pub mod user_session;

use std::io;

use async_trait::async_trait;
use roost_hostfx::Paths;
pub use roost_hostfx::{Backend, BackendSelection};
use roost_privd_proto::{HostMode, HostRefusal, HostRequest, HostResult};
use roost_types::VmId;
use tokio::net::UnixStream;
pub use zeroize::Zeroizing;

pub use backend_args::BackendArgs;
pub use fake::{Archiver, FakeEffects};
pub use privd_client::PrivdClient;
pub use user::UserEffects;

#[async_trait]
pub trait HostEffects: Send + Sync {
    async fn call(&self, request: HostRequest) -> HostResult;
    /// Connects to the VM's proxy and checks that it runs as the VM's account.
    async fn connect_ctl(&self, vm: VmId) -> io::Result<UnixStream>;
    /// A portable move requires a supervised archive helper and boot fences even after a crash.
    fn supports_portable_archive(&self) -> bool {
        false
    }
    /// Backups additionally need the key helper installed beside the daemon.
    fn supports_mac_backup(&self) -> bool {
        false
    }

    /// Connects to the program that [`CoreRequest::Archive`] started, and checks the same.
    ///
    /// [`CoreRequest::Archive`]: roost_privd_proto::CoreRequest::Archive
    async fn connect_archive(&self, vm: VmId) -> io::Result<UnixStream> {
        let _ = vm;
        Err(io::ErrorKind::Unsupported.into())
    }
    /// Runs roost-archive as roostd itself, for keys and for what roostd must not be able to read
    /// again. Returns what it prints.
    async fn encrypt(&self, args: &[&str], input: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
        encrypt::run(args, input).await
    }
    fn paths(&self) -> &Paths;

    /// roostd ends. Undoes what only it needed.
    async fn release(&self) -> Result<(), HostRefusal> {
        Ok(())
    }

    fn mode(&self) -> HostMode {
        self.paths().mode()
    }
}

/// The smallest launch that roost-hostfx accepts.
#[cfg(test)]
fn test_launch(vm: VmId, runtime: roost_types::RuntimeId) -> roost_privd_proto::RenderedLaunch {
    use roost_privd_proto::{
        BundleProgram, LAUNCH_VERSION, LaunchLimits, LaunchProcess, LaunchStop, ProcessRole,
        RenderedLaunch,
    };
    use roost_types::{Blake3, Generation, MiB, Millis};

    RenderedLaunch {
        v: LAUNCH_VERSION,
        vm,
        generation: Generation(1),
        runtime,
        vmm: LaunchProcess {
            role: ProcessRole::Vmm,
            program: BundleProgram::Qemu,
            argv: Vec::new(),
        },
        sidecars: Vec::new(),
        net: None,
        resources: Vec::new(),
        limits: LaunchLimits {
            memory_max: MiB(512),
            tasks_max: 64,
            nofile: 256,
            cpu_weight: 100,
        },
        bringup_timeout: Millis(1_000),
        stop: LaunchStop {
            acpi: true,
            agent: true,
            graceful: Millis(1_000),
            quit_grace: Millis(1_000),
        },
        backend: "fake".into(),
        native_digest: Blake3::of(b""),
    }
}
