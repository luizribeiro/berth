//! The only source of unit text. In user mode berthd writes these files itself; in system mode the
//! package does, and only the drop-ins of single VMs are written at run time.

use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
};

use berth_privd_proto::{HostMode, RenderedLaunch};
use berth_types::Millis;

use crate::{Bundle, HostError, Paths, UnitKind, error::Context, files};

/// The accounts of berthd and of the relay in system mode. Their groups have the same names.
const DAEMON: &str = "berth";
const RELAY: &str = "berth-relay";

/// Given to systemd on top of what the stop ladder takes by itself.
const STOP_MARGIN: Millis = Millis(30_000);

/// berthd waits for the VMs that start with the host, but VMs that hang must not keep the API away
/// from whoever wants to repair them.
const AUTOSTART_PATIENCE: Millis = Millis(180_000);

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

    pub fn directory(&self) -> &Path {
        &self.directory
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

/// Each instance on a host with accounts has its own, because it limits the memory of its VMs and of
/// no others. systemd puts the slice `a-b` into the slice `a`, so the name of an instance goes in
/// without a dash: otherwise its slice could lie in that of another one, and end with it.
///
/// Those of a user share one. They limit nothing, and systemd never ends a slice by itself.
pub(crate) fn vms_slice(paths: &Paths) -> String {
    match (paths.mode(), paths.instance()) {
        (HostMode::System, Some(instance)) => {
            format!("berth_{}-vms.slice", instance.as_str().replace('-', "_"))
        }
        _ => "berth-vms.slice".to_owned(),
    }
}

/// For what a VM needs beside its VMM. When the VMs together use too much memory, the kernel has to
/// take a VM: these give nothing back, and berth starts them again.
const KEPT_LONGER_THAN_VMS: &str = "OOMScoreAdjust=-900\n";

pub fn relay_unit(paths: &Paths) -> String {
    format!("{}-relay.service", paths.unit_prefix())
}

/// Writes the units of a user, and says whether that changed any. System mode has them from its
/// package.
pub fn install_units(paths: &Paths, units: &[(String, String)]) -> Result<bool, HostError> {
    let directory = paths.units();
    std::fs::create_dir_all(directory).context("creating", directory.display())?;
    let mut changed = false;
    for (name, text) in units {
        changed |= files::write_if_changed(&directory.join(name), text.as_bytes(), 0o600)?;
    }
    Ok(changed)
}

/// Undoes [`install_units`] and removes the drop-ins of single VMs.
pub fn remove_units(paths: &Paths) -> Result<(), HostError> {
    remove_vm_units(paths)?;
    files::remove_file(&paths.units().join(daemon_unit(paths)))?;
    Ok(())
}

/// Everything but the unit of berthd.
pub(crate) fn remove_vm_units(paths: &Paths) -> Result<(), HostError> {
    let directory = paths.units();
    let kinds = UnitKind::ALL.map(|kind| kind.template(paths));
    for name in kinds.iter().chain([&relay_unit(paths)]) {
        files::remove_file(&directory.join(name))?;
    }
    for name in files::entries::<String>(directory)? {
        // Not by prefix: `berth-a-` also begins the units of an instance `a-b`.
        let unit = name.strip_suffix(".d").unwrap_or_default();
        if UnitKind::parse(paths, unit).is_some() {
            files::remove_tree(&directory.join(&name))?;
        }
    }
    Ok(())
}

/// The directories that exist before any request, as a file for systemd-tmpfiles. Only in system
/// mode, where root has to make them.
pub fn render_tmpfiles(paths: &Paths) -> Result<String, HostError> {
    let mut text = String::new();
    for (path, mode, user, group) in [
        // Whoever is not berth has no business in here. Units that run as another account get
        // their part of it mounted.
        (paths.state().to_owned(), "0750", "root", DAEMON),
        (paths.daemon(), "0700", DAEMON, DAEMON),
        (paths.daemon_account(), "0700", DAEMON, DAEMON),
        // The relay reads what berthd writes, through the group that new files inherit.
        (paths.relay(), "2750", DAEMON, RELAY),
        (paths.runtimes(), "0755", "root", "root"),
        (paths.vms(), "0755", "root", "root"),
        (paths.pools(), "0755", "root", "root"),
        // berthd puts its own socket here. With the sticky bit it cannot replace what root made.
        (paths.runtime().to_owned(), "1775", "root", DAEMON),
        (paths.vm_runtimes(), "0755", "root", "root"),
        (paths.gc_roots().to_owned(), "0755", "root", "root"),
    ] {
        let path = value(path.to_str())?;
        let _ = writeln!(text, "d \"{path}\" {mode} {user} {group} -");
    }
    Ok(text)
}

const WRITTEN_BY: &str = "# Written by berth from the current generation.\n[Service]\n";

/// What differs from VM to VM. Template units cannot express it. That of the VMM is the first.
pub(crate) fn drop_ins(launch: &RenderedLaunch) -> [(UnitKind, String); 3] {
    // With less, the network of a heavy VM would wait for a CPU that the VM itself has. With more, a
    // light VM could take the CPUs of others by what it sends.
    let beside = format!("{WRITTEN_BY}CPUWeight={}\n", launch.limits.cpu_weight);
    [
        (UnitKind::Vmm, of_vmm(launch)),
        (UnitKind::Proxy, beside.clone()),
        (UnitKind::Net, beside),
    ]
}

fn of_vmm(launch: &RenderedLaunch) -> String {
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
        "{WRITTEN_BY}\
         MemoryMax={}M\n\
         TasksMax={}\n\
         LimitNOFILE={}\n\
         CPUWeight={}\n\
         TimeoutStartSec={start}\n\
         TimeoutStopSec={stop}\n",
        limits.memory_max, limits.tasks_max, limits.nofile, limits.cpu_weight,
    )
}

/// `next`, but with every limit at least as large as in `current`. The weight is no limit: nothing
/// fails with a lower one.
pub(crate) fn loosen(current: &str, next: &str) -> String {
    let limit = |line: &str| {
        let (name, limit) = line.split_once('=')?;
        let limit = (name != "CPUWeight").then_some(limit)?;
        let limit: u64 = limit.trim_end_matches('M').parse().ok()?;
        Some((name.to_owned(), limit))
    };
    let larger = |line: &str| {
        let (name, new) = limit(line)?;
        let mut lines = current.lines();
        lines.find(|old| limit(old).is_some_and(|(old, limit)| old == name && limit > new))
    };
    next.lines()
        .map(|line| format!("{}\n", larger(line).unwrap_or(line)))
        .collect()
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
            (
                UnitKind::Backup.template(self.paths),
                self.archive("backup", "Read the disks of berth VM %i for a backup")?,
            ),
            (
                UnitKind::Restore.template(self.paths),
                self.archive("restore", "Write the disks of berth VM %i from a backup")?,
            ),
            (relay_unit(self.paths), self.relay()?),
            (daemon_unit(self.paths), self.daemon()?),
        ];
        if self.system {
            units.push((vms_slice(self.paths), self.slice_text()));
            units.push((self.name("kvm.service"), self.kvm()?));
            units.push((self.name("autostart.service"), self.autostart()?));
            units.push((self.name("shutdown.service"), self.shutdown()?));
            for half in [self.privd_core()?, self.privd_storage()?] {
                units.extend(half);
            }
        }
        Ok(units)
    }

    fn name(&self, suffix: &str) -> String {
        format!("{}-{suffix}", self.paths.unit_prefix())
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
             {}\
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
            if self.system {
                self.after_kvm()
            } else {
                String::new()
            },
            self.exec("berth-launch", "--role vmm %i")?,
            self.exec("berth-vmctl", "bringup %i")?,
            self.exec("berth-vmctl", "stop %i")?,
            self.exec("berth-vmctl", "cleanup %i")?,
        );
        text += &self.vm_common("AF_UNIX")?;
        if self.system {
            let pools = value(self.paths.pools().to_str())?;
            let _ = write!(
                text,
                "OOMScoreAdjust=-800\n\
                 PrivateNetwork=yes\n\
                 PrivateIPC=yes\n\
                 # The launcher opens the disks as root and hands them over. The VM's account may not\n\
                 # enter the directories they are in.\n\
                 BindPaths={pools}\n\
                 {HIDDEN_ETC}\
                 PrivateDevices=yes\n\
                 BindPaths=/dev/kvm\n\
                 DeviceAllow=/dev/kvm rw\n\
                 MemoryDenyWriteExecute=yes\n\
                 RestrictNamespaces=yes\n\
                 SystemCallFilter=@system-service\n"
            );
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
             {LAUNCH_REFUSED}\
             RestartSec=1\n",
            self.exec("berth-launch", "--role proxy %i")?,
        );
        text += &self.vm_common("AF_UNIX")?;
        text += "MemoryMax=256M\nTasksMax=64\n";
        if self.system {
            let _ = write!(
                text,
                "{KEPT_LONGER_THAN_VMS}\
                 BindReadOnlyPaths=/run/systemd/notify\n\
                 {HIDDEN_ETC}\
                 PrivateNetwork=yes\n\
                 PrivateIPC=yes\n\
                 PrivateDevices=yes\n\
                 MemoryDenyWriteExecute=yes\n\
                 RestrictNamespaces=yes\n\
                 SystemCallFilter=@system-service\n"
            );
        }
        Ok(text)
    }

    fn net(&self) -> Result<String, HostError> {
        let mut text = format!(
            "[Unit]\n\
             Description=berth user-mode network of VM %i\n\
             StopWhenUnneeded=yes\n\
             StartLimitIntervalSec=0\n\
             {}\
             \n\
             [Service]\n\
             Type=exec\n\
             ExecStart={}\n\
             # A VM without a NIC has nothing to run here, and the launcher exits cleanly.\n\
             Restart=on-failure\n\
             {LAUNCH_REFUSED}\
             RestartSec=1\n",
            if self.system {
                "# passt looks once, when it starts, whether the host has a network and a resolver.\n\
                 After=network-online.target\n"
            } else {
                ""
            },
            self.exec("berth-launch", "--role net %i")?,
        );
        text += &self.vm_common("AF_UNIX AF_INET AF_INET6 AF_NETLINK")?;
        text += "MemoryMax=512M\nTasksMax=16\n";
        if self.system {
            let _ = write!(
                text,
                "{KEPT_LONGER_THAN_VMS}\
                 {HIDDEN_ETC}\
                 BindReadOnlyPaths=-/etc/resolv.conf\n\
                 PrivateIPC=yes\n\
                 PrivateDevices=yes\n\
                 MemoryDenyWriteExecute=yes\n\
                 # passt locks itself into namespaces and an empty root directory.\n\
                 RestrictNamespaces=user mnt ipc uts pid\n\
                 SystemCallFilter=@system-service @mount\n"
            );
        }
        Ok(text)
    }

    fn archive(&self, role: &str, about: &str) -> Result<String, HostError> {
        let mut text = format!(
            "[Unit]\n\
             Description={about}\n\
             StartLimitIntervalSec=0\n\
             \n\
             [Service]\n\
             Type=notify\n\
             ExecStart={}\n\
             Restart=no\n\
             TimeoutStartSec=60\n\
             # The VMs that run come first.\n\
             CPUWeight=20\n\
             IOWeight=20\n",
            self.exec("berth-launch", &format!("--role {role} %i"))?,
        );
        text += &self.vm_common("AF_UNIX")?;
        text += "MemoryMax=1G\nTasksMax=64\n";
        if self.system {
            let pools = value(self.paths.pools().to_str())?;
            let _ = write!(
                text,
                "BindReadOnlyPaths=/run/systemd/notify\n\
                 # As for the VMM: the launcher opens the disks, and nobody else may enter.\n\
                 BindPaths={pools}\n\
                 {HIDDEN_ETC}\
                 PrivateNetwork=yes\n\
                 PrivateIPC=yes\n\
                 PrivateDevices=yes\n\
                 RestrictNamespaces=yes\n\
                 SystemCallFilter=@system-service\n"
            );
        }
        Ok(text)
    }

    /// For every process that runs, or is about to run, as a VM's account.
    fn vm_common(&self, families: &str) -> Result<String, HostError> {
        let mut text = format!(
            "Slice={}\n{}{}",
            vms_slice(self.paths),
            self.environment(&[])?,
            hardening(families)
        );
        if self.system {
            let state = value(self.paths.vms().to_str())?;
            let account = value(self.paths.daemon_account().to_str())?;
            let daemon = value(self.paths.daemon().to_str())?;
            let runtimes = value(self.paths.runtimes().to_str())?;
            let runtime = value(self.paths.vm_runtimes().to_str())?;
            let directory = runtime.strip_prefix("/run/").unwrap_or(&runtime);
            let _ = write!(
                text,
                "{SYSTEM_HARDENING}\
                 # An upgrade of the host never touches a running VM.\n\
                 X-RestartIfChanged=false\n\
                 # Of berth and of the running system, a VM sees its own directories.\n\
                 RuntimeDirectory={directory}/%i\n\
                 RuntimeDirectoryPreserve=yes\n\
                 # PrivateDevices leaves the /dev/shm of the host in place, where files stay.\n\
                 TemporaryFileSystem=/run:ro /var:ro /dev/shm:ro\n\
                 BindPaths={runtime}/%i\n\
                 BindReadOnlyPaths={state}/%i {runtimes} {account}:{daemon}\n\
                 # Whoever reaches the Nix daemon can make it run things.\n\
                 InaccessiblePaths=-/nix/var -/boot -/sys/bus -/sys/firmware -/sys/kernel\n\
                 # The launcher uses these up before it becomes the VM's account. It also creates a\n\
                 # directory with the setgid bit, so RestrictSUIDSGID cannot be set.\n\
                 CapabilityBoundingSet=CAP_CHOWN CAP_DAC_OVERRIDE CAP_FOWNER CAP_FSETID \
                 CAP_SETGID CAP_SETUID CAP_SETPCAP\n"
            );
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
            let state = value(self.paths.state().to_str())?;
            let relay = value(self.paths.relay().to_str())?;
            let _ = write!(
                text,
                "User={RELAY}\n\
                 {SYSTEM_HARDENING}\
                 {UNPRIVILEGED}\
                 # PrivateDevices leaves the /dev/shm of the host in place, where files stay.\n\
                 TemporaryFileSystem={state}:ro /dev/shm:ro\n\
                 # Its account may write only to the log of refusals in here.\n\
                 BindPaths={relay}\n\
                 InaccessiblePaths=-/nix/var\n"
            );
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
             # A node may wait for its address longer than systemd tries by default, and nobody can\n\
             # reach a node that has given up.\n\
             StartLimitIntervalSec=0\n\
             {}\n\
             [Service]\n\
             Type=notify\n\
             ExecStart={}\n\
             Restart=always\n\
             RestartSec=1\n\
             {}{}",
            if self.system {
                self.after_privd()
            } else {
                String::new()
            },
            self.exec("berthd", &args)?,
            self.environment(&[bundle])?,
            hardening("AF_UNIX AF_INET AF_INET6 AF_NETLINK"),
        );
        if self.system {
            let writable = self.words(&[
                self.paths.daemon(),
                self.paths.relay(),
                self.paths.pools(),
                self.paths.runtime().to_owned(),
            ])?;
            let _ = write!(
                text,
                "User={DAEMON}\n\
                 {SYSTEM_HARDENING}\
                 {UNPRIVILEGED}\
                 # The directories below belong to root, except those where berthd has to write.\n\
                 ReadWritePaths={writable}\n\
                 InaccessiblePaths=-/nix/var/nix/daemon-socket\n"
            );
        }
        text += if self.system {
            "\n[Install]\nWantedBy=multi-user.target\n"
        } else {
            "\n[Install]\nWantedBy=default.target\n"
        };
        Ok(text)
    }

    /// A daemon that finds nobody at the sockets ends at once, which fails an upgrade.
    fn after_privd(&self) -> String {
        let sockets = ["core", "storage"].map(|half| self.name(&format!("privd-{half}.socket")));
        let sockets = sockets.join(" ");
        format!("Wants={sockets}\nAfter={sockets}\n")
    }

    fn after_kvm(&self) -> String {
        let kvm = self.name("kvm.service");
        format!("Wants={kvm}\nAfter={kvm}\n")
    }

    fn kvm(&self) -> Result<String, HostError> {
        let udevadm = self.bundle.systemctl()?.with_file_name("udevadm");
        Ok(format!(
            "[Unit]\n\
             Description=Wait until VMs can use KVM\n\
             # Whatever udev does during the boot can keep it from the driver for minutes. Where no driver\n\
             # fits there is nothing to wait for.\n\
             Wants=modprobe@kvm_amd.service modprobe@kvm_intel.service\n\
             After=modprobe@kvm_amd.service modprobe@kvm_intel.service\n\
             ConditionPathExists=/dev/kvm\n\
             \n\
             [Service]\n\
             Type=oneshot\n\
             RemainAfterExit=yes\n\
             # VMs may use the device only after udev has seen it.\n\
             ExecStart={} wait --timeout=120 /dev/kvm\n\
             {}{SYSTEM_HARDENING}\
             CapabilityBoundingSet=\n\
             PrivateIPC=yes\n\
             RestrictNamespaces=yes\n\
             RestrictSUIDSGID=yes\n\
             MemoryDenyWriteExecute=yes\n\
             SystemCallFilter=@system-service\n",
            exec_word(udevadm.to_str())?,
            hardening("AF_UNIX AF_NETLINK"),
        ))
    }

    fn autostart(&self) -> Result<String, HostError> {
        let writable = self.words(&[
            self.paths.vms(),
            self.paths.vm_runtimes(),
            self.paths.units().to_owned(),
        ])?;
        Ok(format!(
            "[Unit]\n\
             Description=Start berth VMs with the host\n\
             # Not after berthd, which a VM does not need. Networks of VMs wait for the target.\n\
             After=local-fs.target\n\
             # berthd starts what is still down, and all of it at once.\n\
             Before={}\n\
             Wants=network-online.target\n\
             \n\
             [Service]\n\
             Type=oneshot\n\
             TimeoutStartSec={}\n\
             RemainAfterExit=yes\n\
             # It would start VMs that somebody has stopped since the host booted.\n\
             X-RestartIfChanged=false\n\
             ExecStart={}\n\
             {}{}{SYSTEM_HARDENING}{ROOT_HELPER}\
             CapabilityBoundingSet=\n\
             ReadWritePaths={writable}\n\
             \n\
             [Install]\n\
             WantedBy=multi-user.target\n",
            daemon_unit(self.paths),
            seconds(AUTOSTART_PATIENCE),
            self.exec("berth-vmctl", "autostart")?,
            self.environment(&[("BERTH_BUNDLE", self.bundle.source().to_str())])?,
            hardening("AF_UNIX"),
        ))
    }

    /// systemd stops it at the same time as the VMs, and that is the only sign that the host goes
    /// down.
    fn shutdown(&self) -> Result<String, HostError> {
        let writable = self.words(&[self.paths.vm_runtimes()])?;
        Ok(format!(
            "[Unit]\n\
             Description=Limit how long berth VMs hold up a shutdown of the host\n\
             # To stop it means that the host goes down. An upgrade or a person does not mean that.\n\
             RefuseManualStop=yes\n\
             X-StopOnRemoval=false\n\
             \n\
             [Service]\n\
             Type=oneshot\n\
             RemainAfterExit=yes\n\
             X-RestartIfChanged=false\n\
             ExecStop={}\n\
             {}{}{SYSTEM_HARDENING}{ROOT_HELPER}\
             CapabilityBoundingSet=\n\
             ReadWritePaths={writable}\n\
             \n\
             [Install]\n\
             WantedBy=multi-user.target\n",
            self.exec("berth-vmctl", "limit-stops")?,
            self.environment(&[])?,
            hardening("AF_UNIX"),
        ))
    }

    fn privd_core(&self) -> Result<[(String, String); 2], HostError> {
        let writable = self.words(&[
            self.paths.vms(),
            self.paths.runtimes(),
            self.paths.vm_runtimes(),
            self.paths.units().to_owned(),
        ])?;
        let gc_roots = value(self.paths.gc_roots().to_str())?;
        self.privd(
            "core",
            "accounts, launch files and units",
            &self.paths.privd_core_socket(),
            &self.after_kvm(),
            &format!(
                "# To remove what VMs leave in their runtime directories.\n\
                 CapabilityBoundingSet=CAP_DAC_OVERRIDE\n\
                 # Tells whether this host can run VMs.\n\
                 BindPaths=-/dev/kvm\n\
                 DeviceAllow=/dev/kvm rw\n\
                 ReadWritePaths={writable} -{gc_roots}\n"
            ),
        )
    }

    fn privd_storage(&self) -> Result<[(String, String); 2], HostError> {
        let pools = self.words(&[self.paths.pools()])?;
        self.privd(
            "storage",
            "volumes and images",
            &self.paths.privd_storage_socket(),
            "",
            &format!(
                "CapabilityBoundingSet=CAP_CHOWN CAP_DAC_OVERRIDE CAP_FOWNER\n\
                 # Or a crash could leave a directory above a pool that berthd may not enter.\n\
                 UMask=0022\n\
                 ReadWritePaths={pools}\n"
            ),
        )
    }

    /// The socket and the service of one half.
    fn privd(
        &self,
        half: &str,
        about: &str,
        socket: &Path,
        order: &str,
        own: &str,
    ) -> Result<[(String, String); 2], HostError> {
        let name = self.name(&format!("privd-{half}"));
        let bundle = ("BERTH_BUNDLE", self.bundle.source().to_str());
        let listen = value(socket.to_str())?;
        let socket = format!(
            "[Unit]\n\
             Description=berth privileged helper for {about}\n\
             \n\
             [Socket]\n\
             ListenStream={listen}\n\
             # The owner of a socket could put another one in its place.\n\
             SocketGroup={DAEMON}\n\
             SocketMode=0660\n\
             \n\
             [Install]\n\
             WantedBy=sockets.target\n"
        );
        let service = format!(
            "[Unit]\n\
             Description=berth privileged helper for {about}\n\
             StartLimitIntervalSec=0\n\
             {order}\
             \n\
             [Service]\n\
             Type=notify\n\
             ExecStart={}\n\
             # berthd asks for the state of its VMs all the time. What changes something is logged.\n\
             LogLevelMax=info\n\
             {}{}{SYSTEM_HARDENING}{ROOT_HELPER}{own}",
            self.exec("berth-privd", &format!("--instance {half}"))?,
            self.environment(&[bundle])?,
            hardening("AF_UNIX"),
        );
        Ok([
            (format!("{name}.socket"), socket),
            (format!("{name}.service"), service),
        ])
    }

    fn words(&self, paths: &[PathBuf]) -> Result<String, HostError> {
        let words: Vec<_> = paths
            .iter()
            .map(|path| value(path.to_str()))
            .collect::<Result<_, _>>()?;
        Ok(words.join(" "))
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
ProtectSystem=strict\n\
ProtectHome=yes\n\
PrivateTmp=yes\n\
ProtectProc=invisible\n\
ProtectClock=yes\n\
ProtectControlGroups=yes\n\
ProtectHostname=yes\n\
ProtectKernelLogs=yes\n\
ProtectKernelModules=yes\n\
ProtectKernelTunables=yes\n\
RestrictRealtime=yes\n\
LockPersonality=yes\n\
KeyringMode=private\n\
SystemCallArchitectures=native\n\
SystemCallErrorNumber=EPERM\n";

/// How berth-launch ends when what it was given is wrong, so another try cannot help.
const LAUNCH_REFUSED: &str = "RestartPreventExitStatus=78\n";

/// For services that run as an account of their own and need nothing from the hardware.
const UNPRIVILEGED: &str = "\
CapabilityBoundingSet=\n\
PrivateDevices=yes\n\
PrivateIPC=yes\n\
RestrictNamespaces=yes\n\
RestrictSUIDSGID=yes\n\
MemoryDenyWriteExecute=yes\n\
SystemCallFilter=@system-service\n";

/// For root's own programs, which only change files and talk to systemd. RestrictSUIDSGID would
/// also forbid openat2, with which they open what less privileged accounts wrote.
const ROOT_HELPER: &str = "\
PrivateNetwork=yes\n\
PrivateDevices=yes\n\
PrivateIPC=yes\n\
RestrictNamespaces=yes\n\
MemoryDenyWriteExecute=yes\n\
SystemCallFilter=@system-service\n";

/// Only passt needs anything from there.
const HIDDEN_ETC: &str = "TemporaryFileSystem=/etc:ro\n";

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
