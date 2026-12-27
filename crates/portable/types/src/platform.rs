use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::{Name, ParseError};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum Arch {
    #[serde(rename = "x86_64")]
    X86_64,
    #[serde(rename = "aarch64")]
    Aarch64,
}

impl Arch {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }
}

impl fmt::Display for Arch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum ImageFormat {
    Qcow2,
    Raw,
}

crate::keyed_enum!(
    /// Operations available in a pool. Running a VM with a volume also requires a compatible backend.
    #[non_exhaustive]
    StorageCapability {
        /// Provision a raw disk.
        Raw => "storage.raw",
        /// Copy an unused volume.
        Copy => "storage.copy",
        /// Increase the size of a raw volume.
        Grow => "storage.grow",
        /// Create a writable qcow2 overlay on a managed image.
        Overlay => "storage.overlay",
        /// Verify and store a standalone raw image.
        ImportRaw => "storage.import-raw",
        /// Verify and store a standalone qcow2 image.
        ImportQcow2 => "storage.import-qcow2",
        /// Export a named image in its original format.
        Export => "storage.export",
        /// Create an independent raw disk from an admitted image.
        Materialize => "storage.materialize",
        /// Convert an admitted standalone image between raw and qcow2.
        Convert => "storage.convert",
        /// Local copies of stopped VM disks.
        Snapshot => "storage.snapshot",
    }
);

/// Start a VM when its host boots.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Autostart {
    /// Lower numbers start first.
    pub order: u16,
}

macro_rules! bounded_slug {
    ($(#[$doc:meta])* $name:ident, $schema:literal, $pattern:literal, $max:literal, $extra:literal) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl FromStr for $name {
            type Err = ParseError;

            fn from_str(text: &str) -> Result<Self, ParseError> {
                let allowed = |b: u8| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || $extra.contains(&b)
                };
                if (1..=$max).contains(&text.len()) && text.bytes().all(allowed) {
                    Ok(Self(text.to_owned()))
                } else {
                    Err(ParseError::new($schema, concat!("must match ", $pattern)))
                }
            }
        }

        crate::text_serde!($name, $schema, $pattern);
    };
}

bounded_slug!(
    /// A stable device position that comes from the VM's identity, such as `disk-root`.
    DeviceSlot,
    "DeviceSlot",
    "^[a-z0-9-]{1,72}$",
    72,
    b"-"
);
impl DeviceSlot {
    /// The slot of a disk, by its name in the spec.
    pub fn disk(disk: &Name) -> Self {
        Self(format!("disk-{disk}"))
    }

    /// Whether it is the disk that holds the operating system.
    pub fn is_root(&self) -> bool {
        *self == Self::disk(&Name::root_disk())
    }

    /// The slot of a network interface, by its name in the spec.
    pub fn nic(nic: &Name) -> Self {
        Self(format!("nic-{nic}"))
    }
}

bounded_slug!(
    /// A concrete versioned machine such as `pc-q35-11.1`, never an alias.
    MachineType,
    "MachineType",
    "^[a-z0-9._-]{1,64}$",
    64,
    b"._-"
);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SemVer {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl SemVer {
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl FromStr for SemVer {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, ParseError> {
        const INVALID: ParseError = ParseError::new("SemVer", "must look like 1.2.3");
        let mut parts = text
            .split('.')
            .map(|part| part.parse().map_err(|_| INVALID));
        let mut next = || parts.next().ok_or(INVALID)?;
        let version = Self::new(next()?, next()?, next()?);
        match parts.next() {
            None => Ok(version),
            Some(_) => Err(INVALID),
        }
    }
}

crate::text_serde!(SemVer, "SemVer", "^[0-9]+\\.[0-9]+\\.[0-9]+$");
