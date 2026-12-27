use std::collections::BTreeSet;

use berth_caps::{HostFacts, Limits, PlatformFacts};
use berth_lower::{BundleProgram, Lower, Probe, ReadError};
use berth_types::{MachineType, SemVer};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{
    QemuLower,
    lower::{Accelerator, NESTING, VIRT, nesting},
};

pub const PROBE: Probe = Probe {
    program: BundleProgram::Qemu,
    args: &ARGS,
    input: INPUT,
};

const fn hvf_args(options: &'static str) -> [&'static str; 15] {
    [
        "-machine",
        VIRT,
        "-machine",
        options,
        "-accel",
        "hvf",
        "-cpu",
        "host",
        "-nodefaults",
        "-no-user-config",
        "-display",
        "none",
        "-S",
        "-qmp",
        "stdio",
    ]
}

/// Only a process entitled to use Hypervisor.framework can answer this probe.
pub const HVF_PROBE: Probe = Probe {
    program: BundleProgram::Qemu,
    args: &hvf_args("virtualization=off,gic-version=3"),
    input: concat!(
        r#"{"execute":"qmp_capabilities","id":"negotiate"}"#,
        "\n",
        r#"{"execute":"query-version","id":"version"}"#,
        "\n",
        r#"{"execute":"query-machines","id":"machines"}"#,
        "\n",
        r#"{"execute":"qom-get","arguments":{"path":"/machine","property":"virtualization"},"id":"el2"}"#,
        "\n",
        r#"{"execute":"query-status","id":"hvf"}"#,
        "\n",
        r#"{"execute":"quit","id":"quit"}"#,
        "\n",
    ),
};

pub const EL2_PROBE: Probe = Probe {
    args: &hvf_args("virtualization=on,gic-version=3"),
    ..HVF_PROBE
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
    pub kvm_present: bool,
    pub hvf: bool,
    #[serde(default)]
    pub hvf_el2: bool,
    /// The CPU models that are the same on every host, and that this one has every feature of but
    /// those for VMs in the guest. `None` when QEMU could not use KVM and so could not tell.
    pub cpu_models: Option<BTreeSet<String>>,
    /// Those of them that a guest with VMs of its own can have.
    pub nested_cpu_models: BTreeSet<String>,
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
    present: bool,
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
    fn lacks_only(&self, may_lack: fn(&str) -> bool) -> bool {
        let lacks = self.unavailable_features.as_ref();
        lacks.is_some_and(|lacks| lacks.iter().all(|feature| may_lack(feature)))
    }
}

/// What AMD's CPUs have for VMs besides `svm`. QEMU gives it to no guest without that.
const OF_SVM: [&str; 16] = [
    "avic",
    "decodeassists",
    "flushbyasid",
    "gmet",
    "lbrv",
    "npt",
    "nrip-save",
    "pause-filter",
    "pfthreshold",
    "svm-lock",
    "svme-addr-chk",
    "tsc-scale",
    "v-vmsave-vmload",
    "vgif",
    "vmcb-clean",
    "vnmi",
];

/// Whether only a guest with VMs of its own has the feature.
fn is_for_vms(feature: &str) -> bool {
    matches!(feature, "svm" | "vmx") || feature.starts_with("vmx-") || OF_SVM.contains(&feature)
}

pub(crate) fn interpret(
    host: &HostFacts,
    probe: &[u8],
    accel: Accelerator,
) -> Result<PlatformFacts<QemuFacts>, ReadError> {
    if probe.len() > MAX_PROBE {
        return Err(ReadError(format!(
            "the probe is larger than {MAX_PROBE} bytes"
        )));
    }
    let answers = answers(probe)?;
    let version: Version = answer(&answers, "version")?;
    let machines: Vec<Machine> = answer(&answers, "machines")?;
    let (kvm, cpus): (Kvm, Vec<Cpu>) = match accel {
        Accelerator::Kvm => (answer(&answers, "kvm")?, answer(&answers, "cpus")?),
        Accelerator::Hvf => {
            let status: Value = answer(&answers, "hvf")?;
            if status["running"] != false || status["status"] != "prelaunch" {
                return Err(ReadError("the HVF probe did not start paused".into()));
            }
            (
                Kvm {
                    enabled: false,
                    present: false,
                },
                Vec::new(),
            )
        }
    };
    let names = |may_lack: fn(&str) -> bool| {
        let cpus = cpus.iter();
        let known = cpus.filter(|cpu| cpu.migration_safe == Some(true) && cpu.lacks_only(may_lack));
        known.map(|cpu| cpu.name.clone()).collect::<BTreeSet<_>>()
    };
    // QEMU's models of Intel's CPUs lack `vmx`, and then it does not say what else the host lacks for
    // VMs in the guest. With `vmx`, which such a guest needs, it would refuse to start.
    let [amd, _] = NESTING;
    let nested = match kvm.enabled && nesting(host) == amd {
        true => names(|_| false),
        false => BTreeSet::new(),
    };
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
            max_nics: u16::from(accel == Accelerator::Kvm),
        },
        native: QemuFacts {
            kvm_present: kvm.present,
            hvf: accel == Accelerator::Hvf,
            hvf_el2: accel == Accelerator::Hvf && answer::<bool>(&answers, "el2").unwrap_or(false),
            machines: machines
                .into_iter()
                .filter_map(|machine| {
                    Some(QemuMachine {
                        name: machine.name.parse().ok()?,
                        deprecated: machine.deprecated,
                    })
                })
                .collect(),
            cpu_models: kvm.enabled.then(|| names(is_for_vms)),
            nested_cpu_models: nested,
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

    #[test]
    fn a_guest_without_vms_needs_nothing_of_the_host_for_them() {
        let mut host = props::host(Arch::X86_64);
        let probe = String::from_utf8(PROBE.to_vec()).unwrap();
        let known = |host: &HostFacts, lacks: &str| {
            let complete = r#""name": "EPYC-v4", "typename": "EPYC-v4-x86_64-cpu", "unavailable-features": []"#;
            assert!(probe.contains(complete));
            let probe = probe.replace(complete, &complete.replace("[]", lacks));
            let facts = QemuLower::interpret(host, probe.as_bytes()).unwrap().native;
            [facts.cpu_models.unwrap(), facts.nested_cpu_models]
                .map(|cpus| cpus.contains("EPYC-v4"))
        };
        assert_eq!(known(&host, "[]"), [true, true]);
        // KVM without `nested`, and an older CPU with it.
        assert_eq!(
            known(&host, r#"["svm", "npt", "nrip-save"]"#),
            [true, false]
        );
        assert_eq!(known(&host, r#"["vnmi"]"#), [true, false]);
        assert_eq!(known(&host, r#"["npt", "avx2"]"#), [false, false]);

        // Such a CPU may lack what QEMU does not name.
        host.cpu.vendor = "GenuineIntel".into();
        assert_eq!(known(&host, "[]"), [true, false]);
    }
}
