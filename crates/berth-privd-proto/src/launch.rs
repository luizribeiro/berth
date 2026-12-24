use std::{fmt, net::SocketAddrV4, str::FromStr};

use berth_types::{
    Blake3, Generation, Incarnation, Mac, MiB, Millis, ParseError, Protocol, Sha256, VmId, VolumeId,
};
use serde::{Deserialize, Serialize};

pub const MAX_LAUNCH: usize = 256 << 10;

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
    pub incarnation: Incarnation,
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

/// Resolved through the root-owned bundle file, so a caller can never name a program path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BundleProgram {
    Qemu,
    CloudHypervisor,
    VhostDeviceVsock,
    Passt,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Arg {
    Lit(String),
    /// The descriptor's number.
    Fd(SlotName),
    /// The number of the QEMU fd set that holds the descriptor.
    FdSet(SlotName),
    RuntimePath(SocketFile),
    Joined(Vec<Arg>),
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
        writable: bool,
    },
    Image {
        digest: Sha256,
    },
    FirmwareCode,
    Nvram {
        volume: VolumeId,
    },
    Seed {
        volume: VolumeId,
    },
    /// Bound by the launcher with mode 0600 before the VMM starts.
    Listener {
        socket: SocketFile,
    },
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

/// berth-hostfx builds passt's arguments from this; the caller never supplies them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetProcess {
    pub mac: Mac,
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
    pub acpi: bool,
    pub graceful: Millis,
    pub quit_grace: Millis,
}
