use std::str::FromStr;

use berth_types::{BackupId, FleetId, NodeId, ParseError, SeriesId, Sha256, UnixMillis, VmId};

/// The whole content of [`FORMAT_FILE`], before a line break.
pub const FORMAT: &str = "berth backup store 1";
pub const FORMAT_FILE: &str = "format";
pub const README_FILE: &str = "README.txt";
pub const README: &str = include_str!("README.txt");
pub const SCRIPT_FILE: &str = "restore.sh";
/// Gets a disk out of a store with programs that every Linux system can have.
pub const SCRIPT: &str = include_str!("restore.sh");

/// In the directory of a series: its key, which only the recovery keys open.
pub const BACKUP_KEY: &str = "key.age";
/// In the directory of a backup.
pub const MANIFEST: &str = "manifest.json";
pub const SIGNATURE: &str = "manifest.sig";
/// What the VM was, which only the key of the series opens.
pub const DEFINITION: &str = "vm.json.age";
pub const RECEIVED: &str = "received.json";
/// Stands in the directory of a series whose key a node has seen, for a restore. No further backup
/// may use that key.
pub const ENDED: &str = "ended";
/// Stands where a disk has its name. No disk can be called so.
pub const NVRAM: &str = "uefi.vars";

/// A reserved disk name puts the firmware layout under the signature. RC1 ignores
/// additional manifest fields but rejects any unknown disk name containing a dot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EfiStore {
    Ovmf,
    ArmVirt,
    Vz,
}

impl EfiStore {
    pub const fn for_qemu(arch: berth_types::Arch) -> Self {
        match arch {
            berth_types::Arch::X86_64 => Self::Ovmf,
            berth_types::Arch::Aarch64 => Self::ArmVirt,
        }
    }

    pub const fn bytes(self) -> u64 {
        match self {
            Self::Ovmf => berth_types::X86_OVMF_VARS_BYTES,
            Self::ArmVirt => berth_types::ARM_VIRT_FLASH_BANK_BYTES,
            Self::Vz => berth_types::VZ_EFI_VARIABLE_STORE_BYTES,
        }
    }

    pub const fn disk(self) -> &'static str {
        match self {
            Self::Ovmf => NVRAM,
            Self::ArmVirt => "uefi.arm-virt-pflash",
            Self::Vz => "uefi.vz-efi",
        }
    }

    pub fn from_disk(name: &str) -> Option<Self> {
        [Self::Ovmf, Self::ArmVirt, Self::Vz]
            .into_iter()
            .find(|store| store.disk() == name)
    }
}

/// Which pieces a disk consists of. `disk` is a disk name or [`EfiStore::disk`].
pub fn list_file(disk: &str) -> String {
    format!("{disk}.list")
}

/// Below the directory of a series.
pub fn chunk_path(piece: &Sha256) -> String {
    let name = piece.to_string();
    format!("chunks/{}/{name}", &name[..2])
}

/// Where the backups of a VM lie that share a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SeriesDir {
    pub fleet: FleetId,
    pub node: NodeId,
    pub vm: VmId,
    pub series: SeriesId,
}

impl SeriesDir {
    /// Below the directory of the store.
    pub fn path(&self) -> String {
        let Self {
            fleet,
            node,
            vm,
            series,
        } = self;
        format!("fleet-{fleet}/{node}/vm-{vm}/{series}")
    }

    /// From the names of the four directories.
    pub fn parse(fleet: &str, node: &str, vm: &str, series: &str) -> Result<Self, ParseError> {
        const WRONG: ParseError = ParseError::new("SeriesDir", "is not named like a series");
        Ok(Self {
            fleet: fleet.strip_prefix("fleet-").ok_or(WRONG)?.parse()?,
            node: node.parse()?,
            vm: vm.strip_prefix("vm-").ok_or(WRONG)?.parse()?,
            series: series.parse()?,
        })
    }
}

/// The directory of one backup, below that of its series. The time is for people who look at the
/// store without berth.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackupDir {
    name: String,
    pub backup: BackupId,
}

impl BackupDir {
    pub fn new(backup: BackupId, taken_at: UnixMillis) -> Self {
        let name = format!("{}-{backup}", stamp(taken_at));
        Self { name, backup }
    }

    pub fn as_str(&self) -> &str {
        &self.name
    }
}

impl FromStr for BackupDir {
    type Err = ParseError;

    fn from_str(name: &str) -> Result<Self, ParseError> {
        const WRONG: ParseError = ParseError::new("BackupDir", "is not named like a backup");
        let (time, id) = name.split_once('-').ok_or(WRONG)?;
        let is_time = time.len() == 16
            && time.char_indices().all(|(at, c)| match at {
                8 => c == 'T',
                15 => c == 'Z',
                _ => c.is_ascii_digit(),
            });
        if !is_time {
            return Err(WRONG);
        }
        Ok(Self {
            name: name.to_owned(),
            backup: id.parse()?,
        })
    }
}

/// Universal time as `20261225T023012Z`.
pub fn stamp(time: UnixMillis) -> String {
    let seconds = time.0 / 1_000;
    let (year, month, day) = date(seconds / 86_400);
    let (hour, minute, second) = (seconds / 3_600 % 24, seconds / 60 % 60, seconds % 60);
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z")
}

/// The Gregorian date of a day after 1970. Years begin in March here, so that the leap day is the
/// last one of its year.
fn date(days: u64) -> (u64, u64, u64) {
    let days = days + 719_468;
    let (era, day) = (days / 146_097, days % 146_097);
    let year = (day - day / 1_460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let (month, next) = if month < 10 {
        (month + 3, 0)
    } else {
        (month - 9, 1)
    };
    (era * 400 + year + next, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn series() -> SeriesDir {
        SeriesDir {
            fleet: FleetId::new([1; 16]),
            node: NodeId::new([2; 16]),
            vm: VmId::new(UnixMillis(3), [3; 10]),
            series: SeriesId::new(UnixMillis(4), [4; 10]),
        }
    }

    #[test]
    fn the_names_of_directories_say_whose_backups_they_have() {
        let series = series();
        let path = series.path();
        let names: Vec<_> = path.split('/').collect();
        let [fleet, node, vm, id] = names[..] else {
            panic!("{path}");
        };
        assert_eq!(SeriesDir::parse(fleet, node, vm, id), Ok(series));
        assert!(SeriesDir::parse(node, node, vm, id).is_err());
        assert!(SeriesDir::parse(fleet, node, id, id).is_err());
        assert!(SeriesDir::parse(fleet, node, vm, "lost+found").is_err());
    }

    #[test]
    fn times_are_those_of_the_calendar() {
        for (seconds, text) in [
            (0, "19700101T000000Z"),
            (951_782_399, "20000228T235959Z"),
            (951_782_400, "20000229T000000Z"),
            (951_868_800, "20000301T000000Z"),
            (1_798_165_812, "20261225T023012Z"),
            (4_107_542_400, "21000301T000000Z"),
        ] {
            assert_eq!(stamp(UnixMillis(seconds * 1_000 + 999)), text);
        }
    }

    #[test]
    fn a_backup_is_found_by_its_directory_and_nothing_else_is() {
        let backup = BackupId::new(UnixMillis(5), [5; 10]);
        let directory = BackupDir::new(backup, UnixMillis(1_798_165_812_000));
        assert_eq!(directory.as_str().parse(), Ok(directory.clone()));
        for other in [
            backup.to_string(),
            format!("new-{backup}"),
            format!("20261225T0230120-{backup}"),
            "chunks".to_owned(),
        ] {
            assert!(other.parse::<BackupDir>().is_err(), "{other}");
        }
    }

    #[test]
    fn no_disk_has_the_name_of_the_firmware_variables() {
        assert!(NVRAM.parse::<berth_types::Name>().is_err());
    }
}
