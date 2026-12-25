//! `rec/`: what is known about the current run of a VM. Only the launcher, before it gives up its
//! privileges, `berth-vmctl cleanup` and the executor write here, so root may read it.

use berth_privd_proto::{ExitRecord, HostRefusal, RefusalKind};
use berth_types::{Generation, Incarnation, Millis, UnixMillis, VmId};

use crate::{HostError, Paths, files};

const MODE: u32 = 0o644;

/// Which run of the VM this is, and what it was started from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartRecord {
    pub incarnation: Incarnation,
    pub generation: Generation,
}

pub fn write_start(paths: &Paths, vm: &VmId, record: &StartRecord) -> Result<(), HostError> {
    let directory = paths.vm_record(vm);
    let incarnation = format!("{}\n", record.incarnation);
    let generation = format!("{}\n", record.generation);
    files::write_atomic(&directory.join("generation"), generation.as_bytes(), MODE)?;
    files::write_atomic(&directory.join("incarnation"), incarnation.as_bytes(), MODE)
}

/// `None` before the first start since the host booted.
pub fn read_start(paths: &Paths, vm: &VmId) -> Result<Option<StartRecord>, HostError> {
    let directory = paths.vm_record(vm);
    let Some(incarnation) = files::read_text(&directory.join("incarnation"))? else {
        return Ok(None);
    };
    let Some(generation) = files::read_text(&directory.join("generation"))? else {
        return Ok(None);
    };
    let damaged = || HostError::Invalid(format!("the start record of VM {vm} is damaged"));
    Ok(Some(StartRecord {
        incarnation: incarnation.trim_end().parse().map_err(|_| damaged())?,
        generation: Generation(generation.trim_end().parse().map_err(|_| damaged())?),
    }))
}

pub fn write_exit(paths: &Paths, vm: &VmId, record: &ExitRecord) -> Result<(), HostError> {
    let bytes = postcard::to_stdvec(record)
        .map_err(|error| HostError::Invalid(format!("exit record: {error}")))?;
    files::write_atomic(&paths.vm_record(vm).join("exit.bin"), &bytes, MODE)
}

/// Keeps the first record of a run. A later one belongs to a launch that failed before it became a
/// run of its own.
pub fn finish_run(paths: &Paths, vm: &VmId, record: &ExitRecord) -> Result<(), HostError> {
    write_stop_request(paths, vm, None)?;
    let last = read_exit(paths, vm)?;
    if last.is_some_and(|last| last.incarnation == record.incarnation) {
        return Ok(());
    }
    write_exit(paths, vm, record)
}

pub fn read_exit(paths: &Paths, vm: &VmId) -> Result<Option<ExitRecord>, HostError> {
    files::read(&paths.vm_record(vm).join("exit.bin"))?
        .map(|bytes| {
            postcard::from_bytes(&bytes)
                .map_err(|_| HostError::Invalid(format!("the exit record of VM {vm} is damaged")))
        })
        .transpose()
}

/// How long the guest may take, when somebody asked for less than the VM's own limit.
/// `berth-vmctl stop` reads it, because systemd passes no arguments to a stop.
pub fn read_stop_request(paths: &Paths, vm: &VmId) -> Result<Option<Millis>, HostError> {
    let text = files::read_text(&paths.vm_record(vm).join("stop"))?;
    Ok(text.and_then(|text| text.trim_end().parse().ok().map(Millis)))
}

pub(crate) fn write_stop_request(
    paths: &Paths,
    vm: &VmId,
    graceful: Option<Millis>,
) -> Result<(), HostError> {
    let path = paths.vm_record(vm).join("stop");
    match graceful {
        Some(graceful) if paths.vm_record(vm).is_dir() => {
            files::write_atomic(&path, format!("{graceful}\n").as_bytes(), MODE)
        }
        _ => files::remove_file(&path).map(|_| ()),
    }
}

/// Reads `$SERVICE_RESULT`, `$EXIT_CODE` and `$EXIT_STATUS` as systemd gives them to `ExecStopPost`.
pub fn exit_from_systemd(
    incarnation: Incarnation,
    result: &str,
    code: &str,
    status: &str,
    at: UnixMillis,
) -> ExitRecord {
    ExitRecord {
        incarnation,
        code: (code == "exited").then(|| status.parse().ok()).flatten(),
        signal: matches!(code, "killed" | "dumped")
            .then(|| signal_number(status))
            .flatten(),
        oom: result == "oom-kill",
        at,
    }
}

fn signal_number(name: &str) -> Option<i32> {
    use rustix::process::Signal;
    let signal = match name {
        "HUP" => Signal::HUP,
        "INT" => Signal::INT,
        "QUIT" => Signal::QUIT,
        "ILL" => Signal::ILL,
        "TRAP" => Signal::TRAP,
        "ABRT" => Signal::ABORT,
        "BUS" => Signal::BUS,
        "FPE" => Signal::FPE,
        "KILL" => Signal::KILL,
        "USR1" => Signal::USR1,
        "SEGV" => Signal::SEGV,
        "USR2" => Signal::USR2,
        "PIPE" => Signal::PIPE,
        "ALRM" => Signal::ALARM,
        "TERM" => Signal::TERM,
        "XCPU" => Signal::XCPU,
        "XFSZ" => Signal::XFSZ,
        "SYS" => Signal::SYS,
        other => return other.parse().ok(),
    };
    Some(signal.as_raw())
}

/// For requests that need a run to refer to.
pub(crate) fn not_started(vm: &VmId) -> HostRefusal {
    HostRefusal::new(
        RefusalKind::Missing,
        format!("VM {vm} has no applied generation"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systemd_says_how_a_vmm_ended() {
        let incarnation = Incarnation::new(UnixMillis(1), [0; 10]);
        let read = |result, code, status| {
            let record = exit_from_systemd(incarnation, result, code, status, UnixMillis(2));
            (record.code, record.signal, record.oom)
        };
        assert_eq!(read("success", "exited", "0"), (Some(0), None, false));
        assert_eq!(read("exit-code", "exited", "78"), (Some(78), None, false));
        assert_eq!(read("signal", "killed", "SEGV"), (None, Some(11), false));
        assert_eq!(read("core-dump", "dumped", "ABRT"), (None, Some(6), false));
        assert_eq!(read("oom-kill", "killed", "KILL"), (None, Some(9), true));
        // The launcher never ran.
        assert_eq!(read("resources", "", ""), (None, None, false));
    }
}
