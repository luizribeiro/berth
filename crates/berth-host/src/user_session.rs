//! `berthd user`: runs berth from a user's own systemd, with nothing installed.

use std::{
    fmt::Write as _,
    io::{ErrorKind, Write},
    time::{Duration, Instant},
};

use anyhow::{Context, bail, ensure};
use berth_hostfx::{
    Executor, Paths, ProcessEnv, Programs, UnitManager, daemon_unit, relay_unit, remove_units,
    stop_of_run,
};
use berth_privd_proto::{ActiveState, CoreRequest, HostMode, HostReply, UnitState, UnitVerb};
use berth_types::{InstanceName, Millis};

use crate::user::install;

/// berthd has little to finish. A VM is given what its own limits say.
const PATIENCE: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(100);

#[derive(Debug, clap::Args)]
pub struct UserArgs {
    #[command(subcommand)]
    pub command: UserCommand,
}

#[derive(Debug, clap::Subcommand)]
pub enum UserCommand {
    /// Start berthd as a user unit.
    Up {
        #[arg(long, env = "BERTH_INSTANCE", default_value = "default")]
        instance: InstanceName,
    },
    /// Stop berthd. VMs keep running unless asked otherwise.
    Down {
        #[arg(long, env = "BERTH_INSTANCE", default_value = "default")]
        instance: InstanceName,
        #[arg(long)]
        stop_vms: bool,
        /// Remove everything that belongs to this instance, also its disks. Those in storage pools
        /// that have a path of their own stay there.
        #[arg(long)]
        purge: bool,
    },
    Status {
        #[arg(long, env = "BERTH_INSTANCE", default_value = "default")]
        instance: InstanceName,
    },
}

pub fn main(args: UserArgs) -> anyhow::Result<()> {
    let (UserCommand::Up { instance }
    | UserCommand::Down { instance, .. }
    | UserCommand::Status { instance }) = &args.command;
    let paths = Paths::new(HostMode::User, Some(instance), &ProcessEnv)?;
    let session = Session {
        executor: Executor::from_env(paths, &ProcessEnv)?,
    };
    let said = match args.command {
        UserCommand::Up { .. } => session.up(&Programs::beside_current()?)?,
        UserCommand::Down {
            stop_vms, purge, ..
        } => session.down(stop_vms, purge)?,
        UserCommand::Status { .. } => session.status()?,
    };
    say(&mut std::io::stdout().lock(), &said)
}

fn say(out: &mut impl Write, text: &str) -> anyhow::Result<()> {
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        // Whoever reads has seen enough, as `head` does.
        Err(error) if error.kind() == ErrorKind::BrokenPipe => Ok(()),
        written => written.context("writing to standard output"),
    }
}

struct Session<U: UnitManager> {
    executor: Executor<U>,
}

impl<U: UnitManager> Session<U> {
    fn paths(&self) -> &Paths {
        self.executor.paths()
    }

    fn units(&self) -> &U {
        self.executor.units()
    }

    fn up(&self, programs: &Programs) -> anyhow::Result<String> {
        let paths = self.paths();
        for program in ["berthd", "berth-launch", "berth-vmctl"] {
            let program = programs.path(program);
            ensure!(program.exists(), "{} is missing", program.display());
        }
        let changed = install(&self.executor, programs, |_| true)?;
        let unit = daemon_unit(paths);
        let started = if changed {
            self.units().restart_and_wait(&unit)
        } else {
            self.units().start_and_wait(&unit)
        };
        started.with_context(|| format!("see `journalctl --user --unit {unit}`"))?;

        // Without the option `berth` talks to the daemon of the whole system.
        let instance = paths.instance().map_or("default", InstanceName::as_str);
        let berth = format!("berth --instance {instance}");
        Ok(format!(
            "berthd is up as {unit}, with its state in {}\n\
             \n\
             {berth} vm list\n\
             {berth} vm create --help\n\
             journalctl --user --unit {unit}\n\
             \n\
             VMs run as you, and end when your last session does unless `loginctl enable-linger`\n\
             is on. `berthd user down` stops berthd and leaves them running.\n",
            paths.state().display()
        ))
    }

    fn vms(&self) -> anyhow::Result<Vec<UnitState>> {
        match self.executor.handle(CoreRequest::UnitStates.into())? {
            HostReply::Units(vms) => Ok(vms),
            other => bail!("unexpected answer {other:?}"),
        }
    }

    fn down(&self, stop_vms: bool, purge: bool) -> anyhow::Result<String> {
        let running = |vm: &UnitState| !vm.vmm.is_down();
        ensure!(
            stop_vms || !purge || !self.vms()?.iter().any(running),
            "VMs are running, and purging would remove their disks: add --stop-vms"
        );
        // First, so that it does not start again what is stopped below.
        self.stop(&daemon_unit(self.paths()), PATIENCE)?;
        if stop_vms {
            self.stop_vms()?;
        }
        let left = self.vms()?.iter().filter(|vm| running(vm)).count();
        if purge {
            ensure!(
                left == 0,
                "berthd is down, but {left} VMs were started meanwhile: add --stop-vms"
            );
            return self.purge();
        }
        Ok(format!("berthd is down, {left} VMs keep running\n"))
    }

    fn stop(&self, unit: &str, patience: Duration) -> anyhow::Result<()> {
        let is_down = || {
            let states = self.units().states(unit)?;
            Ok(states.iter().all(|state| state.active.is_down()))
        };
        // systemd refuses to stop a unit that it does not know, such as one that is purged already.
        if is_down()? {
            return Ok(());
        }
        self.units().stop(unit)?;
        wait_until(patience, is_down).with_context(|| format!("stopping {unit}"))
    }

    fn stop_vms(&self) -> anyhow::Result<()> {
        let vms = self.vms()?;
        let mut patience = PATIENCE;
        for state in vms.iter().filter(|state| !state.vmm.is_down()) {
            let vm = state.vm;
            // More than any VM's own limit, which then applies.
            let graceful = Millis(u64::MAX);
            let verb = UnitVerb::Stop { graceful };
            self.executor
                .handle(CoreRequest::Unit { vm, verb }.into())?;
            let stop = stop_of_run(self.paths(), &vm);
            let limit = stop.graceful.saturating_add(stop.quit_grace);
            patience = patience.max(Duration::from_millis(limit.0).saturating_add(PATIENCE));
        }
        wait_until(patience, || {
            Ok(self
                .vms()?
                .iter()
                .all(|vm| vm.vmm.is_down() && vm.proxy.is_down() && vm.net.is_down()))
        })
        .context("stopping the VMs")
    }

    fn purge(&self) -> anyhow::Result<String> {
        let paths = self.paths();
        self.stop(&relay_unit(paths), PATIENCE)?;
        for state in self.vms()? {
            let (vm, verb) = (state.vm, UnitVerb::ResetFailed);
            self.executor
                .handle(CoreRequest::Unit { vm, verb }.into())?;
        }
        remove_units(paths)?;
        self.units().reload()?;
        for directory in [paths.runtime(), paths.state()] {
            match std::fs::remove_dir_all(directory) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error).with_context(|| format!("removing {}", directory.display()));
                }
                _ => {}
            }
        }
        Ok(format!("removed {}\n", paths.state().display()))
    }

    fn status(&self) -> anyhow::Result<String> {
        let unit = daemon_unit(self.paths());
        let daemon = self.units().states(&unit)?;
        let daemon = daemon
            .iter()
            .find(|state| state.name == unit)
            .map_or(ActiveState::Inactive, |state| state.active);
        let mut said = format!("{unit}: {}\n", describe(daemon));
        for vm in self.vms()? {
            let _ = writeln!(said, "VM {}: {}", vm.vm, describe(vm.vmm));
        }
        Ok(said)
    }
}

fn describe(state: ActiveState) -> &'static str {
    match state {
        ActiveState::Inactive => "stopped",
        ActiveState::Activating => "starting",
        ActiveState::Active => "running",
        ActiveState::Deactivating => "stopping",
        ActiveState::Failed => "failed",
    }
}

fn wait_until(patience: Duration, done: impl Fn() -> anyhow::Result<bool>) -> anyhow::Result<()> {
    let start = Instant::now();
    while !done()? {
        ensure!(start.elapsed() < patience, "gave up after {patience:?}");
        std::thread::sleep(POLL);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, path::Path};

    use berth_hostfx::{Bundle, MemoryUnits};
    use berth_types::{UnixMillis, VmId};

    use super::*;

    fn session(root: &Path, instance: &str) -> Session<MemoryUnits> {
        let env = BTreeMap::from([
            ("HOME".to_owned(), "/home/me".to_owned()),
            ("XDG_RUNTIME_DIR".to_owned(), "/run/user/1000".to_owned()),
        ]);
        let instance = instance.parse().unwrap();
        let paths = Paths::new(HostMode::User, Some(&instance), &env)
            .unwrap()
            .under(root);
        let bundle = Bundle::placeholder(root).unwrap();
        Session {
            executor: Executor::new(paths, bundle, MemoryUnits::default()),
        }
    }

    fn programs(root: &Path) -> Programs {
        for name in ["berthd", "berth-launch", "berth-vmctl"] {
            std::fs::write(root.join(name), "").unwrap();
        }
        Programs::new(root.to_owned())
    }

    fn unit_files(root: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(root.join("run/user/1000/systemd/user"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn start_a_vm(session: &Session<MemoryUnits>) -> VmId {
        let vm = VmId::new(UnixMillis(1), [1; 10]);
        let launch = Box::new(crate::test_launch(vm, session.executor.bundle().id()));
        for request in [
            CoreRequest::AllocateUid { vm },
            CoreRequest::Apply {
                launch,
                autostart: None,
            },
            CoreRequest::Unit {
                vm,
                verb: UnitVerb::Start,
            },
        ] {
            session.executor.handle(request.into()).unwrap();
        }
        vm
    }

    #[test]
    fn up_reloads_and_restarts_only_when_something_changed() {
        let root = tempfile::tempdir().unwrap();
        let session = session(root.path(), "one");
        session
            .up(&Programs::new("/nonexistent".into()))
            .unwrap_err();
        assert!(session.units().calls().is_empty());
        let programs = programs(root.path());
        let said = session.up(&programs).unwrap();
        assert!(said.contains("berth --instance one vm list"), "{said}");
        let start = "start berthd-one.service";
        let stop = "stop berthd-one.service";
        assert_eq!(session.units().calls(), ["reload", stop, start]);
        session.up(&programs).unwrap();
        assert_eq!(session.units().calls(), ["reload", stop, start, start]);
    }

    /// Without a name, `berth` would talk to the daemon of the whole system.
    #[test]
    fn up_names_the_instance_also_when_nobody_chose_one() {
        let root = tempfile::tempdir().unwrap();
        let said = session(root.path(), "default").up(&programs(root.path()));
        let said = said.unwrap();
        assert!(said.contains("berth --instance default vm list"), "{said}");
    }

    #[test]
    fn a_reader_that_has_seen_enough_is_no_failure() {
        let (reader, mut writer) = std::io::pipe().unwrap();
        drop(reader);
        say(&mut writer, "berthd is up\n").unwrap();
    }

    #[test]
    fn units_stay_until_no_vm_can_need_them() {
        let root = tempfile::tempdir().unwrap();
        let session = session(root.path(), "one");
        let programs = programs(root.path());
        // As berthd does it when nobody asked for a unit of its own.
        let daemon = daemon_unit(session.paths());
        let installed = || {
            install(&session.executor, &programs, |unit| unit != daemon).unwrap();
            unit_files(root.path())
        };
        let units = installed();
        assert!(units.contains(&"berth-one-vm@.service".to_owned()));
        assert!(!units.contains(&daemon));

        let vm = start_a_vm(&session);
        let with_vm = unit_files(root.path());
        session.executor.release_units().unwrap();
        assert_eq!(unit_files(root.path()), with_vm);

        let verb = UnitVerb::Kill;
        for request in [
            CoreRequest::Unit { vm, verb },
            CoreRequest::Forget { vm },
            CoreRequest::Relay { run: true },
        ] {
            session.executor.handle(request.into()).unwrap();
        }
        session.executor.release_units().unwrap();
        assert_eq!(unit_files(root.path()), units);

        let relay = CoreRequest::Relay { run: false };
        session.executor.handle(relay.into()).unwrap();
        session.executor.release_units().unwrap();
        assert_eq!(unit_files(root.path()), Vec::<String>::new());
        assert_eq!(installed(), units);
    }

    #[test]
    fn down_leaves_vms_alone_and_purge_removes_only_its_own() {
        let root = tempfile::tempdir().unwrap();
        let one = session(root.path(), "one");
        // Begins like the units of the first.
        let other = session(root.path(), "one-vm");
        let programs = programs(root.path());
        other.up(&programs).unwrap();
        let others = unit_files(root.path());
        one.up(&programs).unwrap();
        let vm = start_a_vm(&one);

        assert_eq!(
            one.status().unwrap(),
            format!("berthd-one.service: running\nVM {vm}: running\n")
        );
        one.down(false, true).unwrap_err();
        let said = one.down(false, false).unwrap();
        assert!(said.contains("1 VMs keep running"), "{said}");
        assert_eq!(
            one.status().unwrap(),
            format!("berthd-one.service: stopped\nVM {vm}: running\n")
        );

        one.down(true, true).unwrap();
        assert_eq!(one.status().unwrap(), "berthd-one.service: stopped\n");
        assert_eq!(unit_files(root.path()), others);
        assert!(!one.paths().state().exists() && !one.paths().runtime().exists());
        assert!(other.paths().state().exists() && other.paths().runtime().exists());

        let before = one.units().calls().len();
        one.down(true, true).unwrap();
        assert_eq!(one.units().calls()[before..], ["reload"]);
    }
}
