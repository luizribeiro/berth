//! What must hold for a launch whoever rendered it. Lowering tests, roost-privd and the launcher
//! use the same rules.

use std::collections::BTreeSet;

use roost_types::{Generation, MAX_GRACEFUL_SECONDS, Millis};

use crate::{
    Arg, BundleProgram, LaunchProcess, LaunchResourceKind, NetProcess, ProcessRole, RenderedLaunch,
    SidecarRole, SlotName, SocketFile, VolumeFormat, frame,
};

pub const MAX_LAUNCH: usize = 256 << 10;
pub const LAUNCH_VERSION: u16 = 3;

const FIRST_FD: usize = 3;
const MAX_ARGS: usize = 1024;
const MAX_LITERAL: usize = 4096;
const MAX_RESOURCES: usize = 64;
const MAX_FORWARDS: usize = 64;
const MAX_BRINGUP: Millis = Millis(24 * 60 * 60 * 1000);
/// Of a stop, whether the VM's own definition or somebody who stops it says how long it takes.
pub const MAX_GRACEFUL: Millis = Millis(MAX_GRACEFUL_SECONDS as u64 * 1000);
/// It comes on top of the time that the host gives its VMs when it shuts down.
const MAX_QUIT_GRACE: Millis = Millis(60_000);
/// The only absolute paths a literal may hold: they name descriptors, not files.
const DESCRIPTOR_PATHS: [&str; 2] = ["/dev/fdset/", "/dev/fd/"];

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LaunchError {
    #[error("launch file version {0} is not supported")]
    Version(u16),
    #[error("the launch file is damaged or larger than {MAX_LAUNCH} bytes")]
    Malformed,
    #[error("the launch is not valid: {0}")]
    Invalid(String),
}

fn invalid(reason: impl Into<String>) -> LaunchError {
    LaunchError::Invalid(reason.into())
}

fn ensure(condition: bool, reason: &str) -> Result<(), LaunchError> {
    if condition {
        Ok(())
    } else {
        Err(invalid(reason))
    }
}

impl RenderedLaunch {
    pub fn to_bytes(&self) -> Result<Vec<u8>, LaunchError> {
        self.validate()?;
        let bytes = postcard::to_stdvec(self).map_err(|_| LaunchError::Malformed)?;
        if bytes.len() > MAX_LAUNCH {
            return Err(LaunchError::Malformed);
        }
        Ok(bytes)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, LaunchError> {
        if bytes.len() > MAX_LAUNCH {
            return Err(LaunchError::Malformed);
        }
        let (version, _) =
            postcard::take_from_bytes::<u16>(bytes).map_err(|_| LaunchError::Malformed)?;
        if version != LAUNCH_VERSION {
            return Err(LaunchError::Version(version));
        }
        let launch: Self = frame::decode(bytes).map_err(|_| LaunchError::Malformed)?;
        launch.validate()?;
        Ok(launch)
    }

    /// The number that the descriptor of `slot` has in the VMM.
    pub fn fd(&self, slot: &SlotName) -> Option<usize> {
        self.resources
            .iter()
            .position(|resource| resource.slot == *slot)
            .map(|index| FIRST_FD + index)
    }

    /// The arguments of `process`, one of this launch, as the kernel gets them. `socket` gives the
    /// path of a socket in the VM's private directory.
    pub fn argv(
        &self,
        process: &LaunchProcess,
        socket: &dyn Fn(SocketFile) -> String,
    ) -> Result<Vec<String>, LaunchError> {
        process
            .argv
            .iter()
            .map(|arg| self.argument(arg, socket))
            .collect()
    }

    fn argument(
        &self,
        arg: &Arg,
        socket: &dyn Fn(SocketFile) -> String,
    ) -> Result<String, LaunchError> {
        match arg {
            Arg::Lit(text) => Ok(text.clone()),
            Arg::Fd(slot) | Arg::FdSet(slot) => self
                .fd(slot)
                .map(|fd| fd.to_string())
                .ok_or_else(|| invalid(format!("no resource is called {slot}"))),
            Arg::RuntimePath(file) => Ok(socket(*file)),
            Arg::Joined(parts) => parts
                .iter()
                .map(|part| self.argument(part, socket))
                .collect(),
        }
    }

    pub fn validate(&self) -> Result<(), LaunchError> {
        if self.v != LAUNCH_VERSION {
            return Err(LaunchError::Version(self.v));
        }
        ensure(self.generation > Generation(0), "generations start at 1")?;
        ensure(
            (1..=32).contains(&self.backend.len())
                && self
                    .backend
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "the backend's name must be 1 to 32 characters from a-z, 0-9 and '-'",
        )?;
        ensure(
            self.bringup_timeout <= MAX_BRINGUP,
            "a VM gets more than a day to start",
        )?;
        ensure(
            self.stop.quit_grace <= MAX_QUIT_GRACE,
            "the VMM gets more than a minute to end",
        )?;
        ensure(
            self.stop.graceful <= MAX_GRACEFUL,
            "the guest gets more than an hour to shut down",
        )?;
        self.validate_limits()?;
        let slots = self.validate_resources()?;
        self.validate_processes(&slots)?;
        self.net.as_ref().map_or(Ok(()), NetProcess::validate)
    }

    fn validate_limits(&self) -> Result<(), LaunchError> {
        let limits = &self.limits;
        ensure(
            limits.memory_max.0 > 0 && limits.memory_max.checked_bytes().is_some(),
            "the memory limit is out of range",
        )?;
        ensure(limits.tasks_max > 0, "the task limit is zero")?;
        ensure(
            (64..=1 << 20).contains(&limits.nofile),
            "the descriptor limit is out of range",
        )?;
        ensure(
            (1..=10_000).contains(&limits.cpu_weight),
            "the CPU weight is out of range",
        )
    }

    fn validate_resources(&self) -> Result<BTreeSet<&SlotName>, LaunchError> {
        ensure(self.resources.len() <= MAX_RESOURCES, "too many resources")?;
        let mut slots = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut images = BTreeSet::new();
        let mut bases = BTreeSet::new();
        for resource in &self.resources {
            let slot = &resource.slot;
            if !slots.insert(slot) {
                return Err(invalid(format!("two resources are called {slot}")));
            }
            let identity = match &resource.kind {
                LaunchResourceKind::Kvm => "kvm".to_owned(),
                LaunchResourceKind::FirmwareCode => "firmware".to_owned(),
                LaunchResourceKind::Image { digest, .. } => {
                    images.insert(*digest);
                    digest.to_string()
                }
                LaunchResourceKind::Volume { volume, format, .. } => {
                    if let VolumeFormat::Overlay { base, size } = format {
                        ensure(
                            size.0 > 0 && size.checked_bytes().is_some(),
                            "the size of an overlay is out of range",
                        )?;
                        bases.insert(*base);
                    }
                    volume.to_string()
                }
                LaunchResourceKind::Nvram { volume } | LaunchResourceKind::Seed { volume } => {
                    volume.to_string()
                }
                LaunchResourceKind::Listener { socket } => {
                    ensure(
                        matches!(
                            socket,
                            SocketFile::Qmp | SocketFile::Events | SocketFile::Serial
                        ),
                        "another process binds this socket",
                    )?;
                    socket.file_name().to_owned()
                }
            };
            if !seen.insert(identity) {
                return Err(invalid(format!("{slot} repeats another resource")));
            }
        }
        ensure(bases.is_subset(&images), "an overlay lacks its base image")?;
        Ok(slots)
    }

    fn validate_processes(&self, slots: &BTreeSet<&SlotName>) -> Result<(), LaunchError> {
        ensure(
            self.vmm.role == ProcessRole::Vmm
                && matches!(
                    self.vmm.program,
                    BundleProgram::Qemu | BundleProgram::CloudHypervisor | BundleProgram::Vz
                ),
            "the main process is not a VMM",
        )?;
        validate_argv(&self.vmm, slots)?;
        let mut roles = BTreeSet::new();
        for sidecar in &self.sidecars {
            ensure(
                sidecar.role == ProcessRole::Sidecar(SidecarRole::Vsock)
                    && sidecar.program == BundleProgram::VhostDeviceVsock,
                "a sidecar runs a program that its role does not allow",
            )?;
            ensure(roles.insert(sidecar.role), "two sidecars have one role")?;
            // Only the VMM inherits descriptors, so a sidecar can never hold a disk.
            validate_argv(sidecar, &BTreeSet::new())?;
        }
        Ok(())
    }
}

impl NetProcess {
    fn validate(&self) -> Result<(), LaunchError> {
        ensure(self.mac.is_unicast(), "the MAC address is not unicast")?;
        ensure(self.forwards.len() <= MAX_FORWARDS, "too many forwards")?;
        let mut taken = BTreeSet::new();
        for forward in &self.forwards {
            ensure(
                forward.host.port() != 0 && forward.guest_port != 0,
                "a forwarded port is zero",
            )?;
            ensure(
                taken.insert((forward.protocol, forward.host)),
                "two forwards share a host port",
            )?;
        }
        Ok(())
    }
}

fn validate_argv(process: &LaunchProcess, slots: &BTreeSet<&SlotName>) -> Result<(), LaunchError> {
    ensure(process.argv.len() <= MAX_ARGS, "too many arguments")?;
    process.argv.iter().try_for_each(|arg| match arg {
        Arg::Joined(parts) => {
            ensure(parts.len() <= MAX_ARGS, "too many parts in an argument")?;
            parts.iter().try_for_each(|part| validate_part(part, slots))
        }
        part => validate_part(part, slots),
    })
}

fn validate_part(part: &Arg, slots: &BTreeSet<&SlotName>) -> Result<(), LaunchError> {
    match part {
        Arg::Lit(text) => validate_literal(text),
        Arg::Fd(slot) | Arg::FdSet(slot) => ensure(
            slots.contains(slot),
            "an argument names a descriptor that the process does not get",
        ),
        Arg::RuntimePath(_) => Ok(()),
        Arg::Joined(_) => Err(invalid("a joined argument inside another")),
    }
}

/// A path in a literal would let the caller choose a file, so only descriptors may be named.
fn validate_literal(text: &str) -> Result<(), LaunchError> {
    ensure(text.len() <= MAX_LITERAL, "an argument is too long")?;
    ensure(
        !text.chars().any(char::is_control),
        "an argument has a control character",
    )?;
    let mut rest = text;
    while let Some(slash) = rest.find('/') {
        let after = DESCRIPTOR_PATHS
            .iter()
            .find_map(|prefix| rest[slash..].strip_prefix(prefix))
            .filter(|after| after.is_empty() || after.starts_with(|c: char| c.is_ascii_digit()));
        rest = after.ok_or_else(|| invalid("an argument has a path"))?;
    }
    Ok(())
}
