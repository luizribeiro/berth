//! How long the VMs may hold up their host when it goes down. Each has a time of its own, but one
//! that may take an hour must not keep the machine from its owner for an hour.

use berth_types::{MAX_SHUTDOWN_SECONDS, Millis, SHUTDOWN_SECONDS, VmId};

use crate::{HostError, Paths, files, records, runtimes};

pub const MAX_SHUTDOWN: Millis = Millis(MAX_SHUTDOWN_SECONDS as u64 * 1000);
const SHUTDOWN: Millis = Millis(SHUTDOWN_SECONDS as u64 * 1000);

pub(crate) fn write_limit(paths: &Paths, limit: Millis) -> Result<(), HostError> {
    let text = format!("{limit}\n");
    files::write_if_changed(&paths.shutdown_limit(), text.as_bytes(), 0o644).map(|_| ())
}

fn read_limit(paths: &Paths) -> Result<Millis, HostError> {
    let path = paths.shutdown_limit();
    let Some(text) = files::read_text(&path)? else {
        return Ok(SHUTDOWN);
    };
    let limit = text.trim_end().parse().ok().map(Millis);
    limit.ok_or_else(|| HostError::Invalid(format!("{} is damaged", path.display())))
}

/// From now on no VM takes longer to stop than the limit, whether its stop begins now or has begun
/// already. Only for when the host goes down: nothing gives the VMs their own time back before their
/// next start. Tells of what went wrong.
pub fn limit_stops(paths: &Paths, mut report: impl FnMut(HostError)) -> Result<(), HostError> {
    let limit = read_limit(paths).unwrap_or_else(|error| {
        report(error);
        SHUTDOWN
    });
    for vm in files::entries::<VmId>(&paths.vms())? {
        // One damaged VM must not give the others all of their time.
        if let Err(error) = limit_stop(paths, &vm, limit) {
            report(error);
        }
    }
    Ok(())
}

fn limit_stop(paths: &Paths, vm: &VmId, limit: Millis) -> Result<(), HostError> {
    // A damaged file must not give the VM more time than an intact one.
    let asked = records::read_stop_request(paths, vm).ok().flatten();
    let graceful = asked.unwrap_or_else(|| runtimes::stop_of_run(paths, vm).graceful);
    if graceful > limit {
        records::write_stop_request(paths, vm, Some(limit))?;
    }
    Ok(())
}
