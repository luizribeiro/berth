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

    fn job(&self, vm: VmId, proxy: &Path) -> Result<String, HostError> {
        let text = |path: &Path| {
            path.to_str()
                .map(escape)
                .ok_or_else(|| HostError::Invalid("launchd requires a UTF-8 path".into()))
        };
        let label = self.label(vm);
        let proxy = text(proxy)?;
        let log = text(&self.paths.vm_state(&vm).join("runner.log"))?;
        let env: String = self
            .paths
            .environment()
            .iter()
            .map(|(name, value)| format!("<key>{name}</key><string>{}</string>", escape(value)))
            .collect();
        Ok(format!(
            r#"<plist version="1.0"><dict>
<key>Label</key><string>{label}</string>
<key>LimitLoadToSessionType</key><string>Background</string>
<key>ProgramArguments</key><array><string>{proxy}</string><string>vz</string><string>{vm}</string></array>
<key>EnvironmentVariables</key><dict>{env}</dict>
<key>StandardErrorPath</key><string>{log}</string>
<key>RunAtLoad</key><true/>
</dict></plist>
"#
        ))
    }

    fn status(&self, vm: VmId) -> Result<Option<ActiveState>, HostError> {
        let output = call(&["print", &self.target(vm)])?;
        let state = if output.status.code() == Some(113) {
            None
        } else {
            Some(parse(&String::from_utf8_lossy(&check(output)?.stdout))?)
        };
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
        let job = self.job(vm, &bundle.vz()?.vmm_proxy)?;
        let file = self.paths.vm_state(&vm).join("runner.plist");
        files::write_atomic(&file, job.as_bytes(), 0o600)?;
        let output = Command::new("/bin/launchctl")
            .args(["bootstrap", &self.domain])
            .arg(file)
            .output()
            .context("starting", vm)?;
        check(output)?;
        Ok(())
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
