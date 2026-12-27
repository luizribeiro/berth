//! Which disks a directory is on. A backup on the disk of the VM is lost together with it.

use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

/// What the kernel says about its disks, and what a test says in its place.
pub struct Disks {
    mounts: String,
    sys: PathBuf,
    #[cfg(target_os = "macos")]
    unknown: bool,
}

struct Mount<'a> {
    device: &'a str,
    at: PathBuf,
    kind: &'a str,
    source: &'a str,
}

/// The kernel writes a space in a path as `\040`.
fn unescape(text: &str) -> String {
    let mut parts = text.split('\\');
    let mut plain = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let code = part
            .get(..3)
            .and_then(|code| u8::from_str_radix(code, 8).ok());
        match code {
            Some(code) => {
                plain.push(char::from(code));
                plain.push_str(&part[3..]);
            }
            None => {
                plain.push('\\');
                plain.push_str(part);
            }
        }
    }
    plain
}

impl<'a> Mount<'a> {
    /// `36 35 98:0 /mnt1 /mnt2 rw,noatime master:1 - ext3 /dev/root rw,errors=continue`
    fn parse(line: &'a str) -> Option<Self> {
        let (place, of) = line.split_once(" - ")?;
        let mut place = place.split(' ');
        let device = place.nth(2)?;
        let at = place.nth(1)?;
        let mut of = of.split(' ');
        Some(Self {
            device,
            at: unescape(at).into(),
            kind: of.next()?,
            source: of.next()?,
        })
    }
}

impl Disks {
    #[cfg(not(target_os = "macos"))]
    pub fn of_this_node() -> io::Result<Self> {
        Ok(Self {
            mounts: fs::read_to_string("/proc/self/mountinfo")?,
            sys: "/sys/dev/block".into(),
        })
    }

    #[cfg(target_os = "macos")]
    pub fn of_this_node() -> io::Result<Self> {
        Ok(Self {
            mounts: String::new(),
            sys: PathBuf::new(),
            unknown: true,
        })
    }

    #[cfg(test)]
    pub fn pretend(mounts: &str, sys: &Path) -> Self {
        Self {
            mounts: mounts.to_owned(),
            sys: sys.to_owned(),
            #[cfg(target_os = "macos")]
            unknown: false,
        }
    }

    /// Names every disk that has a part of the directory. Two directories that share one are lost
    /// together.
    pub fn below(&self, directory: &Path) -> BTreeSet<String> {
        #[cfg(target_os = "macos")]
        if self.unknown {
            return ["unknown physical storage".to_owned()].into();
        }
        let mounts = self.mounts.lines().filter_map(Mount::parse);
        let holds = mounts.filter(|mount| directory.starts_with(&mount.at));
        // The last one on the same place hides the others.
        let Some(mount) = holds.max_by_key(|mount| mount.at.components().count()) else {
            return BTreeSet::new();
        };
        let mut disks = BTreeSet::new();
        self.add(&self.device_of(&mount), 0, &mut disks);
        if disks.is_empty() {
            // ZFS, NFS and SMB name a pool or a server, and no device.
            let source = match mount.source.trim_start_matches('/') {
                _ if mount.source.starts_with("/dev/") => mount.source,
                source => source.split('/').next().unwrap_or_default(),
            };
            disks.insert(format!("{} {source}", mount.kind));
        }
        disks
    }

    /// Btrfs has a device number of its own for each mount, which says nothing about its disk.
    fn device_of(&self, mount: &Mount<'_>) -> PathBuf {
        let own = self.sys.join(mount.device);
        let Ok(name) = Path::new(mount.source).strip_prefix("/dev") else {
            return own;
        };
        if own.exists() {
            return own;
        }
        let devices = self.sys.join("../../class/block");
        let Ok(mapped) = name.strip_prefix("mapper") else {
            return devices.join(name);
        };
        // roostd has a /dev of its own without the links there.
        let all = fs::read_dir(&devices).into_iter().flatten().flatten();
        let mut all = all.map(|device| device.path());
        let is_mapped = |device: &PathBuf| {
            let name = fs::read_to_string(device.join("dm/name"));
            name.is_ok_and(|name| Path::new(name.trim_end()) == mapped)
        };
        all.find(is_mapped).unwrap_or(own)
    }

    fn add(&self, device: &Path, depth: u8, disks: &mut BTreeSet<String>) {
        let Ok(device) = device.canonicalize() else {
            return;
        };
        let below = fs::read_dir(device.join("slaves"));
        let below: Vec<_> = below.into_iter().flatten().flatten().collect();
        if !below.is_empty() && depth < 8 {
            for slave in below {
                self.add(&slave.path(), depth + 1, disks);
            }
            return;
        }
        let disk = if device.join("partition").exists() {
            device.parent()
        } else {
            Some(&*device)
        };
        let name = disk.and_then(Path::file_name);
        disks.extend(name.map(|name| name.to_string_lossy().into_owned()));
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    /// Two disks. The first has two partitions, and an encrypted volume on the second one.
    fn kernel() -> tempfile::TempDir {
        let sys = tempfile::tempdir().unwrap();
        let make = |path: &str| fs::create_dir_all(sys.path().join(path)).unwrap();
        for path in [
            "devices/nvme0n1/nvme0n1p1",
            "devices/nvme0n1/nvme0n1p2",
            "devices/sda",
            "devices/dm-0/slaves",
            "devices/dm-0/dm",
            "dev/block",
            "class/block",
        ] {
            make(path);
        }
        let link = |to: &str, from: &str| symlink(sys.path().join(to), sys.path().join(from));
        for (part, number) in [("nvme0n1p1", "259:1"), ("nvme0n1p2", "259:2")] {
            let device = format!("devices/nvme0n1/{part}");
            fs::write(sys.path().join(&device).join("partition"), "1").unwrap();
            link(&device, &format!("dev/block/{number}")).unwrap();
            link(&device, &format!("class/block/{part}")).unwrap();
        }
        link("devices/sda", "dev/block/8:0").unwrap();
        link("devices/dm-0", "dev/block/253:0").unwrap();
        link("devices/dm-0", "class/block/dm-0").unwrap();
        fs::write(sys.path().join("devices/dm-0/dm/name"), "luks\n").unwrap();
        link("devices/nvme0n1/nvme0n1p2", "devices/dm-0/slaves/nvme0n1p2").unwrap();
        sys
    }

    const MOUNTS: &str = "\
21 1 259:1 / / rw - ext4 /dev/nvme0n1p1 rw
22 21 253:0 / /var/lib rw,relatime shared:2 - ext4 /dev/mapper/luks rw
23 21 8:0 / /mnt/usb\\040disk rw - exfat /dev/sda rw
24 21 0:51 /srv /srv rw - btrfs /dev/nvme0n1p2 rw
25 21 0:60 / /mnt/nas rw - nfs4 nas:/export/backups rw
26 21 0:61 / /tank/vms rw - zfs tank/vms rw
27 21 0:62 / /tank/backups rw - zfs tank/backups rw
28 21 0:63 / /mnt/moved rw - ext4 /dev/gone rw
29 21 0:64 / /mnt/pool rw - btrfs /dev/mapper/luks rw
30 21 0:65 / /mnt/lost rw - btrfs /dev/mapper/lost rw
31 21 0:66 / /mnt/share rw - cifs //nas/backups rw
";

    #[test]
    fn a_directory_is_followed_down_to_its_disks() {
        let sys = kernel();
        let disks = Disks::pretend(MOUNTS, &sys.path().join("dev/block"));
        for (path, expected) in [
            ("/home", "nvme0n1"),
            ("/var/lib/roost", "nvme0n1"),
            ("/srv/vault", "nvme0n1"),
            ("/mnt/usb disk/roost", "sda"),
            ("/mnt/nas", "nfs4 nas:"),
            ("/tank/vms/a", "zfs tank"),
            ("/tank/backups", "zfs tank"),
            ("/mnt/moved", "ext4 /dev/gone"),
            ("/mnt/pool", "nvme0n1"),
            ("/mnt/lost", "btrfs /dev/mapper/lost"),
            ("/mnt/share", "cifs nas"),
        ] {
            let found = disks.below(Path::new(path));
            assert_eq!(found, [expected.to_owned()].into(), "{path}");
        }
    }

    #[test]
    fn this_machine_has_an_answer_for_everything() {
        let disks = Disks::of_this_node().unwrap();
        assert!(!disks.below(Path::new("/")).is_empty());
        assert!(!disks.below(Path::new("/proc")).is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn different_volume_names_do_not_prove_independent_storage() {
        // APFS assigns separate device IDs to volumes sharing one container's physical disks.
        let disks = Disks::of_this_node().unwrap();
        let pool = disks.below(Path::new("/Volumes/pool"));
        let backups = disks.below(Path::new("/Volumes/store"));
        assert!(!pool.is_disjoint(&backups));
    }
}
