//! What `/proc/cpuinfo` says.

use std::collections::BTreeSet;

pub(crate) struct Cpu {
    pub(crate) vendor: String,
    /// What people call it.
    pub(crate) name: String,
    pub(crate) features: BTreeSet<String>,
    /// ARM does not say it.
    pub(crate) virtual_machine: Option<bool>,
}

#[cfg(any(test, not(target_os = "macos")))]
impl Cpu {
    pub(crate) fn parse(cpuinfo: &str) -> Self {
        let all = |name| {
            let fields = cpuinfo.lines().filter_map(|line| line.split_once(':'));
            fields
                .filter(move |(key, _)| key.trim() == name)
                .map(|(_, value)| value.trim())
        };
        let first = |name| all(name).next();
        let features = first("flags").or_else(|| first("Features"));
        let features = features.unwrap_or_default().split_whitespace();
        let features: BTreeSet<_> = features.map(str::to_owned).collect();
        let vendor = first("vendor_id").or_else(|| first("CPU implementer"));
        Self {
            vendor: vendor.unwrap_or_default().to_owned(),
            name: match first("model name") {
                Some(model) => short(model),
                None => arm(all("CPU implementer").zip(all("CPU part"))),
            },
            virtual_machine: first("flags").map(|_| features.contains("hypervisor")),
            features,
        }
    }
}

/// Makers put trademarks, the number of cores and the clock into the name.
#[cfg(any(test, not(target_os = "macos")))]
fn short(model: &str) -> String {
    let marks = ["(R)", "(r)", "(TM)", "(tm)"].iter();
    let model = marks.fold(model.to_owned(), |model, mark| {
        // A number can hang on the name behind the mark, as in "FX(tm)-8350".
        model.replace(&format!("{mark}-"), "-").replace(mark, " ")
    });
    let ends = [" @ ", " with ", " w/ "].iter();
    let end = ends.filter_map(|end| model.find(end)).min();
    let is_name = |word: &&str| match *word {
        "Processor" => false,
        "CPU" => !model.contains("Intel"),
        word => !word.ends_with("-Core") && !word.ends_with("-Cores"),
    };
    let words = model[..end.unwrap_or(model.len())].split_whitespace();
    words.filter(is_name).collect::<Vec<_>>().join(" ")
}

/// ARM kernels give only numbers, for each core. A chip can have two or three kinds of cores.
#[cfg(any(test, not(target_os = "macos")))]
fn arm<'a>(cores: impl Iterator<Item = (&'a str, &'a str)>) -> String {
    let mut names: Vec<String> = Vec::new();
    for (maker, part) in cores {
        let id = format!("{maker}/{part}");
        let name = match ARM.iter().find(|(known, _)| *known == id) {
            Some((_, name)) => (*name).to_owned(),
            None => format!("unknown ARM CPU {id}"),
        };
        if !names.contains(&name) {
            names.push(name);
        }
    }
    if names.is_empty() {
        return "unknown CPU".to_owned();
    }
    names.join(" + ")
}

/// Those that ARM and Ampere designed, from `arch/arm64/include/asm/cputype.h` of Linux and from
/// `lscpu`. Every other one is shown by its numbers.
#[cfg(any(test, not(target_os = "macos")))]
const ARM: [(&str, &str); 39] = [
    ("0x41/0xd03", "Cortex-A53"),
    ("0x41/0xd04", "Cortex-A35"),
    ("0x41/0xd05", "Cortex-A55"),
    ("0x41/0xd06", "Cortex-A65"),
    ("0x41/0xd07", "Cortex-A57"),
    ("0x41/0xd08", "Cortex-A72"),
    ("0x41/0xd09", "Cortex-A73"),
    ("0x41/0xd0a", "Cortex-A75"),
    ("0x41/0xd0b", "Cortex-A76"),
    ("0x41/0xd0c", "Neoverse-N1"),
    ("0x41/0xd0d", "Cortex-A77"),
    ("0x41/0xd0e", "Cortex-A76AE"),
    ("0x41/0xd40", "Neoverse-V1"),
    ("0x41/0xd41", "Cortex-A78"),
    ("0x41/0xd42", "Cortex-A78AE"),
    ("0x41/0xd44", "Cortex-X1"),
    ("0x41/0xd46", "Cortex-A510"),
    ("0x41/0xd47", "Cortex-A710"),
    ("0x41/0xd48", "Cortex-X2"),
    ("0x41/0xd49", "Neoverse-N2"),
    ("0x41/0xd4a", "Neoverse-E1"),
    ("0x41/0xd4b", "Cortex-A78C"),
    ("0x41/0xd4c", "Cortex-X1C"),
    ("0x41/0xd4d", "Cortex-A715"),
    ("0x41/0xd4e", "Cortex-X3"),
    ("0x41/0xd4f", "Neoverse-V2"),
    ("0x41/0xd80", "Cortex-A520"),
    ("0x41/0xd81", "Cortex-A720"),
    ("0x41/0xd82", "Cortex-X4"),
    ("0x41/0xd83", "Neoverse-V3AE"),
    ("0x41/0xd84", "Neoverse-V3"),
    ("0x41/0xd85", "Cortex-X925"),
    ("0x41/0xd87", "Cortex-A725"),
    ("0x41/0xd88", "Cortex-A520AE"),
    ("0x41/0xd89", "Cortex-A720AE"),
    ("0x41/0xd8e", "Neoverse-N3"),
    ("0x41/0xd8f", "Cortex-A320"),
    ("0xc0/0xac3", "Ampere-1"),
    ("0xc0/0xac4", "Ampere-1a"),
];

#[cfg(test)]
mod tests {
    use super::*;

    const RYZEN: &str = "processor\t: 0\nvendor_id\t: AuthenticAMD\n\
        model name\t: AMD Ryzen 9 9950X 16-Core Processor\nflags\t\t: fpu svm aes avx2\n\n\
        processor\t: 1\nvendor_id\t: AuthenticAMD\n\
        model name\t: AMD Ryzen 9 9950X 16-Core Processor\nflags\t\t: fpu svm aes avx2\n";

    /// As the kernels of Raspberry Pi OS and Debian print it, with one core of each kind.
    fn arm_info(features: &str, parts: &[&str]) -> String {
        let core = |(index, part): (usize, &&str)| {
            format!(
                "processor\t: {index}\nBogoMIPS\t: 108.00\nFeatures\t: {features}\n\
                 CPU implementer\t: 0x41\nCPU architecture: 8\nCPU variant\t: 0x0\n\
                 CPU part\t: {part}\nCPU revision\t: 3\n\n"
            )
        };
        let cores: String = parts.iter().enumerate().map(core).collect();
        cores + "Revision\t: c03111\nModel\t\t: Raspberry Pi 4 Model B Rev 1.1\n"
    }

    #[test]
    fn a_processor_has_the_name_that_people_know() {
        for (model, name) in [
            ("AMD Ryzen 9 9950X 16-Core Processor", "AMD Ryzen 9 9950X"),
            ("AMD EPYC 7763 64-Core Processor", "AMD EPYC 7763"),
            (
                "AMD Ryzen Threadripper PRO 5975WX 32-Cores",
                "AMD Ryzen Threadripper PRO 5975WX",
            ),
            (
                "AMD Ryzen 7 PRO 8840HS w/ Radeon 780M Graphics",
                "AMD Ryzen 7 PRO 8840HS",
            ),
            (
                "AMD Ryzen 5 2400G with Radeon Vega Graphics",
                "AMD Ryzen 5 2400G",
            ),
            (
                "Intel(R) Xeon(R) CPU E5-2620 v3 @ 2.40GHz",
                "Intel Xeon E5-2620 v3",
            ),
            (
                "Intel(R) Xeon(R) Platinum 8370C CPU @ 2.80GHz",
                "Intel Xeon Platinum 8370C",
            ),
            (
                "12th Gen Intel(R) Core(TM) i7-1260P",
                "12th Gen Intel Core i7-1260P",
            ),
            ("Intel(R) N100", "Intel N100"),
            ("AMD FX(tm)-8350 Eight-Core Processor", "AMD FX-8350"),
            (
                "QEMU Virtual CPU version 2.5+",
                "QEMU Virtual CPU version 2.5+",
            ),
            ("", ""),
        ] {
            assert_eq!(short(model), name);
        }
        assert_eq!(Cpu::parse(RYZEN).name, "AMD Ryzen 9 9950X");
        assert_eq!(Cpu::parse("").name, "unknown CPU");
    }

    #[test]
    fn numbers_of_arm_cores_become_names() {
        let four = Cpu::parse(&arm_info("fp asimd crc32 cpuid", &["0xd08"; 4]));
        assert_eq!(
            (four.name.as_str(), four.vendor.as_str()),
            ("Cortex-A72", "0x41")
        );
        assert!(four.features.contains("asimd") && !four.features.contains("aes"));

        let five = Cpu::parse(&arm_info("fp asimd aes pmull", &["0xd0b"; 4]));
        assert_eq!(five.name, "Cortex-A76");
        assert!(five.features.contains("aes"));

        let mixed = arm_info("fp", &["0xd05", "0xd05", "0xd0b", "0xfff"]);
        let name = Cpu::parse(&mixed).name;
        assert_eq!(name, "Cortex-A55 + Cortex-A76 + unknown ARM CPU 0x41/0xfff");
    }

    #[test]
    fn the_cpu_flag_tells_a_virtual_host() {
        let cpu = Cpu::parse(RYZEN);
        assert_eq!(cpu.vendor, "AuthenticAMD");
        assert_eq!(cpu.virtual_machine, Some(false));
        let guest = Cpu::parse(&RYZEN.replace("svm", "hypervisor svm"));
        assert_eq!(guest.virtual_machine, Some(true));
        let arm = Cpu::parse(&arm_info("fp asimd", &["0xd0b"]));
        assert_eq!(arm.virtual_machine, None);
    }
}
