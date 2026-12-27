use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use roost_api::{HostUsage, VmUsage};
use roost_hostfx::{Paths, UnitKind, vms_slice};
use roost_privd_proto::HostMode;
use roost_types::VmId;

pub(super) fn sample(paths: &Paths, ids: &[VmId]) -> (HostUsage, BTreeMap<VmId, VmUsage>) {
    let root = Path::new("/sys");
    let devices = disks(&root.join("block"));
    let group = root
        .join("fs/cgroup")
        .join(slice(paths, rustix::process::geteuid().as_raw()));
    let vms = ids.iter().map(|id| {
        let dir = group.join(UnitKind::Vmm.name(paths, id));
        (*id, vm(&dir, &devices))
    });
    (
        host(Path::new("/proc"), &root.join("class/net"), &devices),
        vms.collect(),
    )
}

fn slice(paths: &Paths, uid: u32) -> PathBuf {
    let root = match paths.mode() {
        HostMode::System => PathBuf::new(),
        HostMode::User => format!("user.slice/user-{uid}.slice/user@{uid}.service").into(),
    };
    let name = vms_slice(paths);
    // systemd nests a-b.slice below a.slice, including under the user manager.
    let parent = name.trim_end_matches("-vms.slice");
    root.join(format!("{parent}.slice")).join(name)
}

fn read(path: &Path, file: &str) -> String {
    fs::read_to_string(path.join(file)).unwrap_or_default()
}

fn host(proc: &Path, net: &Path, disks: &BTreeSet<String>) -> HostUsage {
    let (cpu_busy, cpu_total) = cpu(&read(proc, "stat")).unzip();
    let memory = read(proc, "meminfo");
    let memory_total_bytes = memory_bytes(&memory, "MemTotal:");
    let available = memory_bytes(&memory, "MemAvailable:");
    let memory_used_bytes = memory_total_bytes.and_then(|total| total.checked_sub(available?));
    let (rx_bytes, tx_bytes) = network(&read(proc, "net/dev"), net).unzip();
    let (read_bytes, write_bytes) = disk_io(&read(proc, "diskstats"), disks).unzip();
    HostUsage {
        cpu_busy,
        cpu_total,
        memory_used_bytes,
        memory_total_bytes,
        rx_bytes,
        tx_bytes,
        read_bytes,
        write_bytes,
    }
}

fn cpu(stat: &str) -> Option<(u64, u64)> {
    let mut fields = stat.lines().next()?.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    // Linux already charges guest and guest_nice to user and nice.
    let mut ticks = [0_u64; 8];
    for tick in &mut ticks {
        *tick = fields.next()?.parse().ok()?;
    }
    let total = ticks.into_iter().try_fold(0_u64, u64::checked_add)?;
    let idle = ticks[3] + ticks[4];
    Some((total - idle, total))
}

fn memory_bytes(memory: &str, field: &str) -> Option<u64> {
    let size = memory.lines().find_map(|line| line.strip_prefix(field))?;
    size.trim()
        .strip_suffix(" kB")?
        .trim()
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}

fn sum(mut counters: impl Iterator<Item = (u64, u64)>) -> Option<(u64, u64)> {
    let first = counters.next()?;
    counters.try_fold(first, |(a, b), (c, d)| {
        Some((a.checked_add(c)?, b.checked_add(d)?))
    })
}

fn network(stats: &str, net: &Path) -> Option<(u64, u64)> {
    sum(stats.lines().filter_map(|line| {
        let (name, counters) = line.rsplit_once(':')?;
        // Bond, bridge and tunnel traffic is also charged to the underlying interfaces.
        if !net.join(name.trim()).join("device").exists() {
            return None;
        }
        let mut fields = counters.split_whitespace();
        Some((fields.next()?.parse().ok()?, fields.nth(7)?.parse().ok()?))
    }))
}

fn disks(block: &Path) -> BTreeSet<String> {
    // Whole disks with a device exclude partitions and stacked layers such as dm-crypt.
    fs::read_dir(block)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let disk = entry.ok()?.path();
            if !disk.join("device").exists() {
                return None;
            }
            Some(fs::read_to_string(disk.join("dev")).ok()?.trim().to_owned())
        })
        .collect()
}

fn disk_io(stats: &str, disks: &BTreeSet<String>) -> Option<(u64, u64)> {
    let sectors = sum(stats.lines().filter_map(|line| {
        let mut fields = line.split_whitespace();
        let device = format!("{}:{}", fields.next()?, fields.next()?);
        if !disks.contains(&device) {
            return None;
        }
        Some((fields.nth(3)?.parse().ok()?, fields.nth(3)?.parse().ok()?))
    }))?;
    // The diskstats ABI counts sectors of 512 bytes even on a 4K device.
    Some((sectors.0.checked_mul(512)?, sectors.1.checked_mul(512)?))
}

fn vm(group: &Path, disks: &BTreeSet<String>) -> VmUsage {
    let cpu_usec = read(group, "cpu.stat")
        .lines()
        .find_map(|line| line.strip_prefix("usage_usec ")?.trim().parse().ok());
    let memory_bytes = read(group, "memory.current").trim().parse().ok();
    let io = read(group, "io.stat");
    let (read_bytes, write_bytes) = sum(io.lines().filter_map(|line| {
        let mut fields = line.split_whitespace();
        if !disks.contains(fields.next()?) {
            return None;
        }
        let counter = |prefix: &str| {
            fields
                .clone()
                .find_map(|field| field.strip_prefix(prefix)?.parse().ok())
        };
        Some((counter("rbytes=")?, counter("wbytes=")?))
    }))
    .unzip();
    VmUsage {
        cpu_usec,
        memory_bytes,
        read_bytes,
        write_bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_instance_uses_its_own_systemd_units() {
        let env = BTreeMap::from([
            ("HOME".into(), "/home/me".into()),
            ("XDG_RUNTIME_DIR".into(), "/run/user/42".into()),
        ]);
        let name = "test-node".parse().unwrap();
        let system = Paths::new(HostMode::System, None, &env).unwrap();
        let named = Paths::new(HostMode::System, Some(&name), &env).unwrap();
        let user = Paths::new(HostMode::User, Some(&name), &env).unwrap();
        assert_eq!(slice(&system, 42), Path::new("roost.slice/roost-vms.slice"));
        assert_eq!(
            slice(&named, 42),
            Path::new("roost_test_node.slice/roost_test_node-vms.slice")
        );
        assert_eq!(
            slice(&user, 42),
            Path::new("user.slice/user-42.slice/user@42.service/roost.slice/roost-vms.slice")
        );
        let id = VmId::new(roost_types::UnixMillis(0), [0; 10]);
        assert_eq!(
            UnitKind::Vmm.name(&user, &id),
            format!("roost-test-node-vm@{id}.service")
        );
    }

    #[test]
    fn host_excludes_guest_ticks_partitions_and_virtual_interfaces() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("net/eth0/device")).unwrap();
        fs::create_dir_all(root.join("net/br0")).unwrap();
        fs::create_dir_all(root.join("block/sda/device")).unwrap();
        fs::create_dir_all(root.join("block/dm-0")).unwrap();
        fs::write(root.join("block/sda/dev"), "8:0\n").unwrap();
        fs::write(root.join("block/dm-0/dev"), "253:0\n").unwrap();
        fs::write(root.join("stat"), "cpu  20 2 10 55 5 3 2 3 14 1\ncpu0 9").unwrap();
        fs::write(
            root.join("meminfo"),
            "MemTotal:  128 kB\nMemFree: 2 kB\nMemAvailable:  8 kB\n",
        )
        .unwrap();
        fs::write(
            root.join("net/dev"),
            " Inter-| Receive    | Transmit\n  eth0: 123 0 0 0 0 0 0 0 456 1\n  br0: 4 0 0 0 0 0 0 0 3\n",
        ).unwrap();
        fs::write(
            root.join("diskstats"),
            "8 0 sda  1 2 3 4 5 6 7 8\n8 1 sda1 1 2 3 4 5 6 7 8\n253 0 dm-0 1 2 3 4 5 6 7 8\n",
        )
        .unwrap();
        let usage = host(root, &root.join("net"), &disks(&root.join("block")));
        assert_eq!(usage.cpu_busy, Some(40));
        assert_eq!(usage.cpu_total, Some(100));
        assert_eq!(usage.memory_total_bytes, Some(128 * 1024));
        assert_eq!(usage.memory_used_bytes, Some(120 * 1024));
        assert_eq!(usage.rx_bytes, Some(123));
        assert_eq!(usage.tx_bytes, Some(456));
        assert_eq!(usage.read_bytes, Some(3 * 512));
        assert_eq!(usage.write_bytes, Some(7 * 512));
    }

    #[test]
    fn vm_counters_are_independent_of_controller_availability() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let disks = BTreeSet::from(["8:0".to_string(), "8:16".to_string()]);
        fs::write(root.join("cpu.stat"), "user_usec 30\nusage_usec 45\n").unwrap();
        fs::write(root.join("memory.current"), "0\n").unwrap();
        let usage = vm(root, &disks);
        assert_eq!(usage.cpu_usec, Some(45));
        assert_eq!(usage.memory_bytes, Some(0));
        assert_eq!(usage.read_bytes, None);
        assert_eq!(usage.write_bytes, None);
        fs::write(
            root.join("io.stat"),
            "8:16 wbytes=10 rbytes=1 rios=1\n8:0 rbytes=2 wbytes=20\n253:0 rbytes=3 wbytes=30\n",
        )
        .unwrap();
        let usage = vm(root, &disks);
        assert_eq!(usage.read_bytes, Some(3));
        assert_eq!(usage.write_bytes, Some(30));
    }

    #[test]
    fn missing_or_unusable_counters_are_unknown() {
        assert_eq!(cpu("cpu 1 2 3"), None);
        assert_eq!(cpu("cpu 18446744073709551615 1 0 0 0 0 0 0"), None);
        assert_eq!(memory_bytes("MemTotal: 42 MB", "MemTotal:"), None);
        assert_eq!(sum([(u64::MAX, 0), (1, 0)].into_iter()), None);
        assert_eq!(sum(std::iter::empty()), None);
    }
}
