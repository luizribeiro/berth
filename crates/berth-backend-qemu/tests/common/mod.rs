//! Specs and the plans they become.

use berth_backend_qemu::{QemuArgv, QemuFacts, QemuLower};
use berth_caps::{Cap, PlatformFacts};
use berth_lower::{LaunchPlan, Lower, LowerInput, props};
use berth_spec::{CpuModel, FirmwareKind, GuestIdentity, ResolvedDisk, ResolvedVmSpec, VmClass};
use berth_types::{
    Arch, DeviceSlot, Generation, GiB, ImageFormat, MiB, Name, Sha256, UnixMillis, VmId, VolumeId,
};
use uuid::Uuid;

/// What QEMU 11.1.2 answered on an AMD host, without most machines and CPU models.
const PROBE: &[u8] = include_bytes!("../data/probe-11.1.2.jsonl");

pub fn facts() -> PlatformFacts<QemuFacts> {
    let facts = QemuLower::interpret(&props::host(Arch::X86_64), PROBE).unwrap();
    props::facts::<QemuLower>(Arch::X86_64, facts.native)
}

pub fn lower(spec: &ResolvedVmSpec) -> LaunchPlan<QemuArgv> {
    let facts = facts();
    let input = LowerInput {
        spec,
        facts: &facts,
    };
    props::audit::<QemuLower>(&input).unwrap().unwrap()
}

pub fn volume(number: u8) -> VolumeId {
    VolumeId::new(UnixMillis(1), [number; 10])
}

pub fn name(name: &str) -> Name {
    name.parse().unwrap()
}

/// 2 vCPUs, 2 GiB and nothing else.
pub fn bare() -> ResolvedVmSpec {
    ResolvedVmSpec {
        vm: VmId::new(UnixMillis(1), [1; 10]),
        name: name("golden"),
        generation: Generation(1),
        class: VmClass::Pet,
        arch: Arch::X86_64,
        vcpus: 2,
        cpu_model: CpuModel::Host,
        memory: MiB(2048),
        firmware: FirmwareKind::Uefi,
        nvram: volume(0),
        seed: None,
        disks: Vec::new(),
        nics: Vec::new(),
        has: [Cap::SmbiosIdentity, Cap::VmGenId].into(),
        identity: GuestIdentity {
            smbios_uuid: Uuid::from_bytes([0x11; 16]),
            vmgenid: Uuid::from_bytes([0x22; 16]),
            macs: [].into(),
            disk_serials: [].into(),
            ports: [].into(),
        },
    }
}

pub fn next_port(spec: &ResolvedVmSpec) -> u8 {
    spec.identity.ports.len().try_into().unwrap()
}

/// The first byte of the image's digest, and its format.
pub type Base = Option<(u8, ImageFormat)>;

pub fn with_disk(mut spec: ResolvedVmSpec, disk: &str, base: Base) -> ResolvedVmSpec {
    let slot = DeviceSlot::disk(&name(disk));
    let port = next_port(&spec);
    spec.disks.push(ResolvedDisk {
        slot: slot.clone(),
        volume: volume(port + 1),
        format: if base.is_some() {
            ImageFormat::Qcow2
        } else {
            ImageFormat::Raw
        },
        base: base.map(|(image, format)| (Sha256::of(&[image]), format)),
        size: GiB(20),
        read_only: false,
        boot_order: None,
    });
    let identity = &mut spec.identity;
    let serial = format!("SERIAL{port}");
    identity.disk_serials.insert(slot.clone(), serial);
    identity.ports.insert(slot, port);
    spec
}

pub const QCOW2: Base = Some((1, ImageFormat::Qcow2));
