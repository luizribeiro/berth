use std::{fmt, net::SocketAddrV4, str::FromStr};

use berth_types::{
    Blake3, DeviceSlot, Generation, GiB, ImageFormat, Mac, MiB, Millis, ParseError, Protocol,
    Reach, RuntimeId, Sha256, VmId, VolumeId,
};
use serde::{Deserialize, Serialize};

/// Names a file descriptor in a launch.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SlotName(String);

impl SlotName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SlotName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for SlotName {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, ParseError> {
        let valid = (1..=32).contains(&text.len())
            && text
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if valid {
            Ok(Self(text.to_owned()))
        } else {
            Err(ParseError::new(
                "SlotName",
                "must be 1 to 32 characters from a-z, 0-9 and '-'",
            ))
        }
    }
}

impl Serialize for SlotName {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for SlotName {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// One generation of a VM, ready to launch: `gen/<n>/launch.bin`. Backend-neutral, and the only
/// thing the launcher and berth-privd understand about a VM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedLaunch {
    pub v: u16,
    pub vm: VmId,
    pub generation: Generation,
    /// The bundle whose programs run this generation, also after berth was upgraded.
    pub runtime: RuntimeId,
    pub vmm: LaunchProcess,
    pub sidecars: Vec<LaunchProcess>,
    pub net: Option<NetProcess>,
    /// The k-th resource that is a file descriptor becomes fd `3 + k`.
    pub resources: Vec<LaunchResource>,
    pub limits: LaunchLimits,
    pub bringup_timeout: Millis,
    pub stop: LaunchStop,
    pub backend: String,
    pub native_digest: Blake3,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchProcess {
    pub role: ProcessRole,
    pub program: BundleProgram,
    pub argv: Vec<Arg>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ProcessRole {
    Vmm,
    Sidecar(SidecarRole),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidecarRole {
    Vsock,
}

/// Resolved through the root-owned runtime file, so a caller can never name a program path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BundleProgram {
    Qemu,
    CloudHypervisor,
    VhostDeviceVsock,
    Passt,
    VmmProxy,
    Vz,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "WireArg")]
pub enum Arg {
    Lit(String),
    /// The descriptor's number.
    Fd(SlotName),
    /// The QEMU fd set that holds the descriptor. It has the descriptor's number.
    FdSet(SlotName),
    RuntimePath(SocketFile),
    /// Parts of one argument, none of them `Joined` again.
    Joined(Vec<Arg>),
}

/// What [`Arg`] is read from. Without recursion, a short frame cannot exhaust the stack of the
/// privileged process.
#[derive(Deserialize)]
#[serde(rename = "Arg")]
enum WireArg {
    Lit(String),
    Fd(SlotName),
    FdSet(SlotName),
    RuntimePath(SocketFile),
    Joined(Vec<WirePart>),
}

#[derive(Deserialize)]
enum WirePart {
    Lit(String),
    Fd(SlotName),
    FdSet(SlotName),
    RuntimePath(SocketFile),
}

impl From<WireArg> for Arg {
    fn from(arg: WireArg) -> Self {
        match arg {
            WireArg::Lit(text) => Self::Lit(text),
            WireArg::Fd(slot) => Self::Fd(slot),
            WireArg::FdSet(slot) => Self::FdSet(slot),
            WireArg::RuntimePath(socket) => Self::RuntimePath(socket),
            WireArg::Joined(parts) => Self::Joined(parts.into_iter().map(Self::from).collect()),
        }
    }
}

impl From<WirePart> for Arg {
    fn from(part: WirePart) -> Self {
        match part {
            WirePart::Lit(text) => Self::Lit(text),
            WirePart::Fd(slot) => Self::Fd(slot),
            WirePart::FdSet(slot) => Self::FdSet(slot),
            WirePart::RuntimePath(socket) => Self::RuntimePath(socket),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchResource {
    pub slot: SlotName,
    pub kind: LaunchResourceKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LaunchResourceKind {
    Kvm,
    Volume {
        volume: VolumeId,
        /// What the VMM calls the disk.
        disk: DeviceSlot,
        writable: bool,
        format: VolumeFormat,
    },
    Image {
        digest: Sha256,
        format: ImageFormat,
    },
    FirmwareCode,
    Nvram {
        volume: VolumeId,
    },
    Seed {
        volume: VolumeId,
    },
    /// Bound with mode 0600 by the launcher, once it runs as the VM's account.
    Listener {
        socket: SocketFile,
    },
}

/// What a volume's header must say, or the launcher refuses to start the VMM. The VMM can write the
/// header, so nobody learns anything from reading it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VolumeFormat {
    Raw,
    /// A qcow2 file whose backing file name is the digest of the image, in hex.
    Overlay {
        base: Sha256,
        /// The most that the header may say. The VMM makes the disk larger once it runs, so after a
        /// disk grew, the header still says less.
        size: GiB,
    },
}

impl VolumeFormat {
    /// Whether a volume that was made like this can be what a launch calls `wanted`. It can have
    /// grown since that launch was written.
    pub fn serves(self, wanted: Self) -> bool {
        match (self, wanted) {
            (Self::Raw, Self::Raw) => true,
            (
                Self::Overlay { base, size },
                Self::Overlay {
                    base: wanted,
                    size: smallest,
                },
            ) => base == wanted && size >= smallest,
            (Self::Raw, Self::Overlay { .. }) | (Self::Overlay { .. }, Self::Raw) => false,
        }
    }
}

/// Fixed names in the VM's `rt/` directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SocketFile {
    Qmp,
    Events,
    Serial,
    Vhost,
    Net,
    VsockBase,
}

impl SocketFile {
    pub const fn file_name(self) -> &'static str {
        match self {
            Self::Qmp => "qmp.sock",
            Self::Events => "ev.sock",
            Self::Serial => "serial.sock",
            Self::Vhost => "vhost.sock",
            Self::Net => "net.sock",
            Self::VsockBase => "vsock",
        }
    }
}

/// berth-launch builds passt's arguments from this; the caller never supplies them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetProcess {
    pub mac: Mac,
    /// berth-launch passes nothing on that goes further.
    pub reach: Reach,
    pub forwards: Vec<HostForward>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostForward {
    pub protocol: Protocol,
    pub host: SocketAddrV4,
    pub guest_port: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchLimits {
    pub memory_max: MiB,
    pub tasks_max: u32,
    pub nofile: u32,
    pub cpu_weight: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchStop {
    /// The VMM has a power button to press.
    pub acpi: bool,
    /// The guest's agent may be asked, if there is one.
    pub agent: bool,
    pub graceful: Millis,
    pub quit_grace: Millis,
}
