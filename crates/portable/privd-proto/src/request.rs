use berth_types::{
    Autostart, GiB, ImageFormat, MiB, Millis, Name, OperationId, Sha256, VmId, VolumeId,
};
use serde::{Deserialize, Serialize};

use crate::RenderedLaunch;

pub const MAX_SEED: usize = 4 << 20;

/// A storage pool: a directory on this node.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PoolId(pub Name);

/// Each half has a berth-privd of its own, so a long image copy never delays the start of a VM.
/// Every request may be repeated: one that already took effect succeeds again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostRequest {
    Core(CoreRequest),
    Storage(StorageRequest),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CoreRequest {
    Hello {
        proto: u16,
    },
    Facts,
    /// Gives the VM an account of its own. Everything else about a VM requires it.
    AllocateUid {
        vm: VmId,
    },
    /// Writes `gen/<n>`, syncs it, pins its runtime, then flips `current`.
    Apply {
        launch: Box<RenderedLaunch>,
        autostart: Option<Autostart>,
    },
    /// Returns before the unit has changed. [`CoreRequest::UnitStates`] tells when it has.
    Unit {
        vm: VmId,
        verb: UnitVerb,
    },
    UnitStates,
    ExitRecord {
        vm: VmId,
    },
    /// Starts or stops the relay of this node.
    Relay {
        run: bool,
    },
    /// Removes the account, runtime files and generations of a VM whose units are stopped.
    Forget {
        vm: VmId,
    },
    /// Whether the VM starts with the host, without a new launch file.
    SetAutostart {
        vm: VmId,
        autostart: Option<Autostart>,
    },
    /// Which generation the VM would start from.
    Applied {
        vm: VmId,
    },
    /// How long the VMs may take to shut down when the host does. It holds without berthd.
    SetShutdownLimit {
        limit: Millis,
    },
    /// The most memory that all VMs together may use. If they want more, the kernel ends one of them
    /// and nothing else of the host. It holds without berthd. Refused while they use more.
    SetMemoryLimit {
        limit: Option<MiB>,
    },
    /// The last output of the VM's console, or of the run before that.
    ConsoleLog {
        vm: VmId,
        before: bool,
    },
    /// Starts the program that reads or writes disks of a VM that is down, as the VM's account.
    /// Returns once berthd can connect to it. It ends with that connection.
    Archive {
        vm: VmId,
        job: ArchiveJob,
    },
    /// The source must prevent starts across reboots before surrendering the VM.
    BlockMove {
        vm: VmId,
        operation: OperationId,
    },
    /// A return must never boot from the old disks.
    RetireMove {
        vm: VmId,
        operation: OperationId,
    },
    /// Cancellation or a return can release only the block of that departure.
    ReleaseMove {
        vm: VmId,
        operation: OperationId,
    },
}

/// Which disks of a VM a program gets. It sees them in this order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveJob {
    pub kind: ArchiveKind,
    pub volumes: Vec<VolumeId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArchiveKind {
    /// Reads them as the guest sees them.
    Read,
    /// Replaces their content. They must be raw.
    Write,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StorageRequest {
    Hello {
        proto: u16,
    },
    /// `path` must lie under one of the host's root-owned storage roots.
    PutPool {
        pool: PoolId,
        path: Option<String>,
    },
    /// Refused for a path that [`Self::PutPool`] refuses. Makes nothing, so whoever may change what
    /// is on the way there counts only for that one.
    CheckPool {
        pool: PoolId,
        path: Option<String>,
    },
    /// Refused unless the pool is empty.
    DropPool {
        pool: PoolId,
    },
    Volume(VolumeOp),
    AdmitImage(AdmitImage),
    RemoveImage {
        pool: PoolId,
        digest: Sha256,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VolumeOp {
    CreateOverlay {
        id: VolumeId,
        vm: VmId,
        pool: PoolId,
        base: Sha256,
        size: GiB,
    },
    /// Raw and sparse.
    CreateBlank {
        id: VolumeId,
        vm: Option<VmId>,
        pool: PoolId,
        size: GiB,
    },
    CreateNvram {
        id: VolumeId,
        vm: VmId,
        pool: PoolId,
    },
    WriteSeed {
        id: VolumeId,
        vm: VmId,
        pool: PoolId,
        iso: Vec<u8>,
    },
    /// Copies bytes without looking at them. The launcher checks the copy before its first use.
    Copy {
        from: VolumeId,
        id: VolumeId,
        vm: VmId,
        pool: PoolId,
    },
    Attach {
        id: VolumeId,
        vm: VmId,
    },
    /// Lets a disk have at least this size, also while its VM runs. Nothing makes a volume smaller.
    ///
    /// A VMM may have written the header of an overlay, so the host does not look into it: only the
    /// record beside it changes, and then the VMM may write the new size itself.
    Grow {
        id: VolumeId,
        size: GiB,
    },
    /// Leaves a volume alone that does not belong to this VM, so undoing a refused attach never
    /// takes it from its owner.
    Detach {
        id: VolumeId,
        vm: VmId,
    },
    Remove {
        id: VolumeId,
    },
    Usage {
        pool: PoolId,
    },
    CreateVzNvram {
        id: VolumeId,
        vm: VmId,
        pool: PoolId,
    },
    /// An independent disk from an admitted raw image, with zeroes up to the requested size.
    Materialize {
        id: VolumeId,
        vm: VmId,
        pool: PoolId,
        base: Sha256,
        size: GiB,
    },
}

impl VolumeOp {
    /// The volume that this operation makes, and that a rollback has to remove.
    pub const fn creates(&self) -> Option<VolumeId> {
        match self {
            Self::CreateOverlay { id, .. }
            | Self::CreateBlank { id, .. }
            | Self::CreateNvram { id, .. }
            | Self::CreateVzNvram { id, .. }
            | Self::Materialize { id, .. }
            | Self::WriteSeed { id, .. }
            | Self::Copy { id, .. } => Some(*id),
            Self::Attach { .. }
            | Self::Grow { .. }
            | Self::Detach { .. }
            | Self::Remove { .. }
            | Self::Usage { .. } => None,
        }
    }
}

/// Moves a staged file into the image store. It is copied while hashing, so it cannot change after
/// the check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmitImage {
    pub pool: PoolId,
    pub staged: Name,
    pub sha256: Sha256,
    pub format: ImageFormat,
    pub virtual_size: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnitVerb {
    Start,
    /// Runs the stop ladder of `berth-vmctl`, which gives the guest at most this long, whatever
    /// the VM's own limit is. The VM then stays down when its host boots, until the next start.
    Stop {
        graceful: Millis,
    },
    Kill,
    ResetFailed,
}

impl From<CoreRequest> for HostRequest {
    fn from(request: CoreRequest) -> Self {
        Self::Core(request)
    }
}

impl From<StorageRequest> for HostRequest {
    fn from(request: StorageRequest) -> Self {
        Self::Storage(request)
    }
}

impl From<VolumeOp> for HostRequest {
    fn from(op: VolumeOp) -> Self {
        Self::Storage(StorageRequest::Volume(op))
    }
}
