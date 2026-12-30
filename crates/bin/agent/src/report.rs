use std::{fs, path::Path};

use nix::ifaddrs::getifaddrs;
use roost_agent_proto::{AgentHello, GuestReport, NicReport, PROTO};
use roost_types::{Arch, MiB};

use crate::{activity, login::default_user};

const ARCH: Arch = if cfg!(target_arch = "aarch64") {
    Arch::Aarch64
} else if cfg!(target_arch = "x86_64") {
    Arch::X86_64
} else {
    panic!("the guest agent is built only for x86_64 and aarch64")
};

/// `/sys/class/net/<name>/type` of an Ethernet card.
const ETHERNET: &str = "1";

fn text(path: impl AsRef<Path>) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

pub fn hello() -> AgentHello {
    AgentHello {
        proto: PROTO,
        version: env!("CARGO_PKG_VERSION").into(),
        boot_id: text("/proc/sys/kernel/random/boot_id").unwrap_or_default(),
    }
}

/// What cannot be read is left empty.
pub async fn gather() -> GuestReport {
    GuestReport {
        agent: hello(),
        arch: ARCH,
        kernel: text("/proc/sys/kernel/osrelease").unwrap_or_default(),
        hostname: text("/proc/sys/kernel/hostname").unwrap_or_default(),
        machine_id: text("/etc/machine-id").unwrap_or_default(),
        uptime_ms: uptime_ms(&text("/proc/uptime").unwrap_or_default()),
        cpus: online_cpus(&text("/proc/stat").unwrap_or_default()),
        memory: memory(&text("/proc/meminfo").unwrap_or_default()),
        nics: nics(Path::new("/sys/class/net")),
        disk_serials: disk_serials(Path::new("/sys/block")),
        smbios_uuid: text("/sys/class/dmi/id/product_uuid").map(|uuid| uuid.to_lowercase()),
        login: default_user().and_then(|user| user.parse().ok()),
        activity: activity::gather().await,
    }
}

pub(crate) fn uptime_ms(uptime: &str) -> u64 {
    let seconds = uptime.split(' ').next().and_then(|up| up.parse().ok());
    seconds.map_or(0, |seconds: f64| (seconds * 1000.0) as u64)
}

fn online_cpus(stat: &str) -> u16 {
    let cpus = stat.lines().filter(|line| {
        line.strip_prefix("cpu")
            .is_some_and(|rest| rest.starts_with(|next: char| next.is_ascii_digit()))
    });
    cpus.count().try_into().unwrap_or(u16::MAX)
}

fn memory(meminfo: &str) -> MiB {
    let total = meminfo.lines().find_map(|line| {
        let total = line.strip_prefix("MemTotal:")?.strip_suffix("kB")?;
        total.trim().parse::<u64>().ok()
    });
    MiB(total.map_or(0, |kib| kib / 1024))
}

/// Names in a directory, sorted so that two reports of the same guest are equal.
fn names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

/// Network cards only: a bridge or tunnel of the guest is nothing that the host gave it.
fn nics(class: &Path) -> Vec<NicReport> {
    names(class)
        .into_iter()
        .filter_map(|name| {
            let card = class.join(&name);
            if !card.join("device").exists() || text(card.join("type"))? != ETHERNET {
                return None;
            }
            Some(NicReport {
                mac: text(card.join("address"))?.parse().ok()?,
                addresses: addresses_of(class, &name),
                name,
            })
        })
        .collect()
}

/// The guest may have given them to what it made of the card, such as a bond, and a bridge of that.
fn addresses_of(class: &Path, card: &str) -> Vec<String> {
    let mut on_it = vec![card.to_owned()];
    let mut next = 0;
    while let Some(name) = on_it.get(next) {
        for entry in names(&class.join(name)) {
            if let Some(upper) = entry.strip_prefix("upper_")
                && !on_it.iter().any(|known| known == upper)
            {
                on_it.push(upper.to_owned());
            }
        }
        next += 1;
    }
    on_it.iter().flat_map(|name| addresses(name)).collect()
}

fn addresses(nic: &str) -> Vec<String> {
    getifaddrs()
        .into_iter()
        .flatten()
        .filter(|interface| interface.interface_name == nic)
        .filter_map(|interface| {
            let address = interface.address?;
            if let Some(v4) = address.as_sockaddr_in() {
                return Some(v4.ip().to_string());
            }
            // Nobody can use a link-local address without knowing the link.
            let v6 = address.as_sockaddr_in6()?.ip();
            (!v6.is_unicast_link_local()).then(|| v6.to_string())
        })
        .collect()
}

fn disk_serials(block: &Path) -> Vec<String> {
    names(block)
        .into_iter()
        .filter_map(|disk| {
            let disk = block.join(disk);
            text(disk.join("serial")).or_else(|| text(disk.join("device/serial")))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_come_from_the_kernels_files() {
        assert_eq!(uptime_ms("12.34 40.00"), 12_340);
        assert_eq!(uptime_ms("soon"), 0);
        assert_eq!(
            online_cpus("cpu  1 2\ncpu0 1\ncpu3 1\nintr 5\ncpufreq 1"),
            2
        );
        assert_eq!(
            memory("MemTotal:        2035420 kB\nMemFree: 5 kB"),
            MiB(1987)
        );
        assert_eq!(memory(""), MiB(0));
    }

    #[test]
    fn only_cards_are_nics() {
        let class = tempfile::tempdir().unwrap();
        for (name, is_card, kind) in [
            ("eth0", true, "1"),
            ("br0", false, "1"),
            ("wlan0", true, "801"),
        ] {
            let nic = class.path().join(name);
            fs::create_dir(&nic).unwrap();
            fs::write(nic.join("type"), format!("{kind}\n")).unwrap();
            fs::write(nic.join("address"), "52:54:00:12:34:56\n").unwrap();
            if is_card {
                fs::create_dir(nic.join("device")).unwrap();
            }
        }
        let [nic] = &nics(class.path())[..] else {
            panic!("{:?}", nics(class.path()));
        };
        assert_eq!(nic.name, "eth0");
        assert_eq!(nic.mac, "52:54:00:12:34:56".parse().unwrap());
    }

    #[test]
    fn a_card_has_the_addresses_of_what_the_guest_made_of_it() {
        let class = tempfile::tempdir().unwrap();
        // Every machine has the last one.
        for (name, upper) in [("bond", "lo"), ("lo", "card"), ("card", "bond")] {
            assert_eq!(addresses_of(class.path(), "card"), Vec::<String>::new());
            let of = class.path().join(name);
            fs::create_dir(&of).unwrap();
            fs::write(of.join(format!("upper_{upper}")), "").unwrap();
        }
        let addresses = addresses_of(class.path(), "card");
        assert!(addresses.contains(&"127.0.0.1".to_owned()), "{addresses:?}");
    }

    #[test]
    fn disks_without_a_serial_are_left_out() {
        let block = tempfile::tempdir().unwrap();
        for (path, serial) in [
            ("vdb", "data"),
            ("vda", "root"),
            ("nvme0n1/device", "nvme"),
            ("vdc", ""),
        ] {
            let disk = block.path().join(path);
            fs::create_dir_all(&disk).unwrap();
            fs::write(disk.join("serial"), format!("{serial}\n")).unwrap();
        }
        fs::create_dir(block.path().join("loop0")).unwrap();
        assert_eq!(disk_serials(block.path()), ["nvme", "root", "data"]);
    }
}
