use std::{fmt, str::FromStr};

use berth_types::{Arch, MiB, ParseError, SemVer};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BackendId(String);

impl BackendId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BackendId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for BackendId {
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
                "BackendId",
                "must be 1 to 32 characters from a-z, 0-9 and '-'",
            ))
        }
    }
}

berth_types::text_serde!(BackendId, "BackendId", "^[a-z0-9-]{1,32}$");

/// Everything lowering may know about the machine it lowers for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlatformFacts<F = ()> {
    pub backend: BackendId,
    pub vmm_version: SemVer,
    pub host: HostFacts,
    pub limits: Limits,
    /// Facts only this backend understands, such as QEMU's machine types.
    pub native: F,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostFacts {
    pub arch: Arch,
    pub kernel: String,
    pub kvm: bool,
    /// The host is itself a virtual machine.
    pub nested: bool,
    pub cpu: CpuFacts,
    pub memory: MiB,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CpuFacts {
    pub vendor: String,
    pub model: String,
    pub threads: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub max_vcpus: u16,
    pub max_memory: MiB,
    pub max_vms: Option<u32>,
}
