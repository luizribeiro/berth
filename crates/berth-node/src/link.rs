//! What the proxy of a VM is needed for, until there is a connection to it.

use berth_api::StopReason;
use berth_privd_proto::ExitRecord;
use berth_types::VmId;
use berth_vmm_proto::{Ack, BackendError, ExitInfo, StopCause, StopMode, VmmCommand};

use crate::Node;

impl Node {
    pub async fn command(&self, _vm: VmId, _command: VmmCommand) -> Result<Ack, BackendError> {
        Err(BackendError::control_lost())
    }
}

/// Why a run ended, as far as systemd saw it.
pub fn cause(exit: &ExitRecord, requested: bool) -> (StopReason, String) {
    let info = ExitInfo {
        code: exit.code,
        signal: exit.signal,
        oom: exit.oom,
    };
    explain(&info.explain(&[]), requested)
}

fn explain(cause: &StopCause, requested: bool) -> (StopReason, String) {
    let (reason, detail) = match cause {
        StopCause::GuestPoweroff | StopCause::Indistinguishable(_) if requested => (
            StopReason::Requested,
            "the VM was asked to stop, and did".into(),
        ),
        StopCause::GuestPoweroff => (StopReason::Guest, "the guest shut itself down".into()),
        StopCause::GuestReset => (StopReason::Guest, "the guest restarted".into()),
        StopCause::Indistinguishable(_) => (
            StopReason::Guest,
            "the VMM ended without an error, probably because the guest shut down".into(),
        ),
        StopCause::GuestPanic { info } => (
            StopReason::GuestPanic,
            info.clone()
                .unwrap_or_else(|| "the guest's kernel panicked".into()),
        ),
        StopCause::HostRequested {
            mode: StopMode::Acpi,
        } => (
            StopReason::Requested,
            "the VM was asked to stop, and did".into(),
        ),
        StopCause::HostRequested { .. } => (StopReason::Forced, "the VMM was told to quit".into()),
        StopCause::Killed { signal } if requested => {
            (StopReason::Forced, format!("signal {signal} ended the VMM"))
        }
        StopCause::Killed { signal } => (
            StopReason::Crashed,
            format!("signal {signal} ended the VMM, and nobody here sent it"),
        ),
        StopCause::VmmCrashed { code, signal } => (
            StopReason::Crashed,
            match (code, signal) {
                (Some(code), _) => format!("the VMM exited with status {code}"),
                (_, Some(signal)) => format!("signal {signal} ended the VMM"),
                _ => "the VMM crashed".into(),
            },
        ),
        StopCause::WatchdogFired => (
            StopReason::Crashed,
            "the guest hung, and its watchdog ended it".into(),
        ),
        StopCause::OomKilled => (StopReason::OutOfMemory, "the host ran out of memory".into()),
        StopCause::LaunchFailed { stage } => (
            StopReason::LaunchFailed,
            format!("the start failed in the stage {stage:?}").to_lowercase(),
        ),
        StopCause::HostShutdown => (StopReason::HostShutdown, "the host went down".into()),
        StopCause::VmmFault { detail } => (
            StopReason::Crashed,
            detail
                .clone()
                .unwrap_or_else(|| "the VMM found an error in itself".into()),
        ),
        StopCause::SidecarExited { role } => (StopReason::Crashed, format!("{role} ended")),
        _ => (StopReason::Unknown, "nobody knows why the VM ended".into()),
    };
    (reason, detail)
}
