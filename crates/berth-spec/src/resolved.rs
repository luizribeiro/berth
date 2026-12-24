use std::{collections::BTreeMap, net::SocketAddrV4};

use berth_types::{
    Arch, DeviceSlot, Generation, ImageFormat, Incarnation, Mac, MiB, Name, Protocol, Sha256, VmId,
    VolumeId,
};
use rand_core::CryptoRng;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{CpuModel, VmClass, VmSpec};

/// A spec with every choice made: the only input of lowering besides platform facts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedVmSpec {
    pub vm: VmId,
    pub name: Name,
    pub generation: Generation,
    pub incarnation: Incarnation,
    pub class: VmClass,
    pub arch: Arch,
    pub vcpus: u16,
    pub cpu_model: CpuModel,
    pub memory: MiB,
    pub nvram: VolumeId,
    pub seed: Option<VolumeId>,
    pub disks: Vec<ResolvedDisk>,
    pub nics: Vec<ResolvedNic>,
    pub identity: GuestIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedDisk {
    pub slot: DeviceSlot,
    pub volume: VolumeId,
    /// Declared by whoever created the volume and never probed from its content.
    pub format: ImageFormat,
    /// The image under a copy-on-write overlay.
    pub base: Option<(Sha256, ImageFormat)>,
    pub read_only: bool,
    pub boot_order: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedNic {
    pub slot: DeviceSlot,
    pub forwards: Vec<ResolvedForward>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedForward {
    pub protocol: Protocol,
    pub host: SocketAddrV4,
    pub guest_port: u16,
}

/// What makes this guest itself. Minted once, kept for life, and never shared with a clone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestIdentity {
    pub smbios_uuid: Uuid,
    pub vmgenid: Uuid,
    pub macs: BTreeMap<DeviceSlot, Mac>,
    pub disk_serials: BTreeMap<DeviceSlot, String>,
    /// The root port each device sits behind, so adding a disk never moves another device.
    pub ports: BTreeMap<DeviceSlot, u8>,
}

/// Fills only what `existing` lacks. A clone passes `None` and shares nothing with its source.
pub fn mint(
    _existing: Option<&GuestIdentity>,
    _spec: &VmSpec,
    _rng: &mut impl CryptoRng,
) -> GuestIdentity {
    todo!()
}
