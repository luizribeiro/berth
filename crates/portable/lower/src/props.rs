//! What must hold for every backend, and the inputs to try it with.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{Ipv4Addr, SocketAddrV4},
};

use proptest::{
    array::uniform10,
    collection::{btree_map, vec},
    option,
    prelude::*,
    sample::select,
};
use roost_caps::{Cap, CapSet, CpuFacts, HostFacts, Limits, Offer, PlatformFacts, Rejections};
use roost_privd_proto::RenderedLaunch;
use roost_spec::{
    CpuModel, FirmwareKind, GuestIdentity, ResolvedDisk, ResolvedForward, ResolvedNic,
    ResolvedVmSpec, SEED_SERIAL,
};
use roost_types::{
    Arch, DeviceSlot, Generation, GiB, ImageFormat, Mac, MiB, Millis, Name, Protocol, Reach,
    RuntimeId, SemVer, Sha256, UnixMillis, VmId, VolumeId,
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
        cpu_weight: 100,
    }
}

pub fn host(arch: Arch) -> HostFacts {
    HostFacts {
        arch,
        kernel: "6.18.0".into(),
        kvm: true,
        virtual_machine: Some(false),
        nesting: true,
        weighs_cpus: true,
        cpu: CpuFacts {
            vendor: "AuthenticAMD".into(),
            name: "Test".into(),
            features: BTreeSet::new(),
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

pub fn named_cpu() -> CpuModel {
    NAMED_CPU.parse().unwrap_or(CpuModel::Host)
}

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
    let cpu = prop_oneof![Just(CpuModel::Host), Just(named_cpu())];
    let shape = (1u16..=64, cpu, any::<bool>(), 128u64..=65536, 1u64..100);
    let devices = (
        names(0..6),
        vec(disk, 6),
        option::of(name().prop_filter_map("a name", Result::ok)),
        btree_map(1024u16..=u16::MAX, 1u16..=u16::MAX, 0..4),
        volume(),
        option::of(volume()),
    );
    let seed = (any::<[u8; 16]>(), any::<[u8; 16]>(), any::<[u8; 5]>());
    let granted = any::<u32>();
    let reach = select(Reach::ALL);
    (shape, devices, seed, granted, reach).prop_map(move |all| {
        let (shape, devices, seed, granted, reach) = all;
        let (smbios, vmgenid, mac) = seed;
        let (vcpus, cpu_model, nested, memory, generation) = shape;
        let (disk_names, disks, nic, forwards, nvram, seed) = devices;
        let nic = nic.map(|name| ResolvedNic {
            slot: DeviceSlot::nic(&name),
            reach,
            forwards: forwards.into_iter().map(forward).collect(),
        });
        let disks: Vec<_> = disk_names.keys().zip(disks).map(resolve_disk).collect();
        let slots: Vec<_> = disks
            .iter()
            .map(|disk| disk.slot.clone())
            .chain(nic.iter().map(|nic| nic.slot.clone()))
            .collect();
        let mac = Mac::new([2, mac[0], mac[1], mac[2], mac[3], mac[4]]);
        let mut spec = ResolvedVmSpec {
            vm: VmId::new(UnixMillis(1), [1; 10]),
            name: Name::default_project(),
            generation: Generation(generation),
            arch,
            vcpus,
            cpu_model,
            nested,
            memory: MiB(memory),
            firmware: FirmwareKind::Uefi,
            nvram,
            seed,
            has: CapSet::new(),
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
        };
        let wishes = spec.needs().wishes.into_keys().enumerate();
        let wishes = wishes.filter(|(index, _)| granted >> index & 1 == 1);
        spec.has = wishes.map(|(_, cap)| cap).collect();
        spec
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
    let mut disk_serials = abi.disk_serials.clone();
    disk_serials.retain(|_, serial| spec.seed.is_none() || serial != SEED_SERIAL);
    ensure(
        abi.vcpus == spec.vcpus
            && abi.cpu_model == spec.cpu_model.to_string()
            && abi.nested == spec.nested
            && abi.memory == spec.memory
            && abi.macs == identity.macs
            && disk_serials == identity.disk_serials
            && abi.smbios_uuid == spec.smbios_uuid()
            && abi.vmgenid == spec.vmgenid(),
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

/// Two disks on an image, a seed and a network interface with a forward. Every wish is granted.
pub fn example(arch: Arch) -> ResolvedVmSpec {
    let name = |text: &str| -> Name { text.parse().unwrap_or_else(|_| Name::root_disk()) };
    let volume = |n: u8| VolumeId::new(UnixMillis(1), [n; 10]);
    let disk = |text: &str, n: u8| {
        resolve_disk((&name(text), (volume(n), Some((1, true)), 10, false, None)))
    };
    let disks = vec![disk("root", 1), disk("data", 2)];
    let nic = DeviceSlot::nic(&name("lan"));
    let slots = disks.iter().map(|disk| disk.slot.clone());
    let mut spec = ResolvedVmSpec {
        vm: VmId::new(UnixMillis(1), [1; 10]),
        name: Name::default_project(),
        generation: Generation(1),
        arch,
        vcpus: 2,
        cpu_model: CpuModel::Host,
        nested: false,
        memory: MiB(2048),
        firmware: FirmwareKind::Uefi,
        nvram: volume(100),
        seed: Some(volume(101)),
        has: CapSet::new(),
        identity: GuestIdentity {
            smbios_uuid: Uuid::from_bytes([1; 16]),
            vmgenid: Uuid::from_bytes([2; 16]),
            macs: [(nic.clone(), Mac::new([2, 0, 0, 0, 0, 1]))].into(),
            disk_serials: slots
                .clone()
                .zip(["ONE".to_owned(), "TWO".to_owned()])
                .collect(),
            ports: slots.chain([nic.clone()]).zip(0..).collect(),
        },
        disks,
        nics: vec![ResolvedNic {
            slot: nic,
            reach: Reach::Lan,
            forwards: vec![forward((2222, 22))],
        }],
    };
    spec.has = spec.needs().wishes.into_keys().collect();
    spec
}

/// What an interface may reach if the backend offers little.
pub fn reach(offer: &Offer) -> Reach {
    let limits = [
        (Reach::Lan, Cap::ReachLan),
        (Reach::Internet, Cap::ReachInternet),
    ];
    let kept = limits.iter().find(|(_, cap)| offer.has(*cap).is_ok());
    kept.map_or(Reach::All, |(reach, _)| *reach)
}

/// [`example`] without what the backend does not offer, so that one that offers little can still be
/// asked about the rest. Fails if it can have no VM at all.
pub fn offered(offer: &Offer) -> Result<ResolvedVmSpec, Rejections> {
    let mut spec = example(offer.arch);
    if offer.has(Cap::BootUefi).is_err() && offer.has(Cap::DirectKernel).is_ok() {
        spec.firmware = FirmwareKind::Linux;
    }
    spec.nested = offer.has(Cap::NestedOff).is_err();
    for nic in &mut spec.nics {
        nic.reach = reach(offer);
        if offer.has(Cap::PortForward).is_err() {
            nic.forwards.clear();
        }
    }
    if offer.has(Cap::CloudInit).is_err() {
        spec.seed = None;
    }
    let limits = &offer.limits;
    spec.vcpus = spec.vcpus.min(limits.max_vcpus);
    spec.memory = spec.memory.min(limits.max_memory);
    let limit = |cap, max: u16| offer.has(cap).map_or(0, |()| max.into());
    spec.disks
        .truncate(limit(Cap::DiskSerial, limits.max_disks));
    spec.nics.truncate(limit(Cap::StableMac, limits.max_nics));
    if offer.has(Cap::DiskOverlay).is_err() {
        for disk in &mut spec.disks {
            (disk.base, disk.format) = (None, ImageFormat::Raw);
        }
    }
    let disks = spec.disks.iter().map(|disk| &disk.slot);
    let slots: Vec<_> = disks.chain(spec.nics.iter().map(|nic| &nic.slot)).collect();
    let identity = &mut spec.identity;
    identity
        .disk_serials
        .retain(|slot, _| slots.contains(&slot));
    identity.macs.retain(|slot, _| slots.contains(&slot));
    identity.ports.retain(|slot, _| slots.contains(&slot));
    spec.has = CapSet::new();
    spec.has = offer.grant(&spec.needs());
    offer.refuse(&spec.needs()).into_result()?;
    Ok(spec)
}

/// A part of a plan that a backend must not forget when a field changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    /// What the VMM itself is told.
    Vmm,
    /// The files and the network that the VMM gets from its host.
    Host,
}

impl Part {
    fn is_same<N: Eq>(self, one: &LaunchPlan<N>, other: &LaunchPlan<N>) -> bool {
        match self {
            Self::Vmm => one.native == other.native,
            Self::Host => (&one.resources, &one.net) == (&other.resources, &other.net),
        }
    }
}

struct Variation {
    field: String,
    /// Each of these has to change with the field.
    shows: &'static [Part],
    spec: ResolvedVmSpec,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Devices {
    Host,
    /// The framework assigns bus addresses and provides networking inside the VMM.
    Framework,
}

/// The spec once for each of its fields, with another value in that field. The patterns name every
/// field, so that a new one does not compile before somebody has decided what it changes.
fn variations(spec: &ResolvedVmSpec, cpu: &CpuModel, devices: Devices) -> Vec<Variation> {
    let ResolvedVmSpec {
        // Only for people and for roost itself.
        vm: _,
        name: _,
        generation: _,
        arch: _,
        vcpus: _,
        cpu_model: _,
        nested: _,
        memory: _,
        firmware: _,
        nvram: _,
        seed: _,
        disks,
        nics,
        has: _,
        identity,
    } = spec;
    for disk in disks {
        let ResolvedDisk {
            // Its name, by which the identity knows it.
            slot: _,
            volume: _,
            // Follows from `base`.
            format: _,
            base: _,
            size: _,
            read_only: _,
            boot_order: _,
        } = disk;
    }
    for ResolvedNic {
        slot: _,
        reach: _,
        forwards,
    } in nics
    {
        for forward in forwards {
            let ResolvedForward {
                protocol: _,
                host: _,
                guest_port: _,
            } = forward;
        }
    }
    let GuestIdentity {
        smbios_uuid: _,
        vmgenid: _,
        macs: _,
        disk_serials: _,
        ports: _,
    } = identity;

    let other = VolumeId::new(UnixMillis(2), [9; 10]);
    let forward = |change: &dyn Fn(&mut ResolvedForward)| {
        let forwards = |nic: &mut ResolvedNic| nic.forwards.iter_mut().for_each(change);
        with(spec, |spec| spec.nics.iter_mut().for_each(forwards))
    };
    let identity =
        |change: &dyn Fn(&mut GuestIdentity)| with(spec, |spec| change(&mut spec.identity));
    let without = |cap: Cap| with(spec, |spec| spec.has.retain(|has| *has != cap));
    let (vmm, host, both) = (
        &[Part::Vmm][..],
        &[Part::Host][..],
        &[Part::Vmm, Part::Host][..],
    );
    let variations = [
        (
            "arch",
            vmm,
            with(spec, |spec| {
                spec.arch = match spec.arch {
                    Arch::X86_64 => Arch::Aarch64,
                    Arch::Aarch64 => Arch::X86_64,
                }
            }),
        ),
        // Less of it is within every limit.
        (
            "vcpus",
            vmm,
            with(spec, |spec| spec.vcpus = spec.vcpus.div_ceil(2)),
        ),
        ("memory", vmm, with(spec, |spec| spec.memory.0 /= 2)),
        (
            "cpu_model",
            vmm,
            with(spec, |spec| spec.cpu_model.clone_from(cpu)),
        ),
        ("nested", vmm, with(spec, |spec| spec.nested = !spec.nested)),
        (
            "firmware",
            both,
            with(spec, |spec| {
                spec.firmware = match spec.firmware {
                    FirmwareKind::Uefi => FirmwareKind::Linux,
                    FirmwareKind::Linux => FirmwareKind::Uefi,
                };
            }),
        ),
        (
            "nvram",
            host,
            with(spec, |spec| {
                if spec.has.contains(&Cap::PersistentNvram) {
                    spec.nvram = other;
                }
            }),
        ),
        ("seed", both, with(spec, |spec| spec.seed = None)),
        ("disks", both, with(spec, |spec| drop(spec.disks.pop()))),
        (
            "disks.boot_order",
            vmm,
            with(spec, |spec| {
                if let [_, .., last] = &mut spec.disks[..] {
                    last.boot_order = Some(1);
                }
            }),
        ),
        (
            "nics",
            if devices == Devices::Host { both } else { vmm },
            with(spec, |spec| spec.nics.clear()),
        ),
        (
            "nics.reach",
            host,
            with(spec, |spec| {
                for nic in &mut spec.nics {
                    // Every backend can do without a limit.
                    let is_limited = nic.reach != Reach::All;
                    nic.reach = if is_limited { Reach::All } else { Reach::Lan };
                }
            }),
        ),
        (
            "nics.forwards.protocol",
            host,
            forward(&|forward| forward.protocol = Protocol::Udp),
        ),
        (
            "nics.forwards.host, the address",
            host,
            forward(&|forward| forward.host.set_ip(Ipv4Addr::new(127, 0, 0, 9))),
        ),
        (
            "nics.forwards.host, the port",
            host,
            forward(&|forward| forward.host.set_port(2223)),
        ),
        (
            "nics.forwards.guest_port",
            host,
            forward(&|forward| forward.guest_port = 23),
        ),
        // A backend that gives a VM more than it had changes its hardware. The guest finds out about
        // its UEFI variables only at the next boot.
        ("has, without abi.smbios", vmm, without(Cap::SmbiosIdentity)),
        ("has, without identity.vmgenid", vmm, without(Cap::VmGenId)),
        (
            "identity.smbios_uuid",
            vmm,
            with(spec, |spec| {
                if spec.smbios_uuid().is_some() {
                    spec.identity.smbios_uuid = Uuid::from_bytes([9; 16]);
                }
            }),
        ),
        (
            "identity.vmgenid",
            vmm,
            with(spec, |spec| {
                if spec.vmgenid().is_some() {
                    spec.identity.vmgenid = Uuid::from_bytes([9; 16]);
                }
            }),
        ),
        (
            "identity.macs",
            vmm,
            identity(&|identity| {
                let macs = identity.macs.values_mut();
                macs.for_each(|mac| *mac = Mac::new([2, 0, 0, 0, 0, 9]));
            }),
        ),
        (
            "identity.disk_serials",
            vmm,
            identity(&|identity| {
                let serials = identity.disk_serials.values_mut();
                serials.for_each(|serial| serial.push('X'));
            }),
        ),
        (
            "identity.ports",
            vmm,
            identity(&|identity| {
                if devices == Devices::Host {
                    identity.ports.values_mut().for_each(|port| *port += 1);
                }
            }),
        ),
    ];
    let variations = variations.map(|(field, shows, spec)| (field.to_owned(), shows, spec));
    // A backend that treats one disk in another way than the rest must not get past this.
    let disks = (0..spec.disks.len()).flat_map(|index| {
        let disk =
            |change: &dyn Fn(&mut ResolvedDisk)| with(spec, |spec| change(&mut spec.disks[index]));
        [
            ("volume", host, disk(&|disk| disk.volume = other)),
            (
                "base",
                host,
                disk(&|disk| {
                    if let Some((digest, _)) = &mut disk.base {
                        *digest = Sha256::of(b"other");
                    }
                }),
            ),
            (
                "base, without one",
                both,
                disk(&|disk| (disk.base, disk.format) = (None, ImageFormat::Raw)),
            ),
            (
                "size",
                host,
                // The file of a raw disk has its size, and nobody has to say it.
                disk(&|disk| disk.size.0 += u64::from(disk.base.is_some())),
            ),
            ("read_only", both, disk(&|disk| disk.read_only = true)),
        ]
        .map(|(field, shows, changed)| {
            let slot = &spec.disks[index].slot;
            (format!("disks.{slot}.{field}"), shows, changed)
        })
    });
    let variations = variations.into_iter().chain(disks);
    // What is not offered is not in the spec, so it has no other value.
    let variations = variations.filter(|(_, _, changed)| changed != spec);
    let variations = variations.map(|(field, shows, spec)| Variation { field, shows, spec });
    variations.collect()
}

fn with(spec: &ResolvedVmSpec, change: impl FnOnce(&mut ResolvedVmSpec)) -> ResolvedVmSpec {
    let mut spec = spec.clone();
    change(&mut spec);
    spec
}

/// Fails if the backend ignores a change of some field, or refuses one that it offers. Both are a
/// promise to the user that nobody keeps.
pub fn every_field_counts<L: Lower>(facts: &PlatformFacts<L::Facts>) -> Result<(), String> {
    every_field_counts_with::<L>(facts, Devices::Host)
}

pub fn every_field_counts_with<L: Lower>(
    facts: &PlatformFacts<L::Facts>,
    devices: Devices,
) -> Result<(), String> {
    let report = L::declared(facts);
    let offer = report.offer(facts);
    if report.cpu_models.is_empty() && offer.has(Cap::CpuModels).is_ok() {
        return Err(format!("{} offers CPU models and names none", L::ID));
    }
    let lower = |spec: &ResolvedVmSpec| L::lower(&LowerInput { spec, facts });
    let Ok(spec) = offered(&offer) else {
        return match lower(&example(offer.arch)) {
            Ok(_) => Err(format!("{} makes a VM that it does not offer", L::ID)),
            Err(_) => Ok(()),
        };
    };
    let plan = lower(&spec).map_err(|why| format!("{} refuses what it offers: {why}", L::ID))?;
    let mut cpus = report.cpu_models.iter();
    let cpu = cpus.find_map(|name| name.parse().ok());
    let cpu = cpu.unwrap_or_else(named_cpu);
    let mut ignored = Vec::new();
    for Variation { field, shows, spec } in variations(&spec, &cpu, devices) {
        match lower(&spec) {
            Ok(changed) => {
                let same = shows.iter().filter(|part| part.is_same(&plan, &changed));
                ignored.extend(same.map(|part| format!("{field} (for the {part:?})")));
            }
            Err(why) if offer.refuse(&spec.needs()).0.is_empty() => {
                return Err(format!(
                    "{} offers another {field} and refuses it: {why}",
                    L::ID
                ));
            }
            Err(_) => {}
        }
    }
    if ignored.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} makes the same VM whatever these fields say: {}",
        L::ID,
        ignored.join(", ")
    ))
}
