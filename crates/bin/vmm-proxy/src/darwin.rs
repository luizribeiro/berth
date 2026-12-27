use std::{
    fs::File,
    os::unix::process::ExitStatusExt,
    process::ExitStatus,
    time::{SystemTime, UNIX_EPOCH},
};

use berth_hostfx::{
    Paths, StartRecord, darwin::startup, finish_run, read_stop_request, stop_of_run, write_start,
};
use berth_privd_proto::{BundleProgram, ExitRecord, LaunchStop, RenderedLaunch, StopStep};
use berth_types::{Incarnation, UnixMillis, VmId};

fn now() -> anyhow::Result<UnixMillis> {
    Ok(UnixMillis(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_millis()
            .try_into()?,
    ))
}

pub(crate) async fn run(
    paths: &Paths,
    vm: VmId,
    program: BundleProgram,
    guest: impl AsyncFnOnce(&RenderedLaunch, StartRecord, File, &File) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let startup = startup(paths, &vm, program)?;
    let start = StartRecord {
        incarnation: Incarnation::new(now()?, rand::random()),
        generation: startup.launch.generation,
    };
    write_start(paths, &vm, &start)?;
    let result = guest(
        &startup.launch,
        start,
        startup.lock,
        startup.lease.directory(),
    )
    .await;
    if result.is_err() {
        record(paths, vm, start, Some(1), None, None)?;
    }
    result
}

pub(crate) fn exited(
    paths: &Paths,
    vm: VmId,
    start: StartRecord,
    status: ExitStatus,
    stop: Option<StopStep>,
) -> anyhow::Result<()> {
    record(paths, vm, start, status.code(), status.signal(), stop)
}

fn record(
    paths: &Paths,
    vm: VmId,
    start: StartRecord,
    code: Option<i32>,
    signal: Option<i32>,
    stop: Option<StopStep>,
) -> anyhow::Result<()> {
    finish_run(
        paths,
        &vm,
        &ExitRecord {
            incarnation: start.incarnation,
            code,
            signal,
            oom: false,
            at: now()?,
            stop,
        },
    )?;
    Ok(())
}

pub(crate) fn stop_policy(paths: &Paths, vm: VmId) -> anyhow::Result<LaunchStop> {
    let mut policy = stop_of_run(paths, &vm);
    if let Some(grace) = read_stop_request(paths, &vm)? {
        policy.graceful = grace;
    }
    Ok(policy)
}
