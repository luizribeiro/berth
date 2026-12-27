use std::{collections::BTreeMap, fmt::Display, str::FromStr};

use berth_caps::{Cap, CapReport, CapSet, HostFacts, PlatformFacts, Rejections, Unavailability};
use berth_lower::{
    Arg, BundleProgram, ControlPlan, HostForward, LaunchPlan, LaunchProcess, Lower, LowerInput,
    NativePlan, NetProcess, ProcessRole, ReadError, SocketFile, StopHints, VmmLimits, check,
    resources,
};
use berth_spec::{CpuModel, FirmwareAbi, GuestAbi, PciDevice};
use berth_types::{DeviceSlot, GiB, Mac, MiB, Millis, PciAddr, SemVer};
use serde::{Deserialize, Serialize};

pub struct FakeLower;

/// How well the fake behaves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mood {
    /// Answers at once, and never fails.
    #[default]
    Nominal,
    /// Answers late, refuses commands, loses connections and forgets to answer.
    Adversarial { seed: u64 },
}

/// What the pretended host lacks, so that tests can see what berth does without it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FakeFacts {
    pub without: CapSet,
}

/// In the name of the pretended host's kernel, such as `6.18 without=stop.acpi`.
const WITHOUT: &str = "without=";
/// Any other name of a CPU model is refused, as it is everywhere.
const CPU_MODELS: [&str; 2] = ["EPYC-v4", "Fake-v1"];

/// Arguments in a style of its own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FakePlan {
    pub args: Vec<String>,
}

/// No program accepts it, so a plan of the fake can never start a VM.
const MARKER: &str = "--berth-fake";
const MACHINE: &str = "fake-1";
const NESTED: &str = "nested=on";
pub(crate) const VERSION: SemVer = SemVer::new(1, 0, 0);
/// Below it are the devices that every machine has.
const FIRST_DEVICE_BUS: u8 = 16;

impl FakePlan {
    /// The plan with another mood, for tests.
    #[must_use]
    pub fn with_mood(mut self, mood: Mood) -> Self {
        self.args.retain(|arg| !arg.starts_with("seed="));
        if let Mood::Adversarial { seed } = mood {
            self.args.push(format!("seed={seed}"));
        }
        self
    }

    pub fn mood(&self) -> Mood {
        let seed = self.args.iter().find_map(|arg| arg.strip_prefix("seed="));
        match seed.map(str::parse) {
            Some(Ok(seed)) => Mood::Adversarial { seed },
            _ => Mood::Nominal,
        }
    }

    pub(crate) fn devices(&self) -> Vec<DeviceSlot> {
        let devices = self.values("device").filter_map(|device| {
            let slot = device.split(',').next()?;
            slot.parse().ok()
        });
        devices.collect()
    }

    /// The size of each disk, and whether the guest may write to it.
    pub fn disks(&self) -> impl Iterator<Item = (GiB, bool)> {
        self.values("disk").map(|disk| {
            let mut size = disk.split(',').filter_map(|part| part.parse().ok());
            (GiB(size.next().unwrap_or(0)), disk.ends_with(access(false)))
        })
    }

    pub(crate) fn disk(&self, wanted: &DeviceSlot) -> Option<usize> {
        self.values("disk")
            .position(|disk| disk.split(',').next() == Some(wanted.as_str()))
    }

    /// Whether the guest may run VMs of its own.
    pub fn nested(&self) -> bool {
        self.args.iter().any(|arg| arg == NESTED)
    }

    fn values(&self, name: &str) -> impl Iterator<Item = &str> {
        self.args
            .iter()
            .filter_map(move |arg| arg.strip_prefix(name)?.strip_prefix('='))
    }

    fn optional<T: FromStr<Err: Display>>(&self, name: &str) -> Result<Option<T>, ReadError> {
        let text = self.values(name).next();
        text.map(|text| parse(name, text)).transpose()
    }

    fn value<T: FromStr<Err: Display>>(&self, name: &str) -> Result<T, ReadError> {
        let value = self.optional(name)?;
        value.ok_or_else(|| ReadError(format!("{name} is missing")))
    }
}

fn parse<T: FromStr<Err: Display>>(name: &str, text: &str) -> Result<T, ReadError> {
    text.parse()
        .map_err(|error| ReadError(format!("{name}={text}: {error}")))
}

impl NativePlan for FakePlan {
    fn process(&self) -> LaunchProcess {
        let marker = Arg::Lit(MARKER.to_owned());
        let args = self.args.iter().cloned().map(Arg::Lit);
        LaunchProcess {
            role: ProcessRole::Vmm,
            program: BundleProgram::Qemu,
            argv: std::iter::once(marker).chain(args).collect(),
        }
    }

    fn from_process(process: &LaunchProcess) -> Result<Self, ReadError> {
        let args = process.argv.iter().map(|arg| match arg {
            Arg::Lit(text) => Ok(text.clone()),
            _ => Err(ReadError("the fake opens no files".into())),
        });
        let mut args: Vec<_> = args.collect::<Result<_, _>>()?;
        if args.first().is_none_or(|marker| marker != MARKER) {
            return Err(ReadError("not a plan of the fake".into()));
        }
        args.remove(0);
        Ok(Self { args })
    }

    fn control(&self) -> ControlPlan {
        ControlPlan::InProcess
    }

    fn caps(&self) -> CapSet {
        let without: CapSet = (self.values("without"))
            .filter_map(|cap| cap.parse().ok())
            .collect();
        &caps() - &without
    }
}

/// The fake boots only with firmware. The node handles image materialization before launch.
fn caps() -> CapSet {
    let caps = Cap::ALL.iter().copied();
    caps.filter(|cap| !matches!(cap, Cap::DirectKernel | Cap::DiskMaterialize))
        .collect()
}

impl Lower for FakeLower {
    const ID: &'static str = "fake";
    type Facts = FakeFacts;
    type Native = FakePlan;

    fn interpret(host: &HostFacts, _probe: &[u8]) -> Result<PlatformFacts<FakeFacts>, ReadError> {
        let words = host.kernel.split(' ');
        let without = words.filter_map(|word| word.strip_prefix(WITHOUT)?.parse().ok());
        Ok(PlatformFacts {
            backend: Self::ID.parse().map_err(|_| ReadError(Self::ID.into()))?,
            vmm_version: VERSION,
            host: host.clone(),
            limits: berth_caps::Limits {
                max_vcpus: host.cpu.threads,
                max_memory: host.memory,
                max_disks: 16,
                max_nics: 1,
            },
            native: FakeFacts {
                without: without.collect(),
            },
        })
    }

    fn declared(facts: &PlatformFacts<FakeFacts>) -> CapReport {
        let mut report = CapReport::new(caps(), facts.limits);
        report.cpu_models = CPU_MODELS.map(str::to_owned).into();
        report.nested_cpu_models.clone_from(&report.cpu_models);
        for &cap in &facts.native.without {
            let why = Unavailability::KernelLacks(format!("{cap}, or so the test says"));
            report.unavailable.insert(cap, why);
        }
        report
    }

    fn lower(input: &LowerInput<'_, FakeFacts>) -> Result<LaunchPlan<FakePlan>, Rejections> {
        check(input, &Self::declared(input.facts)).into_result()?;
        let spec = input.spec;
        let identity = &spec.identity;
        let mut args = vec![
            format!("vcpus={}", spec.vcpus),
            format!("memory={}", spec.memory.0),
        ];
        args.extend(spec.smbios_uuid().map(|uuid| format!("smbios={uuid}")));
        args.extend(spec.vmgenid().map(|id| format!("vmgenid={id}")));
        if spec.cpu_model != CpuModel::Host {
            args.push(format!("cpu={}", spec.cpu_model));
        }
        if spec.nested {
            args.push(NESTED.to_owned());
        }
        let without = input.facts.native.without.iter();
        args.extend(without.map(|cap| format!("without={cap}")));
        for disk in &spec.disks {
            let (slot, format, size) = (&disk.slot, disk.format, disk.size);
            let access = access(disk.read_only);
            args.push(format!("disk={slot},{format:?},{size},{access}"));
            if let Some(order) = disk.boot_order {
                args.push(format!("boot={slot},{order}"));
            }
        }
        if spec.seed.is_some() {
            args.push(format!("disk=seed,Raw,0,{}", access(true)));
        }
        let mut pci = Vec::new();
        let mut add = |slot: &DeviceSlot, model: &str, property: &str, value: &dyn Display| {
            let port = identity.ports.get(slot).copied().unwrap_or_default();
            args.push(format!("device={slot},{model},{port},{property}={value}"));
            pci.push(device(slot.clone(), model, port));
        };
        for disk in &spec.disks {
            if let Some(serial) = identity.disk_serials.get(&disk.slot) {
                add(&disk.slot, "fake-disk", "serial", serial);
            }
        }
        for nic in &spec.nics {
            if let Some(mac) = identity.macs.get(&nic.slot) {
                add(&nic.slot, "fake-nic", "mac", mac);
            }
        }
        let net = spec.nics.first().and_then(|nic| {
            let forwards = nic.forwards.iter().map(|forward| HostForward {
                protocol: forward.protocol,
                host: forward.host,
                guest_port: forward.guest_port,
            });
            Some(NetProcess {
                mac: *identity.macs.get(&nic.slot)?,
                reach: nic.reach,
                forwards: forwards.collect(),
            })
        });
        let native = FakePlan { args };
        Ok(LaunchPlan {
            backend: Self::ID.into(),
            platform_rev: 1,
            abi: GuestAbi {
                machine: machine(),
                cpu_model: spec.cpu_model.to_string(),
                nested: spec.nested,
                vcpus: spec.vcpus,
                memory: spec.memory,
                firmware: FIRMWARE,
                pci,
                macs: identity.macs.clone(),
                disk_serials: identity.disk_serials.clone(),
                smbios_uuid: spec.smbios_uuid(),
                vmgenid: spec.vmgenid(),
            },
            native,
            resources: resources(
                spec,
                &[SocketFile::Qmp, SocketFile::Events, SocketFile::Serial],
            ),
            sidecars: Vec::new(),
            net,
            limits: VmmLimits {
                memory_max: Self::memory_max(spec.memory, spec.vcpus.into()),
                tasks_max: 256,
                nofile: 1024,
            },
            stop: StopHints {
                quit_grace: Millis(5_000),
            },
            bringup_timeout: Millis(60_000),
        })
    }

    fn memory_max(memory: MiB, _vcpus: u32) -> MiB {
        MiB(memory.0 + 512)
    }

    fn readback(native: &FakePlan) -> Result<GuestAbi, ReadError> {
        let mut abi = GuestAbi {
            machine: machine(),
            cpu_model: native.values("cpu").next().unwrap_or("host").to_owned(),
            nested: native.nested(),
            vcpus: native.value("vcpus")?,
            memory: MiB(native.value("memory")?),
            firmware: FIRMWARE,
            pci: Vec::new(),
            macs: BTreeMap::new(),
            disk_serials: BTreeMap::new(),
            smbios_uuid: native.optional("smbios")?,
            vmgenid: native.optional("vmgenid")?,
        };
        for text in native.values("device") {
            let malformed = || ReadError(format!("device={text} is malformed"));
            let parts: Vec<_> = text.splitn(4, ',').collect();
            let [slot, model, port, property] = parts[..] else {
                return Err(malformed());
            };
            let slot: DeviceSlot = parse("device", slot)?;
            abi.pci
                .push(device(slot.clone(), model, parse("port", port)?));
            if let Some(serial) = property.strip_prefix("serial=") {
                abi.disk_serials.insert(slot, serial.to_owned());
            } else if let Some(mac) = property.strip_prefix("mac=") {
                abi.macs.insert(slot, parse::<Mac>("mac", mac)?);
            } else {
                return Err(malformed());
            }
        }
        Ok(abi)
    }
}

const fn access(read_only: bool) -> &'static str {
    if read_only { "ro" } else { "rw" }
}

const FIRMWARE: FirmwareAbi = FirmwareAbi {
    code_size: 4 << 20,
    vars_size: 512 << 10,
};

pub(crate) fn machine() -> berth_types::MachineType {
    MACHINE
        .parse()
        .unwrap_or_else(|_| panic!("{MACHINE} is not a machine type"))
}

fn device(slot: DeviceSlot, model: &str, port: u8) -> PciDevice {
    PciDevice {
        addr: PciAddr {
            bus: FIRST_DEVICE_BUS.wrapping_add(port),
            device: 0,
            function: 0,
        },
        model: model.to_owned(),
        slot,
    }
}
