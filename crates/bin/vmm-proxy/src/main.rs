use std::io::IsTerminal;

#[cfg(target_os = "macos")]
mod probe;

use anyhow::Context;
#[cfg(target_os = "macos")]
use roost_hostfx::Backend;
use roost_hostfx::{Paths, ProcessEnv};
use roost_types::VmId;
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::watch,
};

/// Usage: `roost-vmm-proxy <vm>`. The environment says where the VM's files are, as for roostd.
fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .without_time()
        .init();
    let mut args = std::env::args().skip(1).peekable();
    #[cfg(target_os = "macos")]
    if args.next_if(|arg| arg == "probe-vz").is_some() {
        anyhow::ensure!(args.next().is_none(), "probe-vz takes no arguments");
        return probe::vz();
    }
    #[cfg(target_os = "macos")]
    let exec = args.next_if(|arg| arg == "hvf-exec").is_some();
    #[cfg(target_os = "macos")]
    let backend = args.peek().and_then(|arg| Backend::of_runner(arg));
    #[cfg(target_os = "macos")]
    if backend.is_some() {
        args.next();
    }
    let vm: VmId = args
        .next()
        .context("the first argument must be the id of a VM")?
        .parse()
        .context("the first argument must be the id of a VM")?;
    let paths = Paths::from_env(&ProcessEnv)?;
    #[cfg(target_os = "macos")]
    if exec {
        return roost_vmm_proxy::hvf::exec(&paths, vm, args);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        #[cfg(target_os = "macos")]
        match backend {
            Some(Backend::Vz) => return roost_vmm_proxy::vz::run(paths, vm).await,
            Some(Backend::Qemu) => return roost_vmm_proxy::hvf::run(paths, vm).await,
            Some(other @ (Backend::CloudHypervisor | Backend::Fake)) => {
                anyhow::bail!("the proxy cannot run {other} under launchd")
            }
            None => {}
        }
        let (stop, stopped) = watch::channel(false);
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::spawn(async move {
            terminate.recv().await;
            stop.send_replace(true);
        });
        roost_vmm_proxy::serve(paths, vm, stopped, || {
            if let Err(error) = sd_notify::notify(&[sd_notify::NotifyState::Ready]) {
                tracing::warn!(%error, "cannot tell systemd that the proxy is ready");
            }
        })
        .await
    })
}
