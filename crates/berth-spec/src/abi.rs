use std::collections::BTreeMap;

use berth_types::{Blake3, DeviceSlot, Mac, MachineType, MiB, PciAddr};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Everything about the virtual hardware that the guest can see and that must survive a restart.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestAbi {
    pub machine: MachineType,
    pub cpu_model: String,
    pub vcpus: u16,
    pub memory: MiB,
    pub firmware: FirmwareAbi,
    pub pci: Vec<PciDevice>,
    pub macs: BTreeMap<DeviceSlot, Mac>,
    pub disk_serials: BTreeMap<DeviceSlot, String>,
    pub smbios_uuid: Uuid,
    pub vmgenid: Uuid,
}

/// The flash layout is part of the ABI because an NVRAM volume only fits its own layout. The
/// firmware build is not, so a security update does not change the guest's hardware.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FirmwareAbi {
    pub code_size: u64,
    pub vars_size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PciDevice {
    pub addr: PciAddr,
    pub model: String,
    pub slot: DeviceSlot,
}

impl GuestAbi {
    pub fn digest(&self) -> Blake3 {
        todo!()
    }
}
