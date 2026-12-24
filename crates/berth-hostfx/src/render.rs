//! The only source of unit text. In user mode berthd writes these files itself; in system mode the
//! package does, and only the drop-ins of single VMs are written at run time.

use std::{fmt::Write as _, path::PathBuf};

use berth_privd_proto::{HostMode, RenderedLaunch};
use berth_types::Millis;

use crate::{Bundle, HostError, Paths, UnitKind, error::Context};

/// Given to systemd on top of what the stop ladder takes by itself.
const STOP_MARGIN: Millis = Millis(30_000);

/// berth's own programs. They always come from the installed package, unlike those in a [`Bundle`],
/// which stay the same for as long as a VM runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Programs {
    directory: PathBuf,
}

impl Programs {
    pub fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    /// The directory of the running program.
    pub fn beside_current() -> Result<Self, HostError> {
        let program = std::env::current_exe().context("finding", "the running program")?;
        let directory = program
            .parent()
            .ok_or_else(|| HostError::Invalid("the running program has no directory".into()))?;
        Ok(Self::new(directory.to_owned()))
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.directory.join(name)
    }
}

/// File name and content of every unit.
pub fn render_units(
    paths: &Paths,
    bundle: &Bundle,
    programs: &Programs,
) -> Result<Vec<(String, String)>, HostError> {
    let render = Render {
        paths,
        bundle,
        programs,
        system: paths.mode() == HostMode::System,
    };
    render.all()
}

pub fn daemon_unit(paths: &Paths) -> String {
    match paths.instance() {
        Some(instance) => format!("berthd-{instance}.service"),
        None => "berthd.service".to_owned(),
    }
}

pub fn relay_unit(paths: &Paths) -> String {
    format!("{}-relay.service", paths.unit_prefix())
}

/// What differs from VM to VM. Template units cannot express it.
pub(crate) fn drop_in(launch: &RenderedLaunch) -> String {
    let limits = &launch.limits;
    let start = seconds(launch.bringup_timeout.saturating_add(STOP_MARGIN));
    let stop = seconds(
        launch
            .stop
            .graceful
            .saturating_add(launch.stop.quit_grace)
            .saturating_add(STOP_MARGIN),
    );
    format!(
        "# Written by berth from the current generation.\n\
         [Service]\n\
         MemoryMax={}M\n\
         TasksMax={}\n\
         LimitNOFILE={}\n\
         CPUWeight={}\n\
         TimeoutStartSec={start}\n\
         TimeoutStopSec={stop}\n",
        limits.memory_max, limits.tasks_max, limits.nofile, limits.cpu_weight,
    )
}

fn seconds(wait: Millis) -> u64 {
    wait.0.div_ceil(1000)
}

struct Render<'a> {
    paths: &'a Paths,
    bundle: &'a Bundle,
    programs: &'a Programs,
    system: bool,
}

impl Render<'_> {
    fn all(&self) -> Result<Vec<(String, String)>, HostError> {
        let mut units = vec![
            (UnitKind::Vmm.template(self.paths), self.vmm()?),
            (UnitKind::Proxy.template(self.paths), self.proxy()?),
            (UnitKind::Net.template(self.paths), self.net()?),
            (self.slice(), self.slice_text()),
            (relay_unit(self.paths), self.relay()?),
            (daemon_unit(self.paths), self.daemon()?),
        ];
        if self.system {
            units.push((self.name("autostart.service"), self.autostart()?));
            for (half, about, socket, capabilities) in [
                (
                    "core",
                    "accounts, launch files and units",
                    self.paths.privd_core_socket(),
                    // To remove what VMs leave in their runtime directories.
                    "CAP_DAC_OVERRIDE",
                ),
                (
                    "storage",
                    "volumes and images",
                    self.paths.privd_storage_socket(),
                    "CAP_CHOWN CAP_DAC_OVERRIDE CAP_FOWNER",
                ),
            ] {
                let name = self.name(&format!("privd-{half}"));
                let listen = value(socket.to_str())?;
                units.push((
                    format!("{name}.socket"),
                    format!(
                        "[Unit]\n\
                         Description=berth privileged helper for {about}\n\
                         \n\
                         [Socket]\n\
                         ListenStream={listen}\n\
                         SocketUser=berth\n\
                         SocketMode=0600\n\
                         \n\
                         [Install]\n\
                         WantedBy=sockets.target\n"
                    ),
                ));
                units.push((
                    format!("{name}.service"),
                    self.privd(half, about, capabilities)?,
                ));
            }
        }
        Ok(units)
    }

    fn name(&self, suffix: &str) -> String {
        format!("{}-{suffix}", self.paths.unit_prefix())
    }

    fn slice(&self) -> String {
        self.name("vms.slice")
    }

    fn slice_text(&self) -> String {
        "[Unit]\nDescription=Virtual machines of berth\nBefore=slices.target\n".to_owned()
    }

    fn vmm(&self) -> Result<String, HostError> {
        let proxy = self.name("vmm-proxy@%i.service");
        let net = self.name("net@%i.service");
        let mut text = format!(
            "[Unit]\n\
             Description=berth VM %i\n\
             Wants={proxy} {net}\n\
             # At power-off systemd stops the VM first, so the proxy can still ask it to shut down.\n\
             After={proxy} {net}\n\
             \n\
             [Service]\n\
             Type=exec\n\
             ExecStart={}\n\
             ExecStartPost={}\n\
             ExecStop={}\n\
             ExecStopPost={}\n\
             KillMode=mixed\n\
             # Whether to start again depends on the run strategy, which berthd knows.\n\
             Restart=no\n",
            self.exec("berth-launch", "--role vmm %i")?,
            self.exec("berth-vmctl", "bringup %i")?,
            self.exec("berth-vmctl", "stop %i")?,
            self.exec("berth-vmctl", "cleanup %i")?,
        );
        text += &self.vm_common("AF_UNIX")?;
        if self.system {
            text += "OOMScoreAdjust=-800\n\
                     PrivateNetwork=yes\n\
                     DevicePolicy=closed\n\
                     DeviceAllow=/dev/kvm rw\n\
                     RestrictNamespaces=yes\n";
        }
        Ok(text)
    }

    fn proxy(&self) -> Result<String, HostError> {
        let mut text = format!(
            "[Unit]\n\
             Description=berth control proxy of VM %i\n\
             StopWhenUnneeded=yes\n\
             StartLimitIntervalSec=0\n\
             \n\
             [Service]\n\
             Type=notify\n\
             ExecStart={}\n\
             Restart=always\n\
             RestartSec=1\n",
            self.exec("berth-launch", "--role proxy %i")?,
        );
        text += &self.vm_common("AF_UNIX")?;
        text += "MemoryMax=256M\nTasksMax=64\n";
        if self.system {
            text += "PrivateNetwork=yes\nDevicePolicy=closed\nRestrictNamespaces=yes\n";
        }
        Ok(text)
    }

    fn net(&self) -> Result<String, HostError> {
        let mut text = format!(
            "[Unit]\n\
             Description=berth user-mode network of VM %i\n\
             StopWhenUnneeded=yes\n\
             StartLimitIntervalSec=0\n\
             \n\
             [Service]\n\
             Type=exec\n\
             ExecStart={}\n\
             # A VM without a NIC has nothing to run here, and the launcher exits cleanly.\n\
             Restart=on-failure\n\
             RestartSec=1\n",
            self.exec("berth-launch", "--role net %i")?,
        );
        text += &self.vm_common("AF_UNIX AF_INET AF_INET6 AF_NETLINK")?;
        text += "MemoryMax=512M\nTasksMax=16\n";
        if self.system {
            text += "DevicePolicy=closed\n";
        }
        Ok(text)
    }

    /// For every process that runs, or is about to run, as a VM's account.
    fn vm_common(&self, families: &str) -> Result<String, HostError> {
        let mut text = format!(
            "Slice={}\n{}{}",
            self.slice(),
            self.environment(&[])?,
            hardening(families)
        );
        if self.system {
            text += SYSTEM_HARDENING;
            text += "# The launcher uses these up before it becomes the VM's account. It also creates a\n\
                     # directory with the setgid bit, so RestrictSUIDSGID cannot be set.\n\
                     CapabilityBoundingSet=CAP_CHOWN CAP_DAC_OVERRIDE CAP_FOWNER CAP_FSETID \
                     CAP_SETGID CAP_SETUID CAP_SETPCAP\n";
        }
        Ok(text)
    }

    fn relay(&self) -> Result<String, HostError> {
        let config = self.paths.relay().join("config.toml");
        let mut text = format!(
            "[Unit]\n\
             Description=berth relay\n\
             After=network.target\n\
             \n\
             [Service]\n\
             Type=notify\n\
             ExecStart={} --config {}\n\
             Restart=on-failure\n\
             RestartSec=2\n\
             MemoryMax=512M\n\
             TasksMax=64\n\
             {}",
            exec_word(self.programs.path("berth-relay").to_str())?,
            exec_word(config.to_str())?,
            hardening("AF_UNIX AF_INET AF_INET6 AF_NETLINK"),
        );
        if self.system {
            text += "User=berth-relay\nPrivateDevices=yes\nCapabilityBoundingSet=\nRestrictSUIDSGID=yes\n";
            text += SYSTEM_HARDENING;
        }
        Ok(text)
    }

    fn daemon(&self) -> Result<String, HostError> {
        let bundle = ("BERTH_BUNDLE", self.bundle.source().to_str());
        let mode = if self.system { "system" } else { "user" };
        let mut args = format!("run --mode {mode}");
        if let Some(instance) = self.paths.instance() {
            let _ = write!(args, " --instance {instance}");
        }
        let mut text = format!(
            "[Unit]\n\
             # Nothing ties a VM to this unit: VMs outlive it.\n\
             Description=berth daemon\n\
             After=network.target\n\
             \n\
             [Service]\n\
             Type=notify\n\
             ExecStart={}\n\
             Restart=always\n\
             RestartSec=1\n\
             {}{}",
            self.exec("berthd", &args)?,
            self.environment(&[bundle])?,
            hardening("AF_UNIX AF_INET AF_INET6 AF_NETLINK"),
        );
        if self.system {
            text +=
                "User=berth\nPrivateDevices=yes\nCapabilityBoundingSet=\nRestrictSUIDSGID=yes\n";
            text += SYSTEM_HARDENING;
        }
        text += if self.system {
            "\n[Install]\nWantedBy=multi-user.target\n"
        } else {
            "\n[Install]\nWantedBy=default.target\n"
        };
        Ok(text)
    }

    fn autostart(&self) -> Result<String, HostError> {
        Ok(format!(
            "[Unit]\n\
             Description=Start berth VMs with the host\n\
             # Not after berthd and not after the network is up: a VM may be the network.\n\
             After=local-fs.target\n\
             \n\
             [Service]\n\
             Type=oneshot\n\
             RemainAfterExit=yes\n\
             ExecStart={}\n\
             {}{}{SYSTEM_HARDENING}\
             \n\
             [Install]\n\
             WantedBy=multi-user.target\n",
            self.exec("berth-vmctl", "autostart")?,
            self.environment(&[])?,
            hardening("AF_UNIX"),
        ))
    }

    fn privd(&self, half: &str, about: &str, capabilities: &str) -> Result<String, HostError> {
        let bundle = ("BERTH_BUNDLE", self.bundle.source().to_str());
        Ok(format!(
            "[Unit]\n\
             Description=berth privileged helper for {about}\n\
             \n\
             [Service]\n\
             Type=notify\n\
             ExecStart={}\n\
             {}{}{SYSTEM_HARDENING}\
             PrivateNetwork=yes\n\
             PrivateDevices=yes\n\
             RestrictSUIDSGID=yes\n\
             CapabilityBoundingSet={capabilities}\n",
            self.exec("berth-privd", &format!("--instance {half}"))?,
            self.environment(&[bundle])?,
            hardening("AF_UNIX"),
        ))
    }

    fn exec(&self, program: &str, args: &str) -> Result<String, HostError> {
        Ok(format!(
            "{} {args}",
            exec_word(self.programs.path(program).to_str())?
        ))
    }

    fn environment(&self, more: &[(&str, Option<&str>)]) -> Result<String, HostError> {
        let own = self
            .paths
            .environment()
            .iter()
            .map(|(name, value)| (name.as_str(), Some(value.as_str())));
        own.chain(more.iter().copied())
            .map(|(name, text)| Ok(format!("Environment=\"{name}={}\"\n", value(text)?)))
            .collect()
    }
}

fn hardening(families: &str) -> String {
    format!(
        "NoNewPrivileges=yes\n\
         LimitCORE=0\n\
         UMask=0077\n\
         RestrictAddressFamilies={families}\n"
    )
}

/// A user's own systemd cannot apply these.
const SYSTEM_HARDENING: &str = "\
ProtectHome=yes\n\
PrivateTmp=yes\n\
ProtectClock=yes\n\
ProtectControlGroups=yes\n\
ProtectHostname=yes\n\
ProtectKernelLogs=yes\n\
ProtectKernelModules=yes\n\
ProtectKernelTunables=yes\n\
RestrictRealtime=yes\n\
LockPersonality=yes\n\
SystemCallArchitectures=native\n";

/// systemd expands `%` in every setting.
fn value(text: Option<&str>) -> Result<String, HostError> {
    let text = text
        .filter(|text| !text.contains(char::is_control))
        .ok_or_else(|| HostError::Invalid("a path in a unit is not plain text".into()))?;
    Ok(text
        .replace('%', "%%")
        .replace('\\', "\\\\")
        .replace('"', "\\\""))
}

/// One word of a command line, where systemd also expands `$`.
fn exec_word(text: Option<&str>) -> Result<String, HostError> {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+=:@,".contains(c);
    let escaped = value(text)?.replace('$', "$$");
    Ok(if text.is_some_and(|text| text.chars().all(plain)) {
        escaped
    } else {
        format!("\"{escaped}\"")
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn unusual_paths_are_quoted_for_systemd() {
        let word = |text| exec_word(Some(text)).unwrap();
        assert_eq!(word("/nix/store/x-1.0/bin/y"), "/nix/store/x-1.0/bin/y");
        assert_eq!(word("/a b/$c/%d"), "\"/a b/$$c/%%d\"");
        assert_eq!(word("/a\"b\\c"), "\"/a\\\"b\\\\c\"");
        exec_word(Some("/a\nExecStart=/bin/sh")).unwrap_err();
        exec_word(None).unwrap_err();
    }

    #[test]
    fn programs_are_found_in_one_directory() {
        let programs = Programs::new("/opt/berth/bin".into());
        assert_eq!(
            programs.path("berth-launch"),
            Path::new("/opt/berth/bin/berth-launch")
        );
        assert!(Programs::beside_current().unwrap().path("x").is_absolute());
    }
}
