use std::collections::BTreeSet;

use roost_types::{Arch, MiB, SemVer};
use serde::{Deserialize, Serialize};

use crate::CpuLabel;

pub use roost_types::BackendId;

/// Everything lowering may know about the machine it lowers for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformFacts<F = ()> {
    pub backend: BackendId,
    pub vmm_version: SemVer,
    pub host: HostFacts,
    pub limits: Limits,
    /// Facts only this backend understands, such as QEMU's machine types.
    pub native: F,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostFacts {
    pub arch: Arch,
    pub kernel: String,
    pub kvm: bool,
    /// Whether the host is itself a virtual machine. Only x86 processors say it.
    pub virtual_machine: Option<bool>,
    /// KVM lets a guest run VMs of its own.
    pub nesting: bool,
    /// The service manager can give each unit its part of the CPUs.
    pub weighs_cpus: bool,
    pub cpu: CpuFacts,
    pub memory: MiB,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuFacts {
    pub vendor: String,
    /// What people call it.
    pub name: String,
    /// As the kernel lists them.
    pub features: BTreeSet<String>,
    pub threads: u16,
}

impl CpuFacts {
    pub fn label(&self) -> CpuLabel {
        CpuLabel::new(&self.name, &self.features)
    }
}

/// What one VM can have at most, as its spec counts it: the disk with what cloud-init should do comes
/// on top. A limit that an older node does not state reads as 0, so nobody counts on what it never
/// said.
#[doc(alias = "abi.limits")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", default)]
pub struct Limits {
    pub max_vcpus: u16,
    pub max_memory: MiB,
    pub max_disks: u16,
    pub max_nics: u16,
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn limits_of_another_release_still_parse() {
        let newer = r#"{"maxVcpus":8,"maxMemory":4096,"maxDisks":2,"maxNics":1,"maxQueues":4}"#;
        let limits: Limits = serde_json::from_str(newer).unwrap();
        assert_eq!(limits.max_memory, MiB(4096));
        let older = r#"{"maxVcpus":8,"maxMemory":4096}"#;
        let limits: Limits = serde_json::from_str(older).unwrap();
        assert_eq!((limits.max_vcpus, limits.max_nics), (8, 0));
    }

    proptest! {
        #[test]
        fn a_backend_id_is_valid_or_refused(text in ".{0,40}") {
            if let Ok(id) = text.parse::<BackendId>() {
                prop_assert_eq!(id.as_str(), &text);
                prop_assert!(!text.is_empty() && !text.contains('/'));
            }
        }
    }
}
