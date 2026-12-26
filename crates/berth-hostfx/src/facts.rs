use std::collections::BTreeMap;

use berth_privd_proto::{BundleProgram, HostFactsRaw};
use berth_types::{Arch, MiB};
use rustix::fs::Access;

use crate::{Bundle, HostError, UnitManager, cpu::Cpu, error::Context};

pub(crate) fn gather(bundle: &Bundle, units: &impl UnitManager) -> Result<HostFactsRaw, HostError> {
    let uname = rustix::system::uname();
    let machine = uname.machine().to_string_lossy();
    let arch = match &*machine {
        "x86_64" => Arch::X86_64,
        "aarch64" => Arch::Aarch64,
        other => return Err(HostError::Invalid(format!("berth does not run on {other}"))),
    };
    let read = |path| std::fs::read_to_string(path).context("reading", path);
    let cpu = Cpu::parse(&read("/proc/cpuinfo")?);
    let programs = [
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
        nesting: NESTED
            .iter()
            .any(|path| read(path).is_ok_and(|value| is_on(&value))),
        weighs_cpus: units.has_controller("cpu"),
        cpu_vendor: cpu.vendor,
        cpu_name: cpu.name,
        cpu_features: cpu.features,
        cpu_threads: std::thread::available_parallelism()
            .ok()
            .and_then(|threads| threads.get().try_into().ok())
            .unwrap_or(1),
        memory: parse_memory(&read("/proc/meminfo")?)?,
        runtime: bundle.id(),
        programs: programs
            .into_iter()
            .filter_map(|program| Some((program, bundle.program(program)?.display().to_string())))
            .collect::<BTreeMap<_, _>>(),
        guest_agent: bundle.guest_agent().map(|path| path.display().to_string()),
    })
}

/// A host has one of these modules, and it shows guests the virtualization of the CPU only if this
/// parameter is on. On ARM there is neither, and guests see nothing of it unless the VMM asks.
const NESTED: [&str; 2] = [
    "/sys/module/kvm_amd/parameters/nested",
    "/sys/module/kvm_intel/parameters/nested",
];

/// One module says it as a number and the other as a letter.
fn is_on(parameter: &str) -> bool {
    matches!(parameter.trim_end(), "1" | "Y")
}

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
    fn memory_is_rounded_down() {
        assert_eq!(
            parse_memory("MemTotal:       65720004 kB\nMemFree: 1 kB\n").unwrap(),
            MiB(64_179)
        );
        parse_memory("").unwrap_err();
    }
}
