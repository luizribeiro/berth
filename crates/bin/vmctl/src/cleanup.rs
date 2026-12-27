use std::time::{SystemTime, UNIX_EPOCH};

use berth_hostfx::{
    Env, Paths, ProcessEnv, exit_from_systemd, finish_run, read_start, take_stop_note,
};
use berth_types::{UnixMillis, VmId};

/// Stays root, because only root may write the record. Nothing that it reads comes from the VM.
pub fn run(paths: &Paths, vm: VmId) -> anyhow::Result<()> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let now = UnixMillis(u64::try_from(now.as_millis())?);
    record(paths, &vm, &ProcessEnv, now)
}

fn record(paths: &Paths, vm: &VmId, env: &dyn Env, now: UnixMillis) -> anyhow::Result<()> {
    // Without it the launcher gave up before there was a run to speak of.
    let Some(start) = read_start(paths, vm)? else {
        return Ok(());
    };
    let var = |name| {
        let value = env.var(name).unwrap_or_default();
        value.to_string_lossy().into_owned()
    };
    let exit = exit_from_systemd(
        start.incarnation,
        &var("SERVICE_RESULT"),
        &var("EXIT_CODE"),
        &var("EXIT_STATUS"),
        now,
        take_stop_note(paths, vm),
    );
    finish_run(paths, vm, &exit)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use berth_hostfx::{StartRecord, StopNote, read_exit, write_start};
    use berth_privd_proto::{HostMode, StopStep};
    use berth_types::{Generation, Incarnation};

    use super::*;

    fn exit(result: &str, code: &str, status: &str) -> BTreeMap<String, String> {
        let vars = [
            ("SERVICE_RESULT", result),
            ("EXIT_CODE", code),
            ("EXIT_STATUS", status),
        ];
        let owned = |(name, value): (&str, &str)| (name.to_owned(), value.to_owned());
        vars.into_iter().map(owned).collect()
    }

    #[test]
    fn a_launch_that_never_got_to_run_does_not_rewrite_the_last_exit() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::new(HostMode::System, None, &BTreeMap::new())
            .unwrap()
            .under(root.path());
        let vm = VmId::new(UnixMillis(1), [1; 10]);
        let killed = exit("signal", "killed", "KILL");
        record(&paths, &vm, &killed, UnixMillis(5)).unwrap();
        assert!(!paths.vm_runtime(&vm).exists());

        std::fs::create_dir_all(paths.vm_record(&vm)).unwrap();
        let start = |n| StartRecord {
            incarnation: Incarnation::new(UnixMillis(2), [n; 10]),
            generation: Generation(1),
        };
        write_start(&paths, &vm, &start(1)).unwrap();
        record(&paths, &vm, &killed, UnixMillis(6)).unwrap();
        let failed = exit("exit-code", "exited", "1");
        record(&paths, &vm, &failed, UnixMillis(7)).unwrap();
        let last = read_exit(&paths, &vm).unwrap().unwrap();
        assert_eq!((last.signal, last.at), (Some(9), UnixMillis(6)));

        write_start(&paths, &vm, &start(2)).unwrap();
        record(&paths, &vm, &failed, UnixMillis(8)).unwrap();
        let last = read_exit(&paths, &vm).unwrap().unwrap();
        assert_eq!((last.code, last.at), (Some(1), UnixMillis(8)));
    }

    #[test]
    fn the_last_step_of_a_stop_is_kept_with_the_exit() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::new(HostMode::System, None, &BTreeMap::new())
            .unwrap()
            .under(root.path());
        let vm = VmId::new(UnixMillis(1), [1; 10]);
        std::fs::create_dir_all(paths.vm_record(&vm)).unwrap();
        let ended = exit("success", "exited", "0");
        let mut runs = 0;
        let mut end = |noted: &dyn Fn()| {
            runs += 1;
            let start = StartRecord {
                incarnation: Incarnation::new(UnixMillis(2), [runs; 10]),
                generation: Generation(1),
            };
            write_start(&paths, &vm, &start).unwrap();
            noted();
            record(&paths, &vm, &ended, UnixMillis(6)).unwrap();
            read_exit(&paths, &vm).unwrap().unwrap().stop
        };
        let stop = |steps: &[StopStep]| {
            let mut note = StopNote::open(&paths, &vm).unwrap();
            for step in steps {
                note.note(*step).unwrap();
            }
        };
        let climbed = [StopStep::Asked, StopStep::GaveUp, StopStep::Kill];
        assert_eq!(end(&|| stop(&[StopStep::Quit])), Some(StopStep::Quit));
        assert_eq!(end(&|| stop(&climbed[..1])), Some(StopStep::Asked));
        assert_eq!(end(&|| stop(&climbed[..2])), Some(StopStep::GaveUp));
        assert_eq!(end(&|| stop(&climbed)), Some(StopStep::Kill));
        assert_eq!(end(&|| ()), None, "the last one was for another run");
        let forged = || {
            let path = paths.vm_record(&vm).join("stopping");
            std::fs::write(path, "asked".repeat(1_000)).unwrap();
        };
        assert_eq!(end(&forged), None);
    }
}
