use std::io::IsTerminal;

use anyhow::Context;
use berth_hostfx::{Paths, ProcessEnv};
use berth_types::VmId;
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::watch,
};

/// Usage: `berth-vmm-proxy <vm>`. The environment says where the VM's files are, as for berthd.
fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .without_time()
        .init();
    let vm: VmId = std::env::args()
        .nth(1)
        .context("the first argument must be the id of a VM")?
        .parse()
        .context("the first argument must be the id of a VM")?;
    let paths = Paths::from_env(&ProcessEnv)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let (stop, stopped) = watch::channel(false);
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::spawn(async move {
            terminate.recv().await;
            stop.send_replace(true);
        });
        berth_vmm_proxy::serve(paths, vm, stopped, || {
            if let Err(error) = sd_notify::notify(&[sd_notify::NotifyState::Ready]) {
                tracing::warn!(%error, "cannot tell systemd that the proxy is ready");
            }
        })
        .await
    })
}
