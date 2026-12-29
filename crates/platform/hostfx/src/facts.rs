use std::collections::BTreeMap;

use roost_privd_proto::{BundleProgram, HostFactsRaw};
use roost_types::{Arch, MiB};
use rustix::fs::Access;

use crate::{Bundle, HostError, UnitManager, cpu::Cpu, error::Context};

pub(crate) fn gather(bundle: &Bundle, units: &impl UnitManager) -> Result<HostFactsRaw, HostError> {
    let uname = rustix::system::uname();
    let machine = uname.machine().to_string_lossy();
    let arch = architecture(&machine)?;
    #[cfg(target_os = "macos")]
    let (cpu, memory, nesting) = darwin()?;
    #[cfg(not(target_os = "macos"))]
    let (cpu, memory, nesting) = {
        let read = |path| std::fs::read_to_string(path).context("reading", path);
        let cpu = Cpu::parse(&read("/proc/cpuinfo")?);
        let memory = parse_memory(&read("/proc/meminfo")?)?;
        let nesting = NESTED
            .iter()
            .any(|path| read(path).is_ok_and(|value| is_on(&value)));
        (cpu, memory, nesting)
    };
    let programs = [
        BundleProgram::Vz,
        BundleProgram::Qemu,
        BundleProgram::CloudHypervisor,
        BundleProgram::VhostDeviceVsock,
        BundleProgram::Passt,
        BundleProgram::VmmProxy,
    ];
    Ok(HostFactsRaw {
        arch,
        kernel: uname.release().to_string_lossy().into_owned(),
        kvm: rustix::fs::access("/dev/kvm", Access::READ_OK | Access::WRITE_OK).is_ok(),
        virtual_machine: cpu.virtual_machine,
        nesting,
        weighs_cpus: units.has_controller("cpu"),
        cpu_vendor: cpu.vendor,
        cpu_name: cpu.name,
        cpu_features: cpu.features,
        cpu_threads: std::thread::available_parallelism()
            .ok()
            .and_then(|threads| threads.get().try_into().ok())
            .unwrap_or(1),
        memory,
        runtime: bundle.id(),
        programs: programs
            .into_iter()
            .filter_map(|program| Some((program, bundle.program(program)?.display().to_string())))
            .collect::<BTreeMap<_, _>>(),
        guest_agent: bundle.guest_agent().map(|path| path.display().to_string()),
    })
}

fn architecture(machine: &str) -> Result<Arch, HostError> {
    // Darwin's uname calls aarch64 "arm64".
    let name = if machine == "arm64" {
        "aarch64"
    } else {
        machine
    };
    name.parse()
        .map_err(|_| HostError::Invalid(format!("roost does not run on {machine}")))
}

#[cfg(target_os = "macos")]
fn darwin() -> Result<(Cpu, MiB, bool), HostError> {
    let read = |key: &str| {
        let output = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", key])
            .output()
            .context("reading", key)?;
        if !output.status.success() {
            return Err(HostError::Program {
                program: format!("sysctl {key}"),
                detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let bytes = read("hw.memsize")?
        .parse::<u64>()
        .map_err(|_| HostError::Invalid("invalid hw.memsize".into()))?;
    let cpu = Cpu {
        vendor: if cfg!(target_arch = "aarch64") {
            "Apple".into()
        } else {
            read("machdep.cpu.vendor")?
        },
        name: read("machdep.cpu.brand_string")?,
        features: read("hw.optional.arm.FEAT_AES")
            .is_ok_and(|v| v == "1")
            .then(|| "aes".to_owned())
            .into_iter()
            .collect(),
        virtual_machine: None,
    };
    Ok((cpu, MiB(bytes >> 20), false))
}

#[cfg(not(target_os = "macos"))]
/// A host has one of these modules, and it shows guests the virtualization of the CPU only if this
/// parameter is on. On ARM there is neither, and guests see nothing of it unless the VMM asks.
const NESTED: [&str; 2] = [
    "/sys/module/kvm_amd/parameters/nested",
    "/sys/module/kvm_intel/parameters/nested",
];

/// One module says it as a number and the other as a letter.
#[cfg(any(test, not(target_os = "macos")))]
fn is_on(parameter: &str) -> bool {
    matches!(parameter.trim_end(), "1" | "Y")
}

#[cfg(any(test, not(target_os = "macos")))]
fn parse_memory(meminfo: &str) -> Result<MiB, HostError> {
    meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:")?.trim().strip_suffix(" kB"))
        .and_then(|kib| kib.trim().parse::<u64>().ok())
        .map(|kib| MiB(kib / 1024))
        .ok_or_else(|| HostError::Invalid("/proc/meminfo has no MemTotal".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_modules_say_whether_guests_may_run_vms() {
        for (parameter, on) in [("1\n", true), ("Y\n", true), ("0\n", false), ("N\n", false)] {
            assert_eq!(is_on(parameter), on, "{parameter:?}");
        }
        assert!(!is_on(""));
    }

    #[test]
    fn a_machine_is_one_of_two_architectures() {
        for (machine, arch) in [
            ("x86_64", Arch::X86_64),
            ("aarch64", Arch::Aarch64),
            ("arm64", Arch::Aarch64),
        ] {
            assert_eq!(architecture(machine).unwrap(), arch, "{machine}");
        }
        assert!(matches!(
            architecture("riscv64"),
            Err(HostError::Invalid(reason)) if reason == "roost does not run on riscv64"
        ));
    }

    #[test]
    fn memory_is_rounded_down() {
        assert_eq!(
            parse_memory("MemTotal:       65720004 kB\nMemFree: 1 kB\n").unwrap(),
            MiB(64_179)
        );
        parse_memory("").unwrap_err();
    }
}
