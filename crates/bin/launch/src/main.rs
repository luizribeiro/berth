//! The only program of berth that changes its account. It reads what berth applied for a VM, opens
//! what the VM may use, gives up every privilege, and becomes the VMM, the network, the proxy, or
//! the program that reads and writes the disks for backups.

mod archive;
mod descriptors;
mod files;
mod net;
mod privileges;
mod qcow2;
mod vmm;

use std::{
    ffi::OsString,
    fmt,
    os::unix::process::CommandExt,
    process::{Command, ExitCode, Stdio},
};

use anyhow::{Context, anyhow, bail};
use berth_hostfx::{
    Bundle, HostError, Paths, ProcessEnv, current_launch, lock_for_start, prepare_runtime, runtime,
};
use berth_privd_proto::{ArchiveKind, BundleProgram, LaunchError, RenderedLaunch};
use berth_types::VmId;

const USAGE: &str = "usage: roost-launch --role vmm|net|proxy|backup|restore <vm>";

/// `EX_CONFIG`: starting again would not help.
const REFUSED: u8 = 78;
const FAILED: u8 = 1;

/// Something here is not what berth wrote, so nothing may run with it.
#[derive(Debug)]
struct Refused(String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "refused to start: {}", self.0)
    }
}

impl std::error::Error for Refused {}

fn refused(reason: impl Into<String>) -> anyhow::Error {
    Refused(reason.into()).into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Vmm,
    Net,
    Proxy,
    Archive(ArchiveKind),
}

struct Launcher {
    paths: Paths,
    vm: VmId,
    launch: RenderedLaunch,
    bundle: Bundle,
}

fn main() -> ExitCode {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    let error = match run(&args) {
        Ok(()) => return ExitCode::SUCCESS,
        Err(error) => error,
    };
    eprintln!("roost-launch: {error:#}");
    ExitCode::from(if is_refusal(&error) { REFUSED } else { FAILED })
}

fn is_refusal(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.is::<Refused>()
            || cause.is::<LaunchError>()
            || matches!(cause.downcast_ref(), Some(HostError::Invalid(_)))
    })
}

fn parse(args: &[OsString]) -> Option<(Role, VmId)> {
    let [flag, role, vm] = args else { return None };
    let role = match role.to_str()? {
        "vmm" => Role::Vmm,
        "net" => Role::Net,
        "proxy" => Role::Proxy,
        "backup" => Role::Archive(ArchiveKind::Read),
        "restore" => Role::Archive(ArchiveKind::Write),
        _ => return None,
    };
    (flag == "--role").then_some((role, vm.to_str()?.parse().ok()?))
}

/// Returns only without a program to become.
fn run(args: &[OsString]) -> anyhow::Result<()> {
    let (role, vm) = parse(args).ok_or_else(|| anyhow!(USAGE))?;
    descriptors::close_inherited_on_exec()?;
    let paths = Paths::from_env(&ProcessEnv)?;
    // Before anything of a launch file: a VM that is being restored may not have one yet.
    if let Role::Archive(kind) = role {
        return archive::run(&paths, &vm, kind);
    }
    let lock = lock_for_start(&paths, &vm).map_err(|error| match error {
        HostError::Busy(reason) => refused(reason),
        error => error.into(),
    })?;
    let launcher = Launcher::load(paths, vm)?;
    prepare_runtime(&launcher.paths, &launcher.vm)?;
    match role {
        Role::Vmm => vmm::run(&launcher, lock),
        Role::Net => {
            drop(lock);
            net::run(&launcher)
        }
        Role::Proxy | Role::Archive(_) => {
            drop(lock);
            launcher.proxy()
        }
    }
}

impl Launcher {
    fn load(paths: Paths, vm: VmId) -> anyhow::Result<Self> {
        let applied = paths.current(&vm).join("launch.bin");
        let missing = || format!("VM {vm} has no applied generation");
        if !applied.try_exists().with_context(missing)? {
            bail!(missing());
        }
        // Nobody reads what somebody else may have written, not even to see whether it is valid.
        files::check_owner(&applied)?;
        let launch = current_launch(&paths, &vm)?.with_context(missing)?;
        files::check_owner(&paths.uid_file(&vm))?;
        if launch.vm != vm {
            return Err(refused(format!(
                "this launch file belongs to VM {}",
                launch.vm
            )));
        }
        files::check_owner(&paths.runtime_file(&launch.runtime))?;
        let bundle = runtime(&paths, &launch)?;
        Ok(Self {
            paths,
            vm,
            launch,
            bundle,
        })
    }

    /// `program` without an environment, and without anything to read.
    fn command(&self, program: BundleProgram) -> anyhow::Result<Command> {
        let path = self
            .bundle
            .program(program)
            .ok_or_else(|| refused(format!("this runtime has no {program:?}")))?;
        let mut command = Command::new(path);
        command.env_clear().stdin(Stdio::null());
        Ok(command)
    }

    fn proxy(&self) -> anyhow::Result<()> {
        privileges::drop_to_vm(&self.paths, &self.vm)?;
        let mut command = self.command(BundleProgram::VmmProxy)?;
        command
            .arg(self.vm.to_string())
            .envs(self.paths.environment().iter().cloned())
            // systemd waits for the proxy to say that it is ready.
            .envs(std::env::var_os("NOTIFY_SOCKET").map(|socket| ("NOTIFY_SOCKET", socket)));
        become_program(command)
    }
}

fn become_program(mut command: Command) -> anyhow::Result<()> {
    let error = command.exec();
    let program = command.get_program().display().to_string();
    bail!("starting {program}: {error}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_name_a_role_and_a_vm() {
        let vm = "01234567-89ab-7def-8123-456789abcdef";
        let args = |args: &[&str]| args.iter().map(Into::into).collect::<Vec<OsString>>();
        for (name, role) in [
            ("vmm", Role::Vmm),
            ("net", Role::Net),
            ("proxy", Role::Proxy),
            ("backup", Role::Archive(ArchiveKind::Read)),
            ("restore", Role::Archive(ArchiveKind::Write)),
        ] {
            let parsed = parse(&args(&["--role", name, vm]));
            assert_eq!(parsed, Some((role, vm.parse().unwrap())));
        }
        for wrong in [
            &["--role", "root", vm][..],
            &["--role", "vmm"],
            &["--role", "vmm", "../../etc"],
            &["--rule", "vmm", vm],
            &["--role", "vmm", vm, "more"],
        ] {
            assert_eq!(parse(&args(wrong)), None);
        }
    }

    #[test]
    fn a_refusal_is_told_from_a_failure() {
        assert!(is_refusal(&refused("x").context("more")));
        assert!(is_refusal(&HostError::Invalid("x".into()).into()));
        assert!(is_refusal(&anyhow::Error::from(LaunchError::Malformed)));
        assert!(!is_refusal(&HostError::Missing("x".into()).into()));
        assert!(!is_refusal(&anyhow!("x")));
    }
}
