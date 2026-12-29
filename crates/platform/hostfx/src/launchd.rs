use std::{
    fs::File,
    path::{Path, PathBuf},
    process::{Command, Output},
    thread,
    time::{Duration, Instant},
};

use roost_privd_proto::{ActiveState, ArchiveKind, BundleProgram, HostMode};
use roost_types::{Blake3, MiB, VmId};

use crate::{
    Backend, HostError, Paths, RawUnit, Runner, UnitKind, UnitManager, current_launch,
    darwin::helper_alive, error::Context, files, keep_programs, runtime, runtimes::forget_programs,
};

mod archive;

#[derive(Clone, Copy)]
enum Job {
    Runner(VmId),
    Archive(VmId, ArchiveKind),
}

impl Job {
    fn vm(self) -> VmId {
        match self {
            Self::Runner(vm) | Self::Archive(vm, _) => vm,
        }
    }

    fn file(self) -> &'static str {
        match self {
            Self::Runner(_) => "runner",
            Self::Archive(_, ArchiveKind::Read) => "backup",
            Self::Archive(_, ArchiveKind::Write) => "restore",
        }
    }

    fn from_unit(paths: &Paths, unit: &str) -> Option<Self> {
        match UnitKind::parse(paths, unit)? {
            (UnitKind::Vmm | UnitKind::Proxy, vm) => Some(Self::Runner(vm)),
            (UnitKind::Backup, vm) => Some(Self::Archive(vm, ArchiveKind::Read)),
            (UnitKind::Restore, vm) => Some(Self::Archive(vm, ArchiveKind::Write)),
            (UnitKind::Net, _) => None,
        }
    }
}

pub struct Launchd {
    paths: Paths,
    domain: String,
    prefix: String,
}

impl Launchd {
    pub fn new(paths: Paths) -> Result<Self, HostError> {
        if paths.mode() != HostMode::User {
            return Err(HostError::Invalid("VZ needs a user instance".into()));
        }
        let state = paths
            .state()
            .canonicalize()
            .context("finding", paths.state().display())?;
        let id = Blake3::of(state.as_os_str().as_encoded_bytes());
        let prefix = format!("org.roost.vz.{id}");
        let domain = format!("user/{}", rustix::process::geteuid().as_raw());
        Ok(Self {
            paths,
            domain,
            prefix,
        })
    }

    fn label(&self, job: Job) -> String {
        match job {
            Job::Runner(vm) => format!("{}.{vm}", self.prefix),
            Job::Archive(vm, _) => format!("{}.{}.{vm}", self.prefix, job.file()),
        }
    }

    fn target(&self, job: Job) -> String {
        format!("{}/{}", self.domain, self.label(job))
    }

    fn job(&self, unit: &str) -> Result<Job, HostError> {
        Job::from_unit(&self.paths, unit).ok_or_else(|| unsupported(unit))
    }

    fn plist(
        &self,
        service: Option<Job>,
        program: &Path,
        bundle: Option<&Path>,
        backend: &str,
    ) -> Result<(PathBuf, String), HostError> {
        fn text(path: &Path) -> Result<String, HostError> {
            path.to_str()
                .map(escape)
                .ok_or_else(|| HostError::Invalid("launchd requires a UTF-8 path".into()))
        }
        let (label, file, args, keep_alive) = match service {
            Some(job) => (
                self.label(job),
                self.paths
                    .vm_state(&job.vm())
                    .join(format!("{}.plist", job.file())),
                format!("<string>{backend}</string><string>{}</string>", job.vm()),
                "RunAtLoad",
            ),
            None => (
                self.prefix.clone(),
                self.paths.state().join("node.plist"),
                format!("<string>--backend</string><string>{backend}</string>"),
                "KeepAlive",
            ),
        };
        let program = text(program)?;
        let log = text(&file.with_extension("log"))?;
        let mut env: String = self
            .paths
            .environment()
            .iter()
            .map(|(name, value)| format!("<key>{name}</key><string>{}</string>", escape(value)))
            .collect();
        if let Some(bundle) = bundle {
            env.push_str(&format!(
                "<key>ROOST_BUNDLE</key><string>{}</string>",
                text(bundle)?
            ));
        }
        let job = format!(
            r#"<plist version="1.0"><dict>
<key>Label</key><string>{label}</string>
<key>LimitLoadToSessionType</key><string>Background</string>
<key>ProgramArguments</key><array><string>{program}</string>{args}</array>
<key>EnvironmentVariables</key><dict>{env}</dict>
<key>StandardErrorPath</key><string>{log}</string>
<key>{keep_alive}</key><true/>
</dict></plist>
"#
        );
        Ok((file, job))
    }

    fn bootstrap(&self, file: &Path, job: &str) -> Result<(), HostError> {
        files::write_atomic(file, job.as_bytes(), 0o600)?;
        let output = Command::new("/bin/launchctl")
            .args(["bootstrap", &self.domain])
            .arg(file)
            .output()
            .context("starting", file.display())?;
        check(output)?;
        Ok(())
    }

    fn node(&self) -> String {
        format!("{}/{}", self.domain, self.prefix)
    }

    fn lock_node(&self) -> Result<File, HostError> {
        let directory = self.paths.state();
        let state = File::open(directory).context("opening", directory.display())?;
        state.lock().context("locking", directory.display())?;
        Ok(state)
    }

    /// `as_before` refuses to start with other settings than the last time.
    pub fn start_node(
        &self,
        daemon: &Path,
        bundle: &crate::Bundle,
        backends: &crate::BackendSelection,
        as_before: bool,
    ) -> Result<bool, HostError> {
        let runtime = bundle.vz()?;
        runtime.check()?;
        let order = backends.supervised()?;
        if backends.contains(&Backend::Qemu) {
            runtime.hvf()?;
        }
        let (file, job) = self.plist(None, daemon, Some(bundle.source()), &order)?;
        // Registrations and their GC roots have to agree across concurrent up and down commands.
        let _lock = self.lock_node()?;
        let retain = || keep_programs(&self.paths, bundle, daemon);
        let last = files::read_text(&file)?;
        if self.node_state()?.is_some() {
            if last.as_deref() != Some(job.as_str()) {
                return Err(HostError::Busy(
                    "this node runs with different settings; stop it before changing them".into(),
                ));
            }
            retain()?;
            return Ok(false);
        }
        if as_before {
            check_as_before(&file, last.as_deref(), &job)?;
        }
        if let Err(error) = retain().and_then(|()| self.bootstrap(&file, &job)) {
            let _ = release_unloaded_programs(&self.paths, Duration::ZERO, || self.node_state());
            return Err(error);
        }
        Ok(true)
    }

    pub fn stop_node(&self) -> Result<(), HostError> {
        let _lock = self.lock_node()?;
        let output = call(&["bootout", &self.node()])?;
        // Successful bootout can precede launchd unregistering the job.
        let wait = if output.status.success() {
            Duration::from_secs(5)
        } else {
            Duration::ZERO
        };
        if release_unloaded_programs(&self.paths, wait, || self.node_state())? {
            return Ok(());
        }
        check(output)?;
        Err(HostError::Busy(
            "roostd is still registered with launchd".into(),
        ))
    }

    pub fn node_state(&self) -> Result<Option<ActiveState>, HostError> {
        Self::query(&self.node())
    }

    pub fn node_pid(&self) -> Result<Option<i32>, HostError> {
        let output = call(&["print", &self.node()])?;
        if output.status.code() == Some(113) {
            return Ok(None);
        }
        let output = check(output)?;
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .find_map(|line| line.strip_prefix("\tpid = "))
            .and_then(|pid| pid.parse().ok()))
    }

    fn query(target: &str) -> Result<Option<ActiveState>, HostError> {
        let output = call(&["print", target])?;
        if output.status.code() == Some(113) {
            return Ok(None);
        }
        parse(&String::from_utf8_lossy(&check(output)?.stdout)).map(Some)
    }

    fn status(&self, job: Job) -> Result<Option<ActiveState>, HostError> {
        let state = Self::query(&self.target(job))?;
        // launchd can lose the proxy before its VMM releases the disks.
        if let Job::Runner(vm) = job
            && state.is_none_or(ActiveState::is_down)
            && helper_alive(&self.paths.vm_state(&vm))?
            && !self.archive_owns(vm)?
        {
            return Ok(Some(ActiveState::Deactivating));
        }
        Ok(state)
    }

    fn signal(&self, unit: &str, signal: &str) -> Result<(), HostError> {
        let job = self.job(unit)?;
        if self.status(job)?.is_none_or(ActiveState::is_down) {
            return Ok(());
        }
        let output = call(&["kill", signal, &self.target(job)])?;
        if !output.status.success() && self.status(job)?.is_some_and(|s| !s.is_down()) {
            check(output)?;
        }
        Ok(())
    }

    fn unload(&self, job: Job) -> Result<(), HostError> {
        if let Some(state) = self.status(job)? {
            if !state.is_down() {
                return Err(HostError::Busy(format!("{} is running", self.label(job))));
            }
            check(call(&["bootout", &self.target(job)])?)?;
        }
        Ok(())
    }
}

/// Fails if this job would replace a different one. Without a last one it is the first start.
fn check_as_before(file: &Path, last: Option<&str>, job: &str) -> Result<(), HostError> {
    if last.is_none_or(|last| last == job) {
        return Ok(());
    }
    Err(HostError::Invalid(format!(
        "the node was last started with other settings or by another release. {} has its backends \
         and ROOST_BUNDLE. `roost local start` replaces them; name backends to keep with --backend",
        file.display()
    )))
}

fn release_unloaded_programs(
    paths: &Paths,
    wait: Duration,
    mut registration: impl FnMut() -> Result<Option<ActiveState>, HostError>,
) -> Result<bool, HostError> {
    const POLL: Duration = Duration::from_millis(25);
    let deadline = Instant::now() + wait;
    while registration()?.is_some() {
        if deadline.saturating_duration_since(Instant::now()) <= POLL {
            return Ok(false);
        }
        thread::sleep(POLL);
    }
    if !wait.is_zero() && Instant::now() >= deadline {
        return Ok(false);
    }
    forget_programs(paths)?;
    Ok(true)
}

pub(crate) fn runner(backend: &str, program: BundleProgram) -> Result<Runner, HostError> {
    match backend.parse().ok().and_then(Backend::runner) {
        Some((needed, runner)) if needed == program => Ok(runner),
        _ => Err(HostError::Invalid(format!(
            "cannot run backend {backend} with {program:?} on macOS"
        ))),
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn unsupported(name: &str) -> HostError {
    HostError::Invalid(format!("launchd backend does not support {name}"))
}

fn call(args: &[&str]) -> Result<Output, HostError> {
    Command::new("/bin/launchctl")
        .args(args)
        .output()
        .context("running", "launchctl")
}

fn check(output: Output) -> Result<Output, HostError> {
    if !output.status.success() {
        return Err(HostError::Program {
            program: "launchctl".into(),
            detail: format!(
                "{}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        });
    }
    Ok(output)
}

fn parse(text: &str) -> Result<ActiveState, HostError> {
    let field = |key: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix('\t')?.strip_prefix(key))
    };
    match field("state = ") {
        Some("running") => Ok(ActiveState::Active),
        Some("not running" | "exited") => match field("last exit code = ") {
            Some("0") => Ok(ActiveState::Inactive),
            _ => Ok(ActiveState::Failed),
        },
        Some("terminating" | "exiting" | "SIGTERMed") => Ok(ActiveState::Deactivating),
        Some("spawn scheduled" | "xpcproxy" | "spawned" | "waiting" | "starting") => {
            Ok(ActiveState::Activating)
        }
        other => Err(HostError::Invalid(format!(
            "unknown launchctl service state {other:?}"
        ))),
    }
}

impl UnitManager for Launchd {
    fn start(&self, unit: &str) -> Result<(), HostError> {
        let Some((UnitKind::Vmm, vm)) = UnitKind::parse(&self.paths, unit) else {
            return Err(unsupported(unit));
        };
        let job = Job::Runner(vm);
        if self.status(job)?.is_some_and(|s| !s.is_down()) {
            return Ok(());
        }
        self.unload(job)?;
        let launch = current_launch(&self.paths, &vm)?
            .ok_or_else(|| HostError::Missing(format!("launch of VM {vm}")))?;
        if launch.vm != vm {
            return Err(HostError::Invalid("launch belongs to another VM".into()));
        }
        let mode = runner(&launch.backend, launch.vmm.program)?;
        let bundle = runtime(&self.paths, &launch)?;
        let vz = bundle.vz()?;
        vz.check()?;
        if launch.vmm.program == BundleProgram::Qemu {
            vz.hvf()?;
        }
        let (file, job) = self.plist(Some(job), &vz.vmm_proxy, None, mode.key())?;
        self.bootstrap(&file, &job)
    }

    fn states(&self, pattern: &str) -> Result<Vec<RawUnit>, HostError> {
        let mut states = Vec::new();
        if pattern == format!("{}-*@*.service", self.paths.unit_prefix()) {
            for vm in files::entries::<VmId>(&self.paths.vms())? {
                if let Some(active) = self.status(Job::Runner(vm))? {
                    for kind in [UnitKind::Vmm, UnitKind::Proxy] {
                        states.push(RawUnit {
                            name: kind.name(&self.paths, &vm),
                            active,
                        });
                    }
                }
            }
        } else if let Some(job) = Job::from_unit(&self.paths, pattern)
            && let Some(active) = self.status(job)?
        {
            states.push(RawUnit {
                name: pattern.to_owned(),
                active,
            });
        }
        Ok(states)
    }

    fn stop(&self, unit: &str) -> Result<(), HostError> {
        self.signal(unit, "SIGTERM")
    }
    fn kill(&self, unit: &str) -> Result<(), HostError> {
        self.signal(unit, "SIGKILL")
    }
    fn reset_failed(&self, unit: &str) -> Result<(), HostError> {
        self.unload(self.job(unit)?)
    }
    fn forget(&self, vm: &VmId) -> Result<(), HostError> {
        self.unload(Job::Runner(*vm))?;
        self.unload(Job::Archive(*vm, ArchiveKind::Read))?;
        self.unload(Job::Archive(*vm, ArchiveKind::Write))
    }
    fn uses_drop_ins(&self) -> bool {
        false
    }
    fn reload(&self) -> Result<(), HostError> {
        Ok(())
    }
    fn has_controller(&self, _: &str) -> bool {
        false
    }
    fn enforces_memory_limit(&self, _: &str, _: MiB) -> Result<bool, HostError> {
        Ok(false)
    }
    fn memory_in_use(&self, _: &str) -> Result<MiB, HostError> {
        Err(unsupported("memory accounting"))
    }
    fn start_and_wait(&self, unit: &str) -> Result<(), HostError> {
        Err(unsupported(unit))
    }
    fn restart_and_wait(&self, unit: &str) -> Result<(), HostError> {
        let Job::Archive(vm, kind) = self.job(unit)? else {
            return Err(unsupported(unit));
        };
        self.archive(vm, kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_roots_stay_until_launchd_confirms_the_job_is_absent() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let env = std::collections::BTreeMap::from([
            ("HOME".into(), home.path().display().to_string()),
            ("XDG_RUNTIME_DIR".into(), home.path().display().to_string()),
        ]);
        let paths = Paths::new(HostMode::User, None, &env).unwrap();
        let programs = paths.program_roots();
        std::fs::create_dir_all(&programs).unwrap();
        std::fs::create_dir_all(paths.runtimes()).unwrap();
        let id = roost_types::RuntimeId(Blake3::of(b"vm runtime"));
        let vm_root = paths.gc_root(&id);
        let roots = [programs.join("bundle"), programs.join("programs")];
        for root in roots.iter().chain([&vm_root]) {
            std::os::unix::fs::symlink("/nix/store/test-output", root).unwrap();
        }

        let uncertain = || parse("\tstate = unexpected").map(Some);
        assert!(release_unloaded_programs(&paths, Duration::from_secs(5), uncertain).is_err());
        let late = || {
            thread::sleep(Duration::from_millis(2));
            Ok(None)
        };
        assert!(!release_unloaded_programs(&paths, Duration::from_millis(1), late).unwrap());
        assert!(
            !release_unloaded_programs(&paths, Duration::ZERO, || {
                Ok(Some(ActiveState::Inactive))
            })
            .unwrap()
        );
        assert!(roots.iter().all(|root| root.read_link().is_ok()));

        let stopping = parse("\tstate = SIGTERMed").unwrap();
        assert_eq!(stopping, ActiveState::Deactivating);
        let mut reports = [Some(stopping), Some(ActiveState::Inactive), None].into_iter();
        assert!(
            release_unloaded_programs(&paths, Duration::from_secs(5), || {
                assert!(roots.iter().all(|root| root.read_link().is_ok()));
                Ok(reports.next().unwrap())
            })
            .unwrap()
        );
        assert_eq!(reports.len(), 0);
        assert!(roots.iter().all(|root| root.read_link().is_err()));
        assert!(vm_root.read_link().is_ok());
        assert!(release_unloaded_programs(&paths, Duration::ZERO, || Ok(None)).unwrap());
    }

    #[test]
    fn only_a_matching_pin_can_choose_a_runner() {
        assert_eq!(runner("vz", BundleProgram::Vz).unwrap(), Runner::Vz);
        assert_eq!(runner("qemu", BundleProgram::Qemu).unwrap(), Runner::Hvf);
        assert!(runner("vz", BundleProgram::Qemu).is_err());
        assert!(runner("qemu", BundleProgram::Vz).is_err());
        assert!(runner("other", BundleProgram::Vz).is_err());
    }

    #[test]
    fn node_order_does_not_determine_the_runner_of_a_pinned_vm() {
        let home = tempfile::tempdir().unwrap();
        let env = std::collections::BTreeMap::from([
            ("HOME".into(), home.path().display().to_string()),
            ("XDG_RUNTIME_DIR".into(), home.path().display().to_string()),
        ]);
        let paths = Paths::new(HostMode::User, None, &env).unwrap();
        std::fs::create_dir_all(paths.state()).unwrap();
        let units = Launchd::new(paths).unwrap();
        let vm = VmId::new(roost_types::UnixMillis(1), [3; 10]);
        let program = Path::new("/test/a&b");
        for order in ["vz", "qemu", "vz,qemu", "qemu,vz"] {
            let (_, job) = units.plist(None, program, Some(program), order).unwrap();
            assert!(job.contains(&format!(
                "<string>--backend</string><string>{order}</string>"
            )));
            assert!(job.contains("ROOST_BUNDLE") && job.contains("a&amp;b"));
        }
        let node = |program: &str, order| {
            let bundle = Some(Path::new("/test/bundle"));
            units.plist(None, Path::new(program), bundle, order)
        };
        let (file, job) = node("/test/roostd", "vz,qemu").unwrap();
        check_as_before(&file, None, &job).unwrap();
        check_as_before(&file, Some(&job), &job).unwrap();
        for (program, order) in [("/test/roostd", "qemu,vz"), ("/new/roostd", "vz,qemu")] {
            let (_, last) = node(program, order).unwrap();
            let refusal = check_as_before(&file, Some(&last), &job).unwrap_err();
            assert!(refusal.to_string().contains("node.plist"), "{refusal}");
        }

        let (_, job) = units
            .plist(Some(Job::Runner(vm)), program, None, "hvf")
            .unwrap();
        assert!(job.contains(&format!("<string>hvf</string><string>{vm}</string>")));
        assert!(!job.contains("ROOST_BUNDLE"));
    }

    #[test]
    fn the_hvf_child_keeps_the_vm_directory_locked() {
        let state = tempfile::tempdir().unwrap();
        let owner = std::fs::File::open(state.path()).unwrap();
        owner.lock().unwrap();
        assert!(helper_alive(state.path()).unwrap());
        drop(owner);
        assert!(!helper_alive(state.path()).unwrap());
    }
    #[test]
    fn a_replaced_machine_id_cannot_certify_a_vm_is_down() {
        let state = tempfile::tempdir().unwrap();
        let target = state.path().join("vz-machine-id");
        std::os::unix::fs::symlink(state.path(), &target).unwrap();
        assert!(helper_alive(state.path()).is_err());
        std::fs::remove_file(&target).unwrap();
        std::fs::create_dir(&target).unwrap();
        assert!(helper_alive(state.path()).is_err());
    }

    #[test]
    fn an_orphan_keeps_its_disks_until_vz_exits() {
        let state = tempfile::tempdir().unwrap();
        assert!(!helper_alive(state.path()).unwrap());
        let lock = std::fs::File::create(state.path().join("vz-machine-id")).unwrap();
        lock.lock().unwrap();
        assert!(helper_alive(state.path()).unwrap());
        drop(lock);
        assert!(!helper_alive(state.path()).unwrap());
    }
    #[test]
    fn nested_states_and_unknown_output_never_release_a_disk() {
        assert_eq!(
            parse("\tstate = running\n\t\tstate = active").unwrap(),
            ActiveState::Active
        );
        assert_eq!(
            parse("\tstate = not running\n\tlast exit code = 0").unwrap(),
            ActiveState::Inactive
        );
        assert_eq!(
            parse("\tstate = not running\n\tlast exit code = 1").unwrap(),
            ActiveState::Failed
        );
        assert!(parse("\t\tstate = not running").is_err());
        assert!(parse("\tstate = unexpected").is_err());
    }
}
