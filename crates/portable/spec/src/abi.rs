use std::collections::BTreeMap;

use berth_types::{Blake3, DeviceSlot, Mac, MachineType, MiB, PciAddr};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::canonical_json;

/// Everything about the virtual hardware that the guest can see and that must survive a restart.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestAbi {
    pub machine: MachineType,
    pub cpu_model: String,
    /// Whether the CPU has what a guest needs to run VMs of its own.
    pub nested: bool,
    pub vcpus: u16,
    pub memory: MiB,
    pub firmware: FirmwareAbi,
    pub pci: Vec<PciDevice>,
    pub macs: BTreeMap<DeviceSlot, Mac>,
    pub disk_serials: BTreeMap<DeviceSlot, String>,
    pub smbios_uuid: Option<Uuid>,
    pub vmgenid: Option<Uuid>,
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
        Blake3::of(&canonical_json(self))
    }
}

/// The virtual hardware that a VM was created with. It does not start on any other.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AbiPin {
    pub backend: String,
    pub machine: MachineType,
    /// Rises when the backend lays out the same machine in another way.
    pub platform_rev: u16,
    pub digest: Blake3,
}
