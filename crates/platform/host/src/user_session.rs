//! The user service manager owns running VMs even when roostd exits.

use std::{
    fmt::Write as _,
    fs::Metadata,
    io::{ErrorKind, Read as _, Write},
    os::unix::{fs::MetadataExt as _, net::UnixStream},
    time::{Duration, Instant},
};

use anyhow::{Context, bail, ensure};
use roost_hostfx::{
    Executor, Paths, ProcessEnv, Programs, UnitManager, daemon_unit, read_stop_request, relay_unit,
    remove_units, stop_of_run,
};
use roost_privd_proto::{ActiveState, CoreRequest, HostMode, HostReply, UnitState, UnitVerb};
use roost_types::InstanceName;

use crate::user::install;

/// roostd has little to finish. A VM is given what its own limits say.
const PATIENCE: Duration = Duration::from_secs(60);
/// roostd answers within milliseconds unless it hangs.
const ANSWER: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(100);

#[derive(Debug, clap::Args)]
pub struct UserArgs {
    #[command(subcommand)]
    pub command: UserCommand,
}

#[derive(Debug, clap::Subcommand)]
pub enum UserCommand {
    /// Start roostd as a user unit.
    #[doc(alias = "roostd.user.up")]
    Up {
        #[arg(long, env = roost_hostfx::INSTANCE_VAR, default_value = "default")]
        instance: InstanceName,
        #[cfg(target_os = "macos")]
        #[command(flatten)]
        backend: crate::BackendArgs<true>,
        /// Refuse if this would change what the last start set up. Only launchd records settings of
        /// a start: elsewhere they are in node.toml.
        #[arg(long, hide = true)]
        as_before: bool,
    },
    /// Stop roostd. VMs keep running unless asked otherwise.
    #[doc(alias = "roostd.user.down")]
    Down {
        #[arg(long, env = roost_hostfx::INSTANCE_VAR, default_value = "default")]
        instance: InstanceName,
        #[arg(long)]
        stop_vms: bool,
        /// Remove everything that belongs to this instance, also its disks. Those in storage pools
        /// that have a path of their own stay there.
        #[arg(long)]
        purge: bool,
    },
    #[doc(alias = "roostd.user.status")]
    Status {
        #[arg(long, env = roost_hostfx::INSTANCE_VAR, default_value = "default")]
        instance: InstanceName,
    },
}

pub fn main(args: UserArgs) -> anyhow::Result<()> {
    let (UserCommand::Up { instance, .. }
    | UserCommand::Down { instance, .. }
    | UserCommand::Status { instance }) = &args.command;
    let paths = Paths::new(HostMode::User, Some(instance), &ProcessEnv)?;
    #[cfg(target_os = "macos")]
    if paths.mode() == HostMode::User {
        return darwin(paths, args.command);
    }
    let session = Session {
        executor: Executor::from_env(paths, &ProcessEnv)?,
    };
    let said = match args.command {
        UserCommand::Up { .. } => {
            let said = session.up(&Programs::beside_current()?)?;
            session.check_answer(ANSWER).with_context(|| {
                let unit = daemon_unit(session.paths());
                format!("roostd runs, but does not answer; see `journalctl --user --unit {unit}`")
            })?;
            said
        }
        UserCommand::Down {
            stop_vms, purge, ..
        } => session.down(stop_vms, purge)?,
        UserCommand::Status { .. } => session.status()?,
    };
    say(&mut std::io::stdout().lock(), &said)
}

#[cfg(target_os = "macos")]
fn darwin(paths: Paths, command: UserCommand) -> anyhow::Result<()> {
    use roost_hostfx::{BackendSelection, Bundle, Launchd, prepare_user};
    enum Action {
        Up(BackendSelection, bool),
        Down { stop_vms: bool },
        Status,
    }

    let action = match command {
        UserCommand::Up {
            backend, as_before, ..
        } => {
            let selection = BackendSelection::new(HostMode::User, backend.order)?;
            prepare_user(&paths)?;
            Action::Up(selection, as_before)
        }
        UserCommand::Down { purge: true, .. } => {
            bail!("--purge is unavailable on macOS. Delete individual VMs with roost vm delete");
        }
        _ if !paths.state().try_exists()? => {
            return say(&mut std::io::stdout().lock(), "roostd is down\n");
        }
        UserCommand::Down { stop_vms, .. } => Action::Down { stop_vms },
        UserCommand::Status { .. } => Action::Status,
    };
    let units = Launchd::new(paths.clone())?;
    let connect = || -> anyhow::Result<Option<UnixStream>> {
        use nix::sys::socket::{getsockopt, sockopt::LocalPeerPid};
        match UnixStream::connect(paths.api_socket()) {
            Ok(stream) => {
                let peer = getsockopt(&stream, LocalPeerPid)?;
                ensure!(
                    units.node_pid()? == Some(peer),
                    "another daemon owns {}, outside this launchd instance",
                    paths.api_socket().display()
                );
                Ok(Some(stream))
            }
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error).context("checking the instance socket"),
        }
    };
    connect()?;
    let message = match action {
        Action::Up(backend, as_before) => {
            let runtime = Bundle::for_macos_daemon()?;
            let daemon = std::env::current_exe()
                .and_then(|path| path.canonicalize())
                .context("finding the running daemon")?;
            let started = units.start_node(&daemon, &runtime, &backend, as_before)?;
            if let Err(error) = wait_until(ANSWER, || {
                Ok(connect()?.is_some_and(|stream| ask(stream, ANSWER).is_ok()))
            }) {
                if started {
                    units.stop_node()?;
                }
                return Err(error).with_context(|| {
                    format!(
                        "roostd did not answer, see {}",
                        paths.state().join("node.log").display()
                    )
                });
            }
            format!(
                "roostd is up under launchd, with its state in {}\n",
                paths.state().display()
            )
        }
        Action::Down { stop_vms } => {
            let runtime = stop_vms.then(Bundle::for_macos_daemon).transpose()?;
            units.stop_node()?;
            wait_until(ANSWER, || match UnixStream::connect(paths.api_socket()) {
                Ok(_) => Ok(false),
                Err(error) => match error.kind() {
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused => Ok(true),
                    _ => Err(error.into()),
                },
            })
            .context("the daemon still has the instance socket")?;
            if let Some(runtime) = runtime {
                let session = Session {
                    executor: Executor::new(paths, runtime, units),
                };
                session.stop_vms()?;
            }
            "roostd is down\n".to_owned()
        }
        Action::Status => {
            let state = units.node_state()?.unwrap_or(ActiveState::Inactive);
            format!("roostd (launchd): {}\n", describe(state))
        }
    };
    say(&mut std::io::stdout().lock(), &message)
}

fn ask(mut stream: UnixStream, patience: Duration) -> std::io::Result<()> {
    stream.set_write_timeout(Some(patience))?;
    stream.set_read_timeout(Some(patience))?;
    stream.write_all(b"GET /v1/version HTTP/1.1\r\nhost: roost\r\n\r\n")?;
    stream.read_exact(&mut [0])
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
        for program in ["roostd", "roost-launch", "roost-vmctl"] {
            let program = programs.path(program);
            ensure!(program.exists(), "{} is missing", program.display());
        }
        let changed = install(&self.executor, programs, |_| true)?;
        let unit = daemon_unit(paths);
        let started = if changed || self.has_new_config() {
            self.units().restart_and_wait(&unit)
        } else {
            self.units().start_and_wait(&unit)
        };
        started.with_context(|| format!("see `journalctl --user --unit {unit}`"))?;

        // Without the option `roost` talks to the daemon of the whole system.
        let instance = paths.instance().map_or("default", InstanceName::as_str);
        let roost = format!("roost --instance {instance}");
        Ok(format!(
            "roostd is up as {unit}, with its state in {}\n\
             \n\
             {roost} vm list\n\
             {roost} vm create --help\n\
             journalctl --user --unit {unit}\n\
             \n\
             VMs run as you, and end when your last session does unless `loginctl enable-linger`\n\
             is on. `roostd user down` stops roostd and leaves them running.\n",
            paths.state().display()
        ))
    }

    /// roostd reads its file once, and then makes its socket.
    ///
    /// The file can be a link to one that is older than roostd, and copies keep the time of the
    /// original. The time of the last change of an inode is what nobody sets.
    fn has_new_config(&self) -> bool {
        let changed = |file: Metadata| (file.ctime(), file.ctime_nsec());
        let paths = self.paths();
        let config = paths.node_config();
        let link = config.symlink_metadata().map(changed);
        let config = config.metadata().map(changed);
        match (config, link, paths.api_socket().metadata().map(changed)) {
            (Ok(config), Ok(link), Ok(socket)) => config.max(link) > socket,
            _ => false,
        }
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
                "roostd is down, but {left} VMs were started meanwhile: add --stop-vms"
            );
            return self.purge();
        }
        Ok(format!("roostd is down, {left} VMs keep running\n"))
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

    /// Returns how long the slowest of them may take.
    fn begin_to_stop_vms(&self) -> anyhow::Result<Duration> {
        let vms = self.vms()?;
        let mut patience = PATIENCE;
        for state in vms.iter().filter(|state| !state.vmm.is_down()) {
            let vm = state.vm;
            let stop = stop_of_run(self.paths(), &vm);
            let mut graceful = stop.graceful;
            if state.vmm == ActiveState::Deactivating {
                // Somebody may have given the guest more time than it usually gets.
                let asked = read_stop_request(self.paths(), &vm).ok().flatten();
                graceful = asked.unwrap_or(graceful);
            } else {
                let verb = UnitVerb::Stop { graceful };
                self.executor
                    .handle(CoreRequest::Unit { vm, verb }.into())?;
            }
            let limit = Duration::from_millis(graceful.saturating_add(stop.quit_grace).0);
            patience = patience.max(limit.saturating_add(PATIENCE));
        }
        Ok(patience)
    }

    fn stop_vms(&self) -> anyhow::Result<()> {
        wait_until(self.begin_to_stop_vms()?, || {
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
        forget_host_keys(paths)?;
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

    /// The unit also runs if roostd hangs, or if its socket was removed.
    fn check_answer(&self, patience: Duration) -> anyhow::Result<()> {
        let socket = self.paths().api_socket();
        match UnixStream::connect(&socket).and_then(|stream| ask(stream, patience)) {
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                bail!("nothing came from {} in {patience:?}", socket.display())
            }
            answer => answer.with_context(|| format!("asking on {}", socket.display())),
        }
    }

    fn status(&self) -> anyhow::Result<String> {
        let unit = daemon_unit(self.paths());
        let daemon = self.units().states(&unit)?;
        let daemon = daemon
            .iter()
            .find(|state| state.name == unit)
            .map_or(ActiveState::Inactive, |state| state.active);
        let mut said = format!("{unit}: {}", describe(daemon));
        if daemon == ActiveState::Active
            && let Err(error) = self.check_answer(ANSWER)
        {
            let _ = write!(said, ", but it does not answer: {error:#}");
        }
        said.push('\n');
        for vm in self.vms()? {
            let _ = writeln!(said, "VM {}: {}", vm.vm, describe(vm.vmm));
        }
        Ok(said)
    }
}

/// `roost vm ssh` keeps those of a VM until the VM is deleted, beside the state of all instances.
fn forget_host_keys(paths: &Paths) -> anyhow::Result<()> {
    let Some(kept) = paths.state().parent().map(|all| all.join("known_hosts")) else {
        return Ok(());
    };
    let vms = match std::fs::read_dir(paths.vms()) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        vms => vms.with_context(|| format!("reading {}", paths.vms().display()))?,
    };
    for vm in vms {
        let file = kept.join(vm?.file_name());
        match std::fs::remove_file(&file) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                return Err(error).with_context(|| format!("removing {}", file.display()));
            }
            _ => {}
        }
    }
    // Fails while it has the keys of others.
    let _ = std::fs::remove_dir(kept);
    Ok(())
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
    use std::{
        collections::BTreeMap,
        fs,
        os::unix::{fs::symlink, net::UnixListener},
        path::Path,
        thread::sleep,
    };

    use roost_hostfx::{Bundle, MemoryUnits, UnitKind};
    use roost_types::{Millis, UnixMillis, VmId};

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
        for name in ["roostd", "roost-launch", "roost-vmctl"] {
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

    fn listen(session: &Session<MemoryUnits>) -> UnixListener {
        std::fs::create_dir_all(session.paths().runtime()).unwrap();
        UnixListener::bind(session.paths().api_socket()).unwrap()
    }

    /// Answers as roostd does, until the test ends.
    fn answer(session: &Session<MemoryUnits>) {
        let listener = listen(session);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let _ = stream.read(&mut [0; 64]).unwrap();
                stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
            }
        });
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
        assert!(said.contains("roost --instance one vm list"), "{said}");
        let start = "start roostd-one.service";
        let stop = "stop roostd-one.service";
        assert_eq!(session.units().calls(), ["reload", stop, start]);
        session.up(&programs).unwrap();
        assert_eq!(session.units().calls(), ["reload", stop, start, start]);

        let config = session.paths().node_config();
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(&config, "").unwrap();
        let old = root.path().join("old.toml");
        fs::write(&old, "").unwrap();
        // The clock of a file system can be this coarse.
        sleep(POLL);
        let socket = listen(&session);
        session.up(&programs).unwrap();
        assert_eq!(session.units().calls()[4..], [start]);
        sleep(POLL);
        fs::remove_file(&config).unwrap();
        symlink(&old, &config).unwrap();
        session.up(&programs).unwrap();
        assert_eq!(session.units().calls()[5..], [stop, start]);

        drop(socket);
        fs::remove_file(session.paths().api_socket()).unwrap();
        let _socket = listen(&session);
        sleep(POLL);
        fs::write(&old, "changed").unwrap();
        session.up(&programs).unwrap();
        assert_eq!(session.units().calls()[7..], [stop, start]);
    }

    /// Without a name, `roost` would talk to the daemon of the whole system.
    #[test]
    fn up_names_the_instance_also_when_nobody_chose_one() {
        let root = tempfile::tempdir().unwrap();
        let said = session(root.path(), "default").up(&programs(root.path()));
        let said = said.unwrap();
        assert!(said.contains("roost --instance default vm list"), "{said}");
    }

    #[test]
    fn a_daemon_that_does_not_answer_is_not_called_up() {
        let root = tempfile::tempdir().unwrap();
        let session = session(root.path(), "one");
        session.up(&programs(root.path())).unwrap();
        session.check_answer(ANSWER).unwrap_err();
        let said = session.status().unwrap();
        let hint = "roostd-one.service: running, but it does not answer: asking on ";
        assert!(said.starts_with(hint), "{said}");

        // One that hangs still takes connections.
        let hangs = listen(&session);
        let error = session.check_answer(Duration::from_millis(20));
        let error = error.unwrap_err().to_string();
        assert!(error.starts_with("nothing came from "), "{error}");
        assert!(error.ends_with(" in 20ms"), "{error}");
        drop(hangs);
        std::fs::remove_file(session.paths().api_socket()).unwrap();
        answer(&session);
        session.check_answer(ANSWER).unwrap();
        assert_eq!(session.status().unwrap(), "roostd-one.service: running\n");
    }

    #[test]
    fn a_reader_that_has_seen_enough_is_no_failure() {
        let (reader, mut writer) = std::io::pipe().unwrap();
        drop(reader);
        say(&mut writer, "roostd is up\n").unwrap();
    }

    #[test]
    fn units_stay_until_no_vm_can_need_them() {
        let root = tempfile::tempdir().unwrap();
        let session = session(root.path(), "one");
        let programs = programs(root.path());
        // As roostd does it when nobody asked for a unit of its own.
        let daemon = daemon_unit(session.paths());
        let installed = || {
            install(&session.executor, &programs, |unit| unit != daemon).unwrap();
            unit_files(root.path())
        };
        let units = installed();
        assert!(units.contains(&"roost-one-vm@.service".to_owned()));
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
    fn a_vm_that_stops_already_keeps_the_time_that_it_was_given() {
        let root = tempfile::tempdir().unwrap();
        let session = session(root.path(), "one");
        session.up(&programs(root.path())).unwrap();
        let vm = start_a_vm(&session);
        std::fs::create_dir_all(session.paths().vm_record(&vm)).unwrap();
        let hour = Millis(3_600_000);
        let verb = UnitVerb::Stop { graceful: hour };
        (session.executor)
            .handle(CoreRequest::Unit { vm, verb }.into())
            .unwrap();
        let unit = UnitKind::Vmm.name(session.paths(), &vm);
        // For the fake it is over at once.
        session.units().start(&unit).unwrap();
        session.units().set(&unit, ActiveState::Deactivating);
        let patience = session.begin_to_stop_vms().unwrap();
        assert!(patience > Duration::from_millis(hour.0), "{patience:?}");
        let asked = read_stop_request(session.paths(), &vm).unwrap();
        assert_eq!(asked, Some(hour));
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
        answer(&one);

        assert_eq!(
            one.status().unwrap(),
            format!("roostd-one.service: running\nVM {vm}: running\n")
        );
        one.down(false, true).unwrap_err();
        let said = one.down(false, false).unwrap();
        assert!(said.contains("1 VMs keep running"), "{said}");
        assert_eq!(
            one.status().unwrap(),
            format!("roostd-one.service: stopped\nVM {vm}: running\n")
        );

        let keys = one.paths().state().parent().unwrap().join("known_hosts");
        std::fs::create_dir(&keys).unwrap();
        for vm in [vm.to_string(), "of-another".to_owned()] {
            std::fs::write(keys.join(vm), "a key").unwrap();
        }
        one.down(true, true).unwrap();
        assert!(!keys.join(vm.to_string()).exists() && keys.join("of-another").exists());
        assert_eq!(one.status().unwrap(), "roostd-one.service: stopped\n");
        assert_eq!(unit_files(root.path()), others);
        assert!(!one.paths().state().exists() && !one.paths().runtime().exists());
        assert!(other.paths().state().exists() && other.paths().runtime().exists());

        let before = one.units().calls().len();
        one.down(true, true).unwrap();
        assert_eq!(one.units().calls()[before..], ["reload"]);
    }
}
