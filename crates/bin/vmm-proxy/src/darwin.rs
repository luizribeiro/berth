use std::{
    fs::File,
    os::unix::process::ExitStatusExt,
    process::ExitStatus,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use berth_hostfx::{
    Paths, StartRecord, darwin::startup, finish_run, read_stop_request, stop_of_run, write_start,
};
use berth_privd_proto::{BundleProgram, ExitRecord, LaunchStop, RenderedLaunch, StopStep};
use berth_types::{Incarnation, Millis, UnixMillis, VmId};
use berth_vmm_proto::StopMode;
use tokio::{
    process::Child,
    time::{sleep, timeout},
};

use crate::{LOOK, clock::Clock};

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

async fn grace_period(paths: &Paths, vm: VmId, mut until: Millis) -> StopStep {
    let clock = Clock::start();
    let mut step = StopStep::GaveUp;
    loop {
        let left = until.saturating_sub(clock.now());
        if left == Millis(0) {
            return step;
        }
        // SIGTERM can coalesce. The stop record is authoritative even during a pending QMP call.
        sleep(LOOK.min(Duration::from_millis(left.0))).await;
        if let Ok(Some(grace)) = read_stop_request(paths, &vm) {
            let sooner = clock.now().saturating_add(grace);
            if sooner < until {
                until = sooner;
                step = StopStep::Quit;
            }
        }
    }
}

pub(crate) async fn stop_child(
    child: &mut Child,
    paths: &Paths,
    vm: VmId,
    request: impl AsyncFn(StopMode, Millis) -> anyhow::Result<()>,
) -> anyhow::Result<(ExitStatus, Option<StopStep>)> {
    let stop = stop_policy(paths, vm)?;
    let wait = async |child: &mut Child, mode, budget| {
        tokio::select! {
            biased;
            status = child.wait() => return anyhow::Ok(status?),
            result = request(mode, budget) => result?,
        }
        Ok(child.wait().await?)
    };
    let mut step = StopStep::Quit;
    if stop.acpi && stop.graceful != Millis(0) {
        step = tokio::select! {
            biased;
            status = wait(child, StopMode::Acpi, stop.graceful) => {
                return Ok((status?, Some(StopStep::Asked)));
            }
            step = grace_period(paths, vm, stop.graceful) => step,
        };
    }
    let quit = wait(child, StopMode::Quit, stop.quit_grace);
    if let Ok(status) = timeout(Duration::from_millis(stop.quit_grace.0), quit).await {
        return Ok((status?, Some(step)));
    }
    child.start_kill()?;
    Ok((child.wait().await?, Some(StopStep::Kill)))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, fs};

    use berth_privd_proto::HostMode;
    use tokio::time::Instant;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn another_stop_only_shortens_the_time_left_from_now() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::new(HostMode::System, None, &BTreeMap::new())
            .unwrap()
            .under(root.path());
        let vm = VmId::new(UnixMillis(1), [1; 10]);
        fs::create_dir_all(paths.vm_record(&vm)).unwrap();
        let request = paths.vm_record(&vm).join("stop");
        for (grace, end, step) in [
            (0, 1000, StopStep::Quit),
            (700, 1700, StopStep::Quit),
            (2500, 3000, StopStep::GaveUp),
        ] {
            fs::write(&request, "3000").unwrap();
            let change = async {
                sleep(Duration::from_secs(1)).await;
                fs::write(&request, grace.to_string()).unwrap();
                sleep(Duration::from_millis(200)).await;
                fs::write(&request, "60000").unwrap();
                sleep(Duration::from_millis(200)).await;
                fs::remove_file(&request).unwrap();
            };
            let check = async {
                let start = Instant::now();
                assert_eq!(grace_period(&paths, vm, Millis(3000)).await, step);
                let elapsed = start.elapsed().as_millis();
                assert!((end..end + 100).contains(&elapsed), "{elapsed}");
            };
            tokio::join!(change, check);
        }
    }
}
