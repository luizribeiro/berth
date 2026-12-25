use std::collections::BTreeSet;

use berth_caps::{HostFacts, Limits, PlatformFacts};
use berth_lower::{BundleProgram, Lower, Probe, ReadError};
use berth_types::{MachineType, SemVer};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::QemuLower;

pub const PROBE: Probe = Probe {
    program: BundleProgram::Qemu,
    args: &ARGS,
    input: INPUT,
};

/// berthd may not open `/dev/kvm` nor make memory executable, as TCG would. qtest runs no guests at all
/// and still answers everything but the question about CPU models.
const ARGS: [&str; 12] = [
    "-machine",
    "none",
    "-accel",
    "kvm",
    "-accel",
    "qtest",
    "-nodefaults",
    "-no-user-config",
    "-display",
    "none",
    "-qmp",
    "stdio",
];

const INPUT: &str = concat!(
    r#"{"execute":"qmp_capabilities","id":"negotiate"}"#,
    "\n",
    r#"{"execute":"query-version","id":"version"}"#,
    "\n",
    r#"{"execute":"query-machines","id":"machines"}"#,
    "\n",
    r#"{"execute":"query-kvm","id":"kvm"}"#,
    "\n",
    r#"{"execute":"query-cpu-definitions","id":"cpus"}"#,
    "\n",
    r#"{"execute":"quit","id":"quit"}"#,
    "\n",
);

/// The output for QEMU 11.1 is 64 KiB.
const MAX_PROBE: usize = 1 << 20;
/// More would need interrupt remapping.
const MAX_VCPUS: u16 = 255;
/// Each has a root port of its own, and there are enough for these besides the other devices.
const MAX_DISKS: u16 = 16;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QemuFacts {
    pub machines: Vec<QemuMachine>,
    /// The CPU models that are the same on every host, and that this one has every feature of. `None`
    /// when QEMU could not use KVM and so could not tell.
    pub cpu_models: Option<BTreeSet<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QemuMachine {
    pub name: MachineType,
    pub deprecated: bool,
}

#[derive(Deserialize)]
struct Version {
    qemu: Triple,
}

#[derive(Deserialize)]
struct Triple {
    major: u32,
    minor: u32,
    micro: u32,
}

#[derive(Deserialize)]
struct Machine {
    name: String,
    #[serde(default)]
    deprecated: bool,
}

#[derive(Deserialize)]
struct Kvm {
    enabled: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Cpu {
    name: String,
    unavailable_features: Option<Vec<String>>,
    /// False for models like `host` and `max`, which are whatever the host and QEMU have.
    migration_safe: Option<bool>,
}

impl Cpu {
    fn is_usable(&self) -> bool {
        let complete = self
            .unavailable_features
            .as_ref()
            .is_some_and(Vec::is_empty);
        complete && self.migration_safe == Some(true)
    }
}

pub(crate) fn interpret(
    host: &HostFacts,
    probe: &[u8],
) -> Result<PlatformFacts<QemuFacts>, ReadError> {
    if probe.len() > MAX_PROBE {
        return Err(ReadError(format!(
            "the probe is larger than {MAX_PROBE} bytes"
        )));
    }
    let answers = answers(probe)?;
    let version: Version = answer(&answers, "version")?;
    let machines: Vec<Machine> = answer(&answers, "machines")?;
    let kvm: Kvm = answer(&answers, "kvm")?;
    let cpus: Vec<Cpu> = answer(&answers, "cpus")?;
    let usable = cpus.into_iter().filter(Cpu::is_usable).map(|cpu| cpu.name);
    Ok(PlatformFacts {
        backend: QemuLower::ID
            .parse()
            .map_err(|_| ReadError(QemuLower::ID.into()))?,
        vmm_version: SemVer::new(version.qemu.major, version.qemu.minor, version.qemu.micro),
        host: host.clone(),
        limits: Limits {
            max_vcpus: host.cpu.threads.min(MAX_VCPUS),
            max_memory: host.memory,
            max_disks: MAX_DISKS,
            max_nics: 1,
        },
        native: QemuFacts {
            machines: machines
                .into_iter()
                .filter_map(|machine| {
                    Some(QemuMachine {
                        name: machine.name.parse().ok()?,
                        deprecated: machine.deprecated,
                    })
                })
                .collect(),
            cpu_models: kvm.enabled.then(|| usable.collect()),
        },
    })
}

fn answers(probe: &[u8]) -> Result<Vec<Value>, ReadError> {
    probe
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.trim_ascii().is_empty())
        .map(|line| {
            serde_json::from_slice(line)
                .map_err(|error| ReadError(format!("the probe is not QMP: {error}")))
        })
        .collect()
}

fn answer<T: DeserializeOwned>(answers: &[Value], id: &str) -> Result<T, ReadError> {
    let value = answers
        .iter()
        .find(|answer| answer["id"] == id)
        .and_then(|answer| answer.get("return"))
        .ok_or_else(|| ReadError(format!("the probe has no answer for {id:?}")))?;
    T::deserialize(value).map_err(|error| ReadError(format!("the probe's {id:?}: {error}")))
}

#[cfg(test)]
mod tests {
    use berth_lower::props;
    use berth_types::Arch;

    use super::*;

    /// What QEMU 11.1.2 answered on an AMD host, without most machines and CPU models.
    const PROBE: &[u8] = include_bytes!("../tests/data/probe-11.1.2.jsonl");

    #[test]
    fn the_probe_tells_versions_machines_and_cpus() {
        let host = props::host(Arch::X86_64);
        let facts = QemuLower::interpret(&host, PROBE).unwrap();
        assert_eq!(facts.vmm_version, SemVer::new(11, 1, 2));
        assert_eq!(facts.limits.max_vcpus, 64);
        let machines = &facts.native.machines;
        let find = |name: &str| {
            machines
                .iter()
                .find(|machine| machine.name.as_str() == name)
        };
        assert!(!find("pc-q35-11.1").unwrap().deprecated);
        assert!(find("pc-q35-5.2").unwrap().deprecated);
        let cpus = facts.native.cpu_models.unwrap();
        assert!(cpus.contains("EPYC-v4"));
        assert!(!cpus.contains("Skylake-Server-v5"));
        // A guest with one of these gets another CPU on another host.
        assert!(!cpus.contains("host") && !cpus.contains("max"));

        let without_kvm = String::from_utf8(PROBE.to_vec())
            .unwrap()
            .replace(r#""enabled": true"#, r#""enabled": false"#);
        let facts = QemuLower::interpret(&host, without_kvm.as_bytes()).unwrap();
        assert_eq!(facts.native.cpu_models, None);

        let cut = &PROBE[..PROBE.len() / 2];
        QemuLower::interpret(&host, cut).unwrap_err();
        QemuLower::interpret(&host, b"").unwrap_err();
    }
}
