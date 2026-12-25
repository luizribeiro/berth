//! What must hold for every backend, and the inputs to try it with.

use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddrV4},
};

use berth_caps::{CpuFacts, HostFacts, Limits, PlatformFacts};
use berth_privd_proto::RenderedLaunch;
use berth_spec::{
    CpuModel, FirmwareKind, GuestIdentity, ResolvedDisk, ResolvedForward, ResolvedNic,
    ResolvedVmSpec, VmClass,
};
use berth_types::{
    Arch, DeviceSlot, Generation, GiB, ImageFormat, Mac, MiB, Millis, Name, Protocol, RuntimeId,
    SemVer, Sha256, UnixMillis, VmId, VolumeId,
};
use proptest::{
    array::uniform10,
    collection::{btree_map, vec},
    option,
    prelude::*,
};
use uuid::Uuid;

use crate::{LaunchContext, LaunchPlan, Lower, LowerInput, NativePlan, check, native_plan};

/// A context that is valid for any plan.
pub fn context(spec: &ResolvedVmSpec) -> LaunchContext {
    LaunchContext {
        vm: spec.vm,
        generation: spec.generation,
        runtime: RuntimeId::of(b"bundle"),
        graceful: Millis(60_000),
    }
}

pub fn host(arch: Arch) -> HostFacts {
    HostFacts {
        arch,
        kernel: "6.18.0".into(),
        kvm: true,
        nested: false,
        cpu: CpuFacts {
            vendor: "GenuineIntel".into(),
            model: "Test".into(),
            threads: 64,
        },
        memory: MiB(256 << 10),
    }
}

/// A host that is large enough for every spec from [`spec`].
pub fn facts<L: Lower>(arch: Arch, native: L::Facts) -> PlatformFacts<L::Facts> {
    PlatformFacts {
        backend: L::ID
            .parse()
            .unwrap_or_else(|_| panic!("{} is not a backend id", L::ID)),
        vmm_version: SemVer::new(11, 1, 2),
        host: host(arch),
        limits: Limits {
            max_vcpus: 64,
            max_memory: MiB(128 << 10),
            max_disks: 16,
            max_nics: 1,
        },
        native,
    }
}

fn volume() -> impl Strategy<Value = VolumeId> {
    uniform10(any::<u8>()).prop_map(|rand| VolumeId::new(UnixMillis(1), rand))
}

type Disk = (VolumeId, Option<(u8, bool)>, u64, bool, Option<u8>);

/// A CPU model that the test facts of every backend have.
pub const NAMED_CPU: &str = "EPYC-v4";

/// Specs as the node resolves them: complete, consistent and with distinct volumes.
pub fn spec(arch: Arch) -> impl Strategy<Value = ResolvedVmSpec> {
    let name = || "[a-z]([a-z0-9-]{0,20}[a-z0-9])?".prop_map(|name| name.parse::<Name>());
    let names = move |max| {
        btree_map(
            name().prop_filter_map("a name", Result::ok),
            any::<()>(),
            max,
        )
    };
    let disk = (
        volume(),
        option::of((0u8..3, any::<bool>())),
        1u64..500,
        any::<bool>(),
        option::of(1u8..4),
    );
    let cpu = prop_oneof![
        Just(CpuModel::Host),
        Just(CpuModel::Named(NAMED_CPU.to_owned()))
    ];
    let shape = (1u16..=64, cpu, 128u64..=65536, any::<bool>(), 1u64..100);
    let devices = (
        names(0..6),
        vec(disk, 6),
        option::of(name().prop_filter_map("a name", Result::ok)),
        btree_map(1024u16..=u16::MAX, 1u16..=u16::MAX, 0..4),
        volume(),
        option::of(volume()),
    );
    let seed = (any::<[u8; 16]>(), any::<[u8; 16]>(), any::<[u8; 5]>());
    (shape, devices, seed).prop_map(move |(shape, devices, (smbios, vmgenid, mac))| {
        let (vcpus, cpu_model, memory, sandbox, generation) = shape;
        let (disk_names, disks, nic, forwards, nvram, seed) = devices;
        let nic = nic.map(|name| ResolvedNic {
            slot: DeviceSlot::nic(&name),
            forwards: forwards.into_iter().map(forward).collect(),
        });
        let disks: Vec<_> = disk_names.keys().zip(disks).map(resolve_disk).collect();
        let slots: Vec<_> = disks
            .iter()
            .map(|disk| disk.slot.clone())
            .chain(nic.iter().map(|nic| nic.slot.clone()))
            .collect();
        let mac = Mac::new([2, mac[0], mac[1], mac[2], mac[3], mac[4]]);
        ResolvedVmSpec {
            vm: VmId::new(UnixMillis(1), [1; 10]),
            name: Name::default_project(),
            generation: Generation(generation),
            class: if sandbox {
                VmClass::Sandbox
            } else {
                VmClass::Pet
            },
            arch,
            vcpus,
            cpu_model,
            memory: MiB(memory),
            firmware: FirmwareKind::Uefi,
            nvram,
            seed,
            identity: GuestIdentity {
                smbios_uuid: Uuid::from_bytes(smbios),
                vmgenid: Uuid::from_bytes(vmgenid),
                macs: nic.iter().map(|nic| (nic.slot.clone(), mac)).collect(),
                disk_serials: disks
                    .iter()
                    .enumerate()
                    .map(|(index, disk)| (disk.slot.clone(), format!("SERIAL{index}")))
                    .collect(),
                ports: slots.into_iter().zip(0..).collect(),
            },
            disks,
            nics: nic.into_iter().collect(),
        }
    })
}

fn forward((host, guest_port): (u16, u16)) -> ResolvedForward {
    ResolvedForward {
        protocol: if host % 2 == 0 {
            Protocol::Tcp
        } else {
            Protocol::Udp
        },
        host: SocketAddrV4::new(Ipv4Addr::LOCALHOST, host),
        guest_port,
    }
}

fn resolve_disk(
    (name, (volume, base, size, read_only, boot_order)): (&Name, Disk),
) -> ResolvedDisk {
    ResolvedDisk {
        slot: DeviceSlot::disk(name),
        volume,
        format: match base {
            Some(_) => ImageFormat::Qcow2,
            None => ImageFormat::Raw,
        },
        // One digest always has one format.
        base: base.map(|(image, _)| {
            let format = if image == 0 {
                ImageFormat::Raw
            } else {
                ImageFormat::Qcow2
            };
            (Sha256::of(&[image]), format)
        }),
        size: GiB(size),
        read_only,
        boot_order,
    }
}

/// Lowers `input` and checks everything that a caller relies on. Returns the plan if there is one.
pub fn audit<L: Lower>(
    input: &LowerInput<'_, L::Facts>,
) -> Result<Option<LaunchPlan<L::Native>>, String> {
    let ensure = |condition: bool, what: &str| {
        if condition {
            Ok(())
        } else {
            Err(what.to_owned())
        }
    };
    let result = L::lower(input);
    ensure(L::lower(input) == result, "two runs gave two results")?;
    let report = L::declared(input.facts);
    ensure(
        report.incomplete().is_empty(),
        "a declared capability lacks one that it requires",
    )?;
    let common = check(input, &report);
    let plan = match result {
        Ok(plan) => plan,
        Err(rejections) => {
            ensure(!rejections.0.is_empty(), "a rejection without a reason")?;
            ensure(
                common.0.iter().all(|reason| rejections.0.contains(reason)),
                "a reason to reject is missing",
            )?;
            return Ok(None);
        }
    };
    ensure(
        common.0.is_empty(),
        "a spec was accepted against a common rule",
    )?;

    let native = &plan.native;
    ensure(plan.backend == L::ID, "the plan names another backend")?;
    ensure(
        native.caps().is_subset(&report.effective()),
        "the VM can do what the backend cannot",
    )?;
    let readback = L::readback(native).map_err(|error| error.to_string())?;
    ensure(
        readback == plan.abi,
        "the native plan is not what the ABI claims",
    )?;
    let (abi, spec) = (&plan.abi, input.spec);
    let identity = &spec.identity;
    let cpu_model = match &spec.cpu_model {
        CpuModel::Host => "host",
        CpuModel::Named(model) => model,
    };
    ensure(
        abi.vcpus == spec.vcpus
            && abi.cpu_model == cpu_model
            && abi.memory == spec.memory
            && abi.macs == identity.macs
            && abi.disk_serials == identity.disk_serials
            && abi.smbios_uuid == identity.smbios_uuid
            && abi.vmgenid == identity.vmgenid,
        "the guest does not get the hardware that it asked for",
    )?;
    let addresses: BTreeMap<_, _> = abi.pci.iter().map(|dev| (dev.addr, &dev.slot)).collect();
    ensure(
        addresses.len() == abi.pci.len(),
        "two devices share an address",
    )?;

    let launch = plan
        .render(&context(spec))
        .map_err(|error| error.to_string())?;
    let bytes = launch.to_bytes().map_err(|error| error.to_string())?;
    ensure(
        RenderedLaunch::from_bytes(&bytes).as_ref() == Ok(&launch),
        "the launch file does not survive",
    )?;
    let recovered = native_plan::<L>(&launch).map_err(|error| error.to_string())?;
    ensure(recovered == *native, "the proxy sees another plan")?;
    Ok(Some(plan))
}
