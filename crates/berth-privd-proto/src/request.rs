use berth_types::{GiB, ImageFormat, Millis, Name, Sha256, VmId, VolumeId};
use serde::{Deserialize, Serialize};

use crate::RenderedLaunch;

pub const MAX_SEED: usize = 1 << 20;

/// A storage pool: a directory on this node.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PoolId(pub Name);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostRequest {
    Hello {
        proto: u16,
    },
    Facts,
    /// `path` must lie under one of the host's root-owned storage roots.
    PutPool {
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
    /// Writes `gen/<n>`, syncs it, then flips `current`.
    Apply {
        launch: Box<RenderedLaunch>,
        autostart: bool,
    },
    Unit {
        vm: VmId,
        verb: UnitVerb,
    },
    UnitStates,
    ExitRecord {
        vm: VmId,
    },
    /// Removes the runtime files and generations of a VM whose units are stopped.
    Forget {
        vm: VmId,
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
    Copy {
        from: VolumeId,
        id: VolumeId,
        vm: VmId,
        pool: PoolId,
    },
    Grow {
        id: VolumeId,
        vm: VmId,
        size: GiB,
    },
    Attach {
        id: VolumeId,
        vm: VmId,
    },
    Detach {
        id: VolumeId,
    },
    Remove {
        id: VolumeId,
    },
    Usage {
        pool: PoolId,
    },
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
    Stop { graceful: Millis },
    Kill,
    ResetFailed,
}
