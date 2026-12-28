use std::collections::BTreeMap;

use async_trait::async_trait;
use roost_api::{Backup, BackupAccess, OpenedBackup, Problem};
use roost_auth::{Permit, Target};
use roost_backup_core::{BackedUpVm, EfiStore};
use roost_types::{BackupId, GiB, HowTaken, Name, Sha256, UniqueName, VmId, VolumeId};

/// A backup that nobody has begun.
#[derive(Clone, Copy, Debug)]
pub struct WantedBackup<'a> {
    /// Which directory gets it. Not needed if there is one.
    pub root: Option<&'a Name>,
    pub vm: VmId,
    pub project: &'a UniqueName,
    /// Those that have something of the VM.
    pub pools: &'a [Name],
    /// How large its disks are together.
    pub size: GiB,
    /// Also if the directory is on the same disk as one of the pools.
    pub same_disk: bool,
}

/// What the node of a VM knows about it, and what is to be backed up. The VM is down.
#[derive(Clone, Debug)]
pub struct TakeBackup {
    pub id: BackupId,
    /// Which directory of this node gets it.
    pub root: Name,
    pub vm: VmId,
    pub project: UniqueName,
    pub how: HowTaken,
    pub definition: BackedUpVm,
    pub disks: BTreeMap<Name, DiskToTake>,
    pub nvram: VolumeId,
    pub expected_efi: Option<EfiStore>,
}

#[derive(Clone, Debug)]
pub struct DiskToTake {
    pub volume: VolumeId,
    pub size: GiB,
    pub image: Option<Sha256>,
}

/// Which volumes get the content of a backup. They are new, and their VM is down.
#[derive(Clone, Debug)]
pub struct FillVolumes {
    pub backup: BackupId,
    /// The public half of the key that [`BackupService::open`] made, which finds the other one and
    /// the key of the backup.
    pub door: String,
    pub vm: VmId,
    pub disks: BTreeMap<Name, VolumeId>,
    pub nvram: VolumeId,
    pub expected_efi: Option<EfiStore>,
}

/// The backups that lie in the directories of this node.
#[cfg_attr(feature = "testing", roost_test_double::double(TestBackup))]
#[async_trait]
pub trait BackupService: Send + Sync {
    /// Finds the directory for a new backup, and refuses what could not be backed up into it. Nobody
    /// should stop a VM before that.
    async fn choose_root(&self, wanted: WantedBackup<'_>) -> Result<Name, Problem>;
    /// Stores everything that a backup consists of. Nobody sees it before [`Self::finish`]. The caller
    /// begins no other one meanwhile, so that the VMs that run keep most of the disk.
    async fn take(&self, backup: TakeBackup) -> Result<(), Problem>;
    /// Reads all of it again, and makes it one that can be restored if it is right. Repeating this
    /// changes nothing.
    async fn finish(&self, root: &Name, vm: VmId, backup: BackupId) -> Result<(), Problem>;
    /// Removes what [`Self::take`] left of a backup that was never finished.
    async fn give_up(&self, root: &Name, vm: VmId, backup: BackupId);

    /// Every backup, and why some directory cannot be read. The caller authorizes each item.
    async fn list(&self) -> Result<(Vec<Backup>, Vec<String>), Problem>;
    async fn target(&self, backup: BackupId) -> Result<Target, Problem>;
    async fn backup(&self, permit: &Permit) -> Result<Backup, Problem>;
    /// What only a recovery key opens, and a new key for the way back.
    async fn open(&self, permit: &Permit) -> Result<OpenedBackup, Problem>;
    async fn delete(&self, permit: &Permit) -> Result<(), Problem>;

    /// Refuses a backup that cannot be restored with this access. Changes nothing.
    async fn check_access(&self, permit: &Permit, access: &BackupAccess)
    -> Result<Backup, Problem>;
    /// The size of the signed EFI volume in the exact backup that this Mac opened.
    async fn checked_mac_efi_bytes(
        &self,
        _permit: &Permit,
        _access: &BackupAccess,
    ) -> Result<u64, Problem> {
        Err(Problem::not_implemented(
            "checking a Mac backup for restore",
        ))
    }
    /// Takes the key of a backup for [`Self::fill`], once, and keeps it in memory for an hour.
    async fn accept_key(&self, permit: &Permit, access: BackupAccess) -> Result<Backup, Problem>;
    /// Whoever sent a key says this in the end, whatever became of the restore. A node that is taken
    /// over later must not have it.
    fn forget_key(&self, door: &str);
    /// Writes the content of a backup. Its key is for no other backup from then on.
    async fn fill(&self, volumes: FillVolumes) -> Result<(), Problem>;
}
