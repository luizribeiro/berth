use std::{
    path::Path,
    process::{Command, Output},
};

use berth_privd_proto::{ActiveState, HostMode};
use berth_types::{Blake3, MiB, VmId};

use crate::{
    HostError, Paths, RawUnit, UnitKind, UnitManager, current_launch, error::Context, files,
    runtime,
};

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
        let prefix = format!("org.berth.vz.{id}");
        let domain = format!("user/{}", rustix::process::geteuid().as_raw());
        Ok(Self {
            paths,
            domain,
            prefix,
        })
    }

    fn label(&self, vm: VmId) -> String {
        format!("{}.{vm}", self.prefix)
    }

    fn target(&self, vm: VmId) -> String {
        format!("{}/{}", self.domain, self.label(vm))
    }

    fn vm(&self, name: &str) -> Result<VmId, HostError> {
        match UnitKind::parse(&self.paths, name) {
            Some((UnitKind::Vmm, vm)) => Ok(vm),
            _ => Err(unsupported(name)),
        }
    }

    fn bootstrap(
        &self,
        vm: Option<VmId>,
        program: &Path,
        bundle: Option<&Path>,
    ) -> Result<(), HostError> {
        fn text(path: &Path) -> Result<String, HostError> {
            path.to_str()
                .map(escape)
                .ok_or_else(|| HostError::Invalid("launchd requires a UTF-8 path".into()))
        }
        let (label, file, args, keep_alive) = match vm {
            Some(vm) => (
                self.label(vm),
                self.paths.vm_state(&vm).join("runner.plist"),
                format!("<string>vz</string><string>{vm}</string>"),
                "RunAtLoad",
            ),
            None => (
                self.prefix.clone(),
                self.paths.state().join("node.plist"),
                "<string>--backend</string><string>vz</string>".to_owned(),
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
                "<key>BERTH_BUNDLE</key><string>{}</string>",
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
        files::write_atomic(&file, job.as_bytes(), 0o600)?;
        let output = Command::new("/bin/launchctl")
            .args(["bootstrap", &self.domain])
            .arg(&file)
            .output()
            .context("starting", file.display())?;
        check(output)?;
        Ok(())
    }

    fn node(&self) -> String {
        format!("{}/{}", self.domain, self.prefix)
    }

    pub fn start_node(&self, daemon: &Path, bundle: &crate::Bundle) -> Result<bool, HostError> {
        if self.node_state()?.is_some() {
            return Ok(false);
        }
        bundle.vz()?.check()?;
        self.bootstrap(None, daemon, Some(bundle.source()))?;
        Ok(true)
    }

    pub fn stop_node(&self) -> Result<(), HostError> {
        let output = call(&["bootout", &self.node()])?;
        if !output.status.success() && self.node_state()?.is_some() {
            check(output)?;
        }
        Ok(())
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

    fn status(&self, vm: VmId) -> Result<Option<ActiveState>, HostError> {
        let state = Self::query(&self.target(vm))?;
        // launchd can lose the proxy before VZ releases the disks.
        if state.is_none_or(ActiveState::is_down) && helper_alive(&self.paths.vm_state(&vm))? {
            return Ok(Some(ActiveState::Deactivating));
        }
        Ok(state)
    }

    fn signal(&self, unit: &str, signal: &str) -> Result<(), HostError> {
        let vm = self.vm(unit)?;
        if self.status(vm)?.is_none_or(ActiveState::is_down) {
            return Ok(());
        }
        let output = call(&["kill", signal, &self.target(vm)])?;
        if !output.status.success() && self.status(vm)?.is_some_and(|s| !s.is_down()) {
            check(output)?;
        }
        Ok(())
    }

    fn unload(&self, vm: VmId) -> Result<(), HostError> {
        if let Some(state) = self.status(vm)? {
            if !state.is_down() {
                return Err(HostError::Busy(format!("VM {vm} is running")));
            }
            check(call(&["bootout", &self.target(vm)])?)?;
        }
        Ok(())
    }
}

fn helper_alive(state: &Path) -> Result<bool, HostError> {
    use std::fs::{File, TryLockError};
    let path = state.join("vz-machine-id");
    let file = match File::open(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        opened => opened.context("opening", path.display())?,
    };
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error).context("locking", path.display()),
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
        Some("terminating" | "exiting") => Ok(ActiveState::Deactivating),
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
        let vm = self.vm(unit)?;
        if self.status(vm)?.is_some_and(|s| !s.is_down()) {
            return Ok(());
        }
        self.unload(vm)?;
        let launch = current_launch(&self.paths, &vm)?
            .ok_or_else(|| HostError::Missing(format!("launch of VM {vm}")))?;
        let bundle = runtime(&self.paths, &launch)?;
        let vz = bundle.vz()?;
        vz.check()?;
        self.bootstrap(Some(vm), &vz.vmm_proxy, None)
    }

    fn states(&self, pattern: &str) -> Result<Vec<RawUnit>, HostError> {
        let vms = if pattern == format!("{}-*@*.service", self.paths.unit_prefix()) {
            files::entries::<VmId>(&self.paths.vms())?
        } else if let Some((UnitKind::Vmm | UnitKind::Proxy, vm)) =
            UnitKind::parse(&self.paths, pattern)
        {
            vec![vm]
        } else {
            return Ok(Vec::new());
        };
        let mut states = Vec::new();
        for vm in vms {
            if let Some(active) = self.status(vm)? {
                for kind in [UnitKind::Vmm, UnitKind::Proxy] {
                    states.push(RawUnit {
                        name: kind.name(&self.paths, &vm),
                        active,
                    });
                }
            }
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
        self.unload(self.vm(unit)?)
    }
    fn forget(&self, vm: &VmId) -> Result<(), HostError> {
        self.unload(*vm)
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
        Err(unsupported(unit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
