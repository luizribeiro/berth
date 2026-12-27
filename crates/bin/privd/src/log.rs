//! One line for each request and one for its outcome. They go to the journal, which berthd can add
//! to but not change.

use std::fmt;

use berth_privd_proto::{
    ArchiveKind, CoreRequest, HostRequest, HostResult, StorageRequest, UnitVerb, VolumeOp,
};

/// How the journal ranks a line, from the prefix that systemd understands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Warning,
    Info,
    /// Requests that change nothing. berthd repeats them all the time.
    Debug,
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Warning => "<4>",
            Self::Info => "<6>",
            Self::Debug => "<7>",
        })
    }
}

pub trait Log: Send + Sync {
    fn line(&self, level: Level, text: &str);
}

/// Standard error, which systemd connects to the journal.
pub struct Journal;

impl Log for Journal {
    fn line(&self, level: Level, text: &str) {
        eprintln!("{level}{text}");
    }
}

pub fn level(request: &HostRequest) -> Level {
    match request {
        HostRequest::Core(
            CoreRequest::Hello { .. }
            | CoreRequest::Facts
            | CoreRequest::UnitStates
            | CoreRequest::ExitRecord { .. }
            | CoreRequest::ConsoleLog { .. }
            | CoreRequest::Applied { .. },
        )
        | HostRequest::Storage(
            StorageRequest::Hello { .. }
            | StorageRequest::CheckPool { .. }
            | StorageRequest::Volume(VolumeOp::Usage { .. }),
        ) => Level::Debug,
        _ => Level::Info,
    }
}

/// Says what a request would change, but not the content of a seed, which can hold passwords.
pub fn describe(request: &HostRequest) -> String {
    match request {
        HostRequest::Core(request) => describe_core(request),
        HostRequest::Storage(request) => describe_storage(request),
    }
}

fn describe_core(request: &CoreRequest) -> String {
    match request {
        CoreRequest::Hello { proto } => format!("hello proto={proto}"),
        CoreRequest::Facts => "facts".into(),
        CoreRequest::AllocateUid { vm } => format!("allocate-uid vm={vm}"),
        CoreRequest::Apply { launch, autostart } => {
            let autostart = autostart.map_or_else(|| "no".into(), |a| a.order.to_string());
            format!(
                "apply vm={} generation={} runtime={} autostart={autostart}",
                launch.vm, launch.generation, launch.runtime
            )
        }
        CoreRequest::Unit { vm, verb } => match verb {
            UnitVerb::Start => format!("start vm={vm}"),
            UnitVerb::Stop { graceful } => format!("stop vm={vm} graceful-ms={graceful}"),
            UnitVerb::Kill => format!("kill vm={vm}"),
            UnitVerb::ResetFailed => format!("reset-failed vm={vm}"),
        },
        CoreRequest::UnitStates => "unit-states".into(),
        CoreRequest::ExitRecord { vm } => format!("exit-record vm={vm}"),
        CoreRequest::ConsoleLog { vm, before } => format!("console-log vm={vm} before={before}"),
        CoreRequest::Applied { vm } => format!("applied vm={vm}"),
        CoreRequest::Relay { run } => format!("relay run={run}"),
        CoreRequest::Forget { vm } => format!("forget vm={vm}"),
        CoreRequest::SetAutostart { vm, autostart } => {
            let autostart = autostart.map_or_else(|| "no".into(), |a| a.order.to_string());
            format!("set-autostart vm={vm} autostart={autostart}")
        }
        CoreRequest::BlockMove { vm, operation } => {
            format!("block-move vm={vm} operation={operation}")
        }
        CoreRequest::RetireMove { vm, operation } => {
            format!("retire-move vm={vm} operation={operation}")
        }
        CoreRequest::ReleaseMove { vm, operation } => {
            format!("release-move vm={vm} operation={operation}")
        }
        CoreRequest::SetShutdownLimit { limit } => format!("set-shutdown-limit ms={limit}"),
        CoreRequest::SetMemoryLimit { limit } => {
            let limit = limit.map_or_else(|| "none".into(), |limit| limit.to_string());
            format!("set-memory-limit mib={limit}")
        }
        CoreRequest::Archive { vm, job } => {
            let what = match job.kind {
                ArchiveKind::Read => "read",
                ArchiveKind::Write => "write",
            };
            format!("archive vm={vm} {what} volumes={}", job.volumes.len())
        }
    }
}

fn describe_storage(request: &StorageRequest) -> String {
    match request {
        StorageRequest::Hello { proto } => format!("hello proto={proto}"),
        StorageRequest::PutPool { pool, path } => {
            // The path is any text that berthd sent.
            format!("put-pool pool={} path={path:?}", pool.0)
        }
        StorageRequest::CheckPool { pool, path } => {
            format!("check-pool pool={} path={path:?}", pool.0)
        }
        StorageRequest::DropPool { pool } => format!("drop-pool pool={}", pool.0),
        StorageRequest::Volume(op) => describe_volume(op),
        StorageRequest::AdmitImage(image) => format!(
            "admit-image pool={} staged={} sha256={}",
            image.pool.0, image.staged, image.sha256
        ),
        StorageRequest::RemoveImage { pool, digest } => {
            format!("remove-image pool={} sha256={digest}", pool.0)
        }
    }
}

fn describe_volume(op: &VolumeOp) -> String {
    match op {
        VolumeOp::CreateOverlay {
            id,
            vm,
            pool,
            base,
            size,
        } => format!(
            "create-overlay volume={id} vm={vm} pool={} base={base} gib={size}",
            pool.0
        ),
        VolumeOp::CreateBlank { id, vm, pool, size } => {
            let vm = vm.map_or_else(|| "none".into(), |vm| vm.to_string());
            format!(
                "create-blank volume={id} vm={vm} pool={} gib={size}",
                pool.0
            )
        }
        VolumeOp::CreateNvram { id, vm, pool } => {
            format!("create-nvram volume={id} vm={vm} pool={}", pool.0)
        }
        VolumeOp::CreateVzNvram { id, vm, pool } => {
            format!("create-vz-nvram volume={id} vm={vm} pool={}", pool.0)
        }
        VolumeOp::Materialize {
            id,
            vm,
            pool,
            base,
            size,
        } => format!(
            "materialize volume={id} vm={vm} pool={} base={base} gib={size}",
            pool.0
        ),
        VolumeOp::WriteSeed { id, vm, pool, iso } => format!(
            "write-seed volume={id} vm={vm} pool={} bytes={}",
            pool.0,
            iso.len()
        ),
        VolumeOp::Copy { from, id, vm, pool } => {
            format!("copy from={from} volume={id} vm={vm} pool={}", pool.0)
        }
        VolumeOp::Grow { id, size } => format!("grow volume={id} gib={size}"),
        VolumeOp::Attach { id, vm } => format!("attach volume={id} vm={vm}"),
        VolumeOp::Detach { id, vm } => format!("detach volume={id} vm={vm}"),
        VolumeOp::Remove { id } => format!("remove volume={id}"),
        VolumeOp::Usage { pool } => format!("usage pool={}", pool.0),
    }
}

/// A refusal can quote what berthd sent, so it is escaped to stay on its line.
pub fn outcome(level: Level, result: &HostResult) -> (Level, String) {
    match result {
        Ok(_) => (level, "done".into()),
        Err(refusal) => (
            Level::Warning,
            format!(
                "refused {:?}: {}",
                refusal.kind,
                refusal.message.escape_debug()
            ),
        ),
    }
}
