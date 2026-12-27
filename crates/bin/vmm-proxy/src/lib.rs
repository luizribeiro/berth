//! Stands between one VMM and berthd, as the VM's own account. Everything that the VMM or the guest
//! writes is parsed here, and berthd gets typed frames and streams.

mod agent;
mod clock;
mod console;
#[cfg(target_os = "macos")]
mod darwin;
mod guest;
mod hints;
mod hub;
#[cfg(target_os = "macos")]
pub mod hvf;
mod native;
mod session;
mod sockets;
mod tasks;
#[cfg(test)]
mod tests;
#[cfg(target_os = "macos")]
pub mod vz;

use std::{
    io,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Context;
use berth_agent_proto::GUEST_API_PORT;
use berth_backend_qemu::QemuTranslate;
use berth_host::ctl::split;
use berth_hostfx::{Paths, StartRecord, read_launch, read_start};
use berth_lower::{ControlPlan, Lower, NativePlan, RuntimeView, native_plan};
use berth_privd_proto::SocketFile;
use berth_translate::{CodecIn, CodecOut, NativePlanOf, Translate};
use berth_types::{Epoch, VmId};
use berth_vmm_proto::{CloseReason, FromBackend, MAX_TEXT, clean};
use tokio::{
    net::UnixStream,
    sync::watch,
    time::{sleep, timeout},
};

use crate::{
    clock::Clock,
    hub::{End, Hub, Site},
};

/// berthd and berth-vmctl may connect. Who they are is checked for each connection.
const CONTROL_MODE: u32 = 0o660;
const PRIVATE_MODE: u32 = 0o600;
const LOOK: Duration = Duration::from_millis(50);
/// How often to look for another run after one that cannot be served.
const LOOK_AGAIN: Duration = Duration::from_secs(1);
/// For a client to say hello before it is told that it came for nothing.
const GOODBYE: Duration = Duration::from_secs(1);

/// Serves the VM until `stop` becomes true. Calls `ready` once clients can connect.
pub async fn serve(
    paths: Paths,
    vm: VmId,
    stop: watch::Receiver<bool>,
    ready: impl FnOnce(),
) -> anyhow::Result<()> {
    serve_runs(paths, vm, stop, ready, run).await
}

/// `run` serves one run of the VM.
async fn serve_runs(
    paths: Paths,
    vm: VmId,
    mut stop: watch::Receiver<bool>,
    ready: impl FnOnce(),
    run: impl AsyncFn(&Site, StartRecord, Option<UnixStream>) -> anyhow::Result<End>,
) -> anyhow::Result<()> {
    let control = paths.control_socket(&vm);
    let base = paths.vm_socket(&vm, SocketFile::VsockBase);
    let guest = format!("{}_{GUEST_API_PORT}", base.display());
    let site = Site {
        control: bind(&control, CONTROL_MODE)?,
        guest: Some(bind(guest.as_ref(), PRIVATE_MODE)?),
        clock: Clock::start(),
        stop: stop.clone(),
        paths,
        vm,
    };
    ready();
    let mut last = None;
    let mut waiting = None;
    loop {
        let start = tokio::select! {
            _ = stop.wait_for(|stop| *stop) => return Ok(()),
            start = next_start(&site, last) => start,
        };
        last = Some(start);
        let error = match run(&site, start, waiting.take()).await {
            Ok(End::Restarted { client }) => {
                waiting = client;
                continue;
            }
            Ok(End::Stopped) => return Ok(()),
            Err(error) => error,
        };
        // Whoever wrote it has to write another one, and starts the VM again for that.
        tracing::error!(?error, "cannot serve this run of the VM");
        waiting = tokio::select! {
            _ = stop.wait_for(|stop| *stop) => return Ok(()),
            client = turn_away(&site, start, &error) => client,
        };
    }
}

/// Tells clients why nobody serves them, until the VM is started again. Returns one that came after
/// that.
async fn turn_away(site: &Site, failed: StartRecord, error: &anyhow::Error) -> Option<UnixStream> {
    let reason = clean(
        &format!("cannot serve this run of the VM: {error:#}"),
        MAX_TEXT,
    );
    loop {
        let client = tokio::select! {
            client = site.control.accept() => match client {
                Ok((client, _)) => Some(client),
                Err(error) => {
                    tracing::warn!(%error, "cannot accept a connection");
                    sleep(LOOK_AGAIN).await;
                    None
                }
            },
            () = sleep(LOOK_AGAIN) => None,
        };
        if start_after(site, Some(failed)).is_some() {
            return client;
        }
        if let Some(client) = client {
            tokio::spawn(timeout(
                GOODBYE,
                refuse(client, CloseReason::Io(reason.clone())),
            ));
        }
    }
}

async fn refuse(client: UnixStream, reason: CloseReason) {
    let (mut reader, mut writer) = split(client);
    // A client that is still sending would not get the answer.
    if reader.read().await.is_ok() {
        let _ = writer.write(&FromBackend::Closing { reason }).await;
    }
}

fn bind(path: &std::path::Path, mode: u32) -> anyhow::Result<tokio::net::UnixListener> {
    sockets::bind(path, mode).with_context(|| format!("listening on {}", path.display()))
}

/// The run that the launcher recorded, once it is another one than `last`.
async fn next_start(site: &Site, last: Option<StartRecord>) -> StartRecord {
    loop {
        if let Some(start) = start_after(site, last) {
            return start;
        }
        sleep(LOOK).await;
    }
}

fn start_after(site: &Site, last: Option<StartRecord>) -> Option<StartRecord> {
    match read_start(&site.paths, &site.vm) {
        Ok(start) => start.filter(|start| Some(*start) != last),
        Err(error) => {
            tracing::warn!(%error, "cannot read which run of the VM this is");
            None
        }
    }
}

async fn run(site: &Site, start: StartRecord, waiting: Option<UnixStream>) -> anyhow::Result<End> {
    let launch = read_launch(&site.paths, &site.vm, start.generation)?
        .with_context(|| format!("generation {} is gone", start.generation))?;
    tracing::info!(incarnation = %start.incarnation, backend = launch.backend, "serving the VM");
    match launch.backend.as_str() {
        <QemuTranslate as Translate>::L::ID => {
            let plan = native_plan::<<QemuTranslate as Translate>::L>(&launch)?;
            let control = plan.control();
            serve_backend::<QemuTranslate>(site, &plan, control, start, waiting).await
        }
        other => anyhow::bail!("this proxy cannot speak to the backend {other}"),
    }
}

async fn serve_backend<T>(
    site: &Site,
    plan: &NativePlanOf<T>,
    control: ControlPlan,
    start: StartRecord,
    waiting: Option<UnixStream>,
) -> anyhow::Result<End>
where
    T: Translate,
    T::Codec: Send,
    CodecIn<T>: Send,
    CodecOut<T>: Send,
{
    let runtime = RuntimeView {
        vm: site.vm,
        generation: start.generation,
        incarnation: start.incarnation,
        epoch: epoch()?,
    };
    Ok(Hub::<T>::run(site, plan, control, runtime, start, waiting, None).await)
}

/// Higher than any that an earlier proxy of this VM has used: a client does not attach a thousand
/// times a second.
fn epoch() -> anyhow::Result<Epoch> {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    Ok(Epoch(u64::try_from(since.as_millis())?))
}
