use roost_caps::{
    Cap, CapReport, CapSet, HostFacts, Limits, Need, PlatformFacts, Rejections, Unavailability,
};
use roost_lower::{
    Arg, BundleProgram, HostForward, LaunchPlan, LaunchProcess, LaunchResource, LaunchResourceKind,
    Lower, LowerInput, NativePlan, NetProcess, Probe, ProcessRole, ReadError, SidecarRole,
    SlotName, SocketFile, StopHints, VmmLimits, check, resources, slot_name,
};
use roost_spec::{CpuModel, FirmwareAbi, GuestAbi, PciDevice, ResolvedVmSpec, SEED_SERIAL};
use roost_types::{
    ARM_VIRT_FLASH_BANK_BYTES, Arch, DeviceSlot, ImageFormat, MachineType, MiB, Millis, PciAddr,
    Sha256, X86_OVMF_VARS_BYTES,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{QemuFacts, facts, readback};

pub struct QemuLower;
pub struct QemuHvfLower;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Accelerator {
    Kvm,
    Hvf,
}

impl Accelerator {
    const ALL: [Self; 2] = [Self::Kvm, Self::Hvf];

    const fn name(self) -> &'static str {
        match self {
            Self::Kvm => "kvm",
            Self::Hvf => "hvf",
        }
    }

    /// The one that a command line asks for. `None` for any that no lowerer here writes, whose guest
    /// has nothing that Roost could promise.
    fn of(args: &[Arg]) -> Option<Self> {
        let flag = Arg::Lit("-accel".into());
        let value = match args.iter().skip_while(|arg| **arg != flag).nth(1)? {
            Arg::Joined(parts) => parts.first()?,
            value => value,
        };
        let Arg::Lit(value) = value else { return None };
        let name = value.split(',').next()?;
        Self::ALL.into_iter().find(|accel| accel.name() == name)
    }

    fn report(self, limits: Limits) -> CapReport {
        let caps = match self {
            Self::Kvm => CAPS.into(),
            Self::Hvf => [
                Cap::CloudInit,
                Cap::BootUefi,
                Cap::PersistentNvram,
                Cap::SerialConsole,
                Cap::DiskSerial,
                Cap::DiskOverlay,
                Cap::DiskGrow,
                Cap::BootOrder,
                Cap::Nested,
                Cap::NestedOff,
                Cap::AcpiShutdown,
                Cap::Pause,
                Cap::Reset,
                Cap::ReadoptAfterControllerCrash,
                Cap::GuestShutdownEvent,
                Cap::GuestPanicEvent,
            ]
            .into(),
        };
        let mut report = CapReport::new(caps, limits);
        if self == Self::Hvf {
            // QMP supports more than the macOS runner can promise for the descriptors it hands off.
            report.unavailable.insert(
                Cap::DiskOverlay,
                Unavailability::WrongHost(
                    "QEMU/HVF requires independent raw disks. Flatten the image before booting it"
                        .into(),
                ),
            );
            report.unavailable.insert(
                Cap::DiskGrow,
                Unavailability::WrongHost(
                    "QEMU/HVF does not support live disk growth. Stop the VM before growing its raw disk".into(),
                ),
            );
        }
        report
    }

    pub(crate) fn memory_object(self) -> &'static str {
        match self {
            Self::Kvm => "memory-backend-memfd",
            Self::Hvf => "memory-backend-ram",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QemuArgv {
    pub args: Vec<Arg>,
}

/// Belongs to the revision, so an upgrade of QEMU does not change the hardware of a VM.
pub(crate) const Q35: &str = "pc-q35-11.1";
pub(crate) const VIRT: &str = "virt-11.1";

pub(crate) fn machine(arch: Arch) -> &'static str {
    match arch {
        Arch::X86_64 => Q35,
        Arch::Aarch64 => VIRT,
    }
}

/// Every choice in this file that the guest can see is part of it. A VM never starts on another.
const PLATFORM_REV: u16 = 1;

pub(crate) fn machine_options(
    arch: Arch,
    accel: Accelerator,
    nested: bool,
) -> &'static [&'static str] {
    match arch {
        Arch::X86_64 => &["smm=off", "hpet=off", "vmport=off", "dump-guest-core=off"],
        // Darwin QEMU lacks dump-guest-core. The child must inherit a zero core size limit.
        Arch::Aarch64 if accel == Accelerator::Hvf && nested => {
            &["virtualization=on", "gic-version=3"]
        }
        Arch::Aarch64 if accel == Accelerator::Hvf => &["virtualization=off", "gic-version=3"],
        Arch::Aarch64 => &["virtualization=off", "gic-version=3", "dump-guest-core=off"],
    }
}

/// Of a CPU that has to have something. Otherwise the guest silently gets fewer features on a host that
/// lacks some.
pub(crate) const ENFORCE: &str = "enforce=on";
/// What AMD and Intel call the part of a CPU that runs VMs. KVM does not only hide it from a guest whose
/// CPU lacks it: switching it on is then a fault, as it is on a CPU without it.
pub(crate) const NO_NESTING: [&str; 2] = ["svm=off", "vmx=off"];
pub(crate) const NESTING: [&str; 2] = ["svm=on", "vmx=on"];

const ACTIONS: (&str, &str) = (
    "-action",
    "reboot=reset,shutdown=poweroff,panic=shutdown,watchdog=reset",
);

pub(crate) fn fixed(arch: Arch, accel: Accelerator) -> &'static [(&'static str, &'static str)] {
    match arch {
        Arch::Aarch64 if accel == Accelerator::Hvf => &[ACTIONS],
        Arch::Aarch64 => &[ACTIONS, ("-serial", "chardev:serial")],
        Arch::X86_64 => &[
            ("-rtc", "base=utc,driftfix=slew"),
            ACTIONS,
            // Nothing here could wake a sleeping guest up.
            ("-global", "ICH9-LPC.disable_s3=1"),
            ("-global", "ICH9-LPC.disable_s4=1"),
            // A device that patches the guest's own code when asked to. Only 32-bit Windows gains from it,
            // which does not start from this firmware.
            ("-global", "apic-common.vapic=off"),
        ],
    }
}

fn firmware(arch: Arch) -> FirmwareAbi {
    match arch {
        Arch::X86_64 => FirmwareAbi {
            code_size: 3568 << 10,
            vars_size: X86_OVMF_VARS_BYTES,
        },
        Arch::Aarch64 => FirmwareAbi {
            code_size: ARM_VIRT_FLASH_BANK_BYTES,
            vars_size: ARM_VIRT_FLASH_BANK_BYTES,
        },
    }
}

/// Each VM has a vhost-user backend of its own, so all of them can have the same CID.
const GUEST_CID: u32 = 3;

/// Behind the first root ports, in this order. The devices of the spec follow.
const OWN_DEVICES: [&str; 3] = ["channel", "rng", "pvpanic"];
/// Devices 0, 1 and 0x1f of a q35 machine are taken or may be by a display.
const FIRST_PORT_DEVICE: usize = 2;
const FUNCTIONS: usize = 8;
/// Far more than a spec can ask for, and few enough for the bus numbers and the argument list.
const MAX_PORTS: usize = 64;

/// virtio-blk cuts off the rest without a word.
const MAX_SERIAL: usize = 20;
/// For QEMU itself and its sidecars.
const MEMORY_OVERHEAD: MiB = MiB(512);

impl NativePlan for QemuArgv {
    fn process(&self) -> LaunchProcess {
        LaunchProcess {
            role: ProcessRole::Vmm,
            program: BundleProgram::Qemu,
            argv: self.args.clone(),
        }
    }

    fn from_process(process: &LaunchProcess) -> Result<Self, ReadError> {
        Ok(Self {
            args: process.argv.clone(),
        })
    }

    fn caps(&self) -> CapSet {
        // A VM may claim only what its host has, and what it was made with. Once it runs, nobody can
        // ask it for any of these.
        let decided = [
            Cap::CloudInit,
            Cap::PortForward,
            Cap::BootOrder,
            Cap::CpuModels,
            Cap::CpuWeight,
            Cap::Nested,
            Cap::NestedOff,
            Cap::ReachInternet,
            Cap::ReachLan,
            Cap::SmbiosIdentity,
            Cap::VmGenId,
        ];
        let Some(accel) = Accelerator::of(&self.args) else {
            return CapSet::new();
        };
        &accel.report(Limits::default()).effective() - &decided.into()
    }
}

/// Only what this file does and a conformance case has shown. A capability that is not here is
/// refused, which costs its user a sentence.
const CAPS: [Cap; 25] = [
    Cap::CloudInit,
    Cap::PortForward,
    Cap::BootUefi,
    Cap::PersistentNvram,
    Cap::SerialConsole,
    Cap::StableMac,
    Cap::ReachInternet,
    Cap::ReachLan,
    Cap::DiskSerial,
    Cap::SmbiosIdentity,
    Cap::VmGenId,
    Cap::DiskOverlay,
    Cap::DiskGrow,
    Cap::BootOrder,
    Cap::CpuModels,
    Cap::NestedOff,
    Cap::Nested,
    Cap::CpuWeight,
    Cap::AcpiShutdown,
    Cap::Pause,
    Cap::Reset,
    Cap::VsockChannel,
    Cap::ReadoptAfterControllerCrash,
    Cap::GuestShutdownEvent,
    Cap::GuestPanicEvent,
];

impl Lower for QemuLower {
    const ID: &'static str = "qemu";
    const ACCELERATOR: Option<&'static str> = Some(Accelerator::Kvm.name());
    const PROBE: Option<Probe> = Some(facts::PROBE);
    type Facts = QemuFacts;
    type Native = QemuArgv;

    fn interpret(host: &HostFacts, probe: &[u8]) -> Result<PlatformFacts<QemuFacts>, ReadError> {
        facts::interpret(host, probe, Accelerator::Kvm)
    }

    fn declared(facts: &PlatformFacts<QemuFacts>) -> CapReport {
        let mut report = Accelerator::Kvm.report(facts.limits);
        report.blocked = blocked(facts, Accelerator::Kvm);
        if facts.host.arch == Arch::X86_64 && !facts.host.nesting {
            let what = "nested virtualization (the parameter nested of KVM's module is off)";
            let lacks = Unavailability::KernelLacks(what.to_owned());
            report.unavailable.insert(Cap::Nested, lacks);
        }
        if !facts.host.weighs_cpus {
            let why = "systemd has no control group with the controller cpu for the VMs";
            let lacks = Unavailability::WrongHost(why.to_owned());
            report.unavailable.insert(Cap::CpuWeight, lacks);
        }
        if facts.host.arch == Arch::Aarch64 {
            // virt keeps EL2 hidden, and ARM's CPU probe does not certify named models for migration.
            for cap in [
                Cap::Nested,
                Cap::CpuModels,
                Cap::VmGenId,
                Cap::SmbiosIdentity,
            ] {
                report.caps.remove(&cap);
            }
            return report;
        }
        match &facts.native.cpu_models {
            Some(models) if models.is_empty() => {
                let what = "CPU model that this host can provide in full".to_owned();
                let lacks = Unavailability::VmmLacks(what);
                report.unavailable.insert(Cap::CpuModels, lacks);
            }
            Some(models) => {
                report.cpu_models.clone_from(models);
                let nested = &facts.native.nested_cpu_models;
                report.nested_cpu_models.clone_from(nested);
            }
            None => {
                let why = "it may not use KVM itself on this host".to_owned();
                let unknown = Unavailability::NotKnown(why);
                report.unavailable.insert(Cap::CpuModels, unknown);
            }
        }
        report
    }

    fn lower(input: &LowerInput<'_, QemuFacts>) -> Result<LaunchPlan<QemuArgv>, Rejections> {
        lower(input, Self::declared(input.facts), Accelerator::Kvm)
    }

    fn memory_max(memory: MiB, vcpus: u32) -> MiB {
        // KVM and QEMU both map every page of 4 KiB with 8 bytes, and those count too.
        let page_tables = memory.0.div_ceil(256);
        let vcpus = 4 * u64::from(vcpus);
        MiB(memory.0 + page_tables + MEMORY_OVERHEAD.0 + vcpus)
    }

    fn readback(native: &QemuArgv) -> Result<GuestAbi, ReadError> {
        readback::readback(&native.args, Accelerator::Kvm)
    }
}

impl Lower for QemuHvfLower {
    const ID: &'static str = QemuLower::ID;
    const ACCELERATOR: Option<&'static str> = Some(Accelerator::Hvf.name());
    const PROBE: Option<Probe> = Some(facts::HVF_PROBE);
    const EXTENDED_PROBE: Option<Probe> = Some(facts::EL2_PROBE);
    type Facts = QemuFacts;
    type Native = QemuArgv;

    fn interpret(host: &HostFacts, probe: &[u8]) -> Result<PlatformFacts<QemuFacts>, ReadError> {
        facts::interpret(host, probe, Accelerator::Hvf)
    }

    fn declared(facts: &PlatformFacts<QemuFacts>) -> CapReport {
        let mut report = Accelerator::Hvf.report(facts.limits);
        report.blocked = blocked(facts, Accelerator::Hvf);
        if !facts.native.hvf_el2 {
            report.unavailable.insert(Cap::Nested, Unavailability::WrongHost(
                "QEMU/HVF could not enable ARM EL2 on this host. Disable cpu.nested or select a backend offering it".into()
            ));
        }
        report
    }

    fn lower(input: &LowerInput<'_, QemuFacts>) -> Result<LaunchPlan<QemuArgv>, Rejections> {
        lower(input, Self::declared(input.facts), Accelerator::Hvf)
    }

    fn memory_max(memory: MiB, vcpus: u32) -> MiB {
        QemuLower::memory_max(memory, vcpus)
    }

    fn readback(native: &QemuArgv) -> Result<GuestAbi, ReadError> {
        readback::readback(&native.args, Accelerator::Hvf)
    }
}

fn lower(
    input: &LowerInput<'_, QemuFacts>,
    report: CapReport,
    accel: Accelerator,
) -> Result<LaunchPlan<QemuArgv>, Rejections> {
    let mut rejections = check(input, &report);
    check_spec(input.spec, &mut rejections);
    rejections.into_result()?;

    let spec = input.spec;
    let sockets = [SocketFile::Qmp, SocketFile::Events, SocketFile::Serial];
    let mut resources = resources(spec, &sockets);
    let sidecars = match accel {
        Accelerator::Kvm => vec![vsock_sidecar()],
        Accelerator::Hvf => {
            resources.retain(|resource| !matches!(resource.kind, LaunchResourceKind::Kvm));
            Vec::new()
        }
    };
    let mut argv = Argv(Vec::new(), accel);
    argv.process(spec);
    argv.board(spec.arch, spec.nested);
    argv.cpu(spec, &input.facts.host);
    argv.memory(spec);
    if let Some(uuid) = spec.smbios_uuid() {
        argv.option("-uuid", uuid.to_string());
    }
    argv.fixed(spec.arch);
    if let Some(id) = spec.vmgenid() {
        argv.vmgenid(id);
    }
    argv.monitors(spec.arch);
    argv.flash(firmware(spec.arch));
    argv.ports(spec);
    argv.own_devices(spec);
    argv.disks(spec, &resources);
    argv.nics(spec);

    Ok(LaunchPlan {
        backend: QemuLower::ID.into(),
        platform_rev: PLATFORM_REV,
        abi: abi(spec, accel),
        native: QemuArgv { args: argv.0 },
        resources,
        sidecars,
        net: net(spec),
        limits: VmmLimits {
            memory_max: QemuLower::memory_max(spec.memory, spec.vcpus.into()),
            // Besides the vCPUs, QEMU has up to 64 threads for files, and there are the sidecars.
            tasks_max: u32::from(spec.vcpus) + 256,
            nofile: 4096,
        },
        stop: StopHints {
            quit_grace: Millis(10_000),
        },
        bringup_timeout: Millis(60_000),
    })
}

pub(crate) fn nesting(host: &HostFacts) -> &'static str {
    let [amd, intel] = NESTING;
    match host.cpu.vendor.as_str() {
        "AuthenticAMD" | "HygonGenuine" => amd,
        _ => intel,
    }
}

/// Why this host runs no VM at all, whatever its spec says.
fn blocked(facts: &PlatformFacts<QemuFacts>, accel: Accelerator) -> Vec<Unavailability> {
    let mut blocked = Vec::new();
    if accel == Accelerator::Hvf {
        if !facts.native.hvf {
            blocked.push(Unavailability::VmmLacks("HVF accelerator".into()));
        }
        if facts.host.arch != Arch::Aarch64 {
            blocked.push(Unavailability::WrongHost(
                "HVF requires Apple Silicon".into(),
            ));
        }
    } else {
        if !facts.native.kvm_present {
            blocked.push(Unavailability::VmmLacks("KVM accelerator".into()));
        }
        if !facts.host.kvm {
            blocked.push(Unavailability::MissingDevice("/dev/kvm".into()));
        }
    }
    let wanted = machine(facts.host.arch);
    let machines = &facts.native.machines;
    if !machines.iter().any(|known| known.name.as_str() == wanted) {
        blocked.push(Unavailability::VmmLacks(format!(
            "machine {wanted} (this is QEMU {})",
            facts.vmm_version
        )));
    }
    blocked
}

/// What would end up in an argument with another meaning, or not reach the guest as it is.
fn check_spec(spec: &ResolvedVmSpec, rejections: &mut Rejections) {
    let mut wrong = |path: String, hint: &str| {
        rejections.push(path, Need::ConsistentSpec, hint);
    };
    let plain = |text: &str| {
        let allowed = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
        !text.is_empty() && text.bytes().all(allowed)
    };
    let identity = &spec.identity;
    for (slot, serial) in &identity.disk_serials {
        if serial.len() > MAX_SERIAL || !plain(serial) {
            wrong(
                format!("identity.disk_serials.{slot}"),
                "a serial number has 1 to 20 letters, digits, dots, dashes or underscores",
            );
        }
        if serial == SEED_SERIAL {
            wrong(
                format!("identity.disk_serials.{slot}"),
                "this serial number belongs to the seed",
            );
        }
    }
    for (slot, port) in &identity.ports {
        // Even the last device leaves a port for the seed.
        if OWN_DEVICES.len() + usize::from(*port) + 1 >= MAX_PORTS {
            wrong(
                format!("identity.ports.{slot}"),
                "the machine does not have so many ports",
            );
        }
    }
    let mut ports: Vec<_> = identity.ports.values().collect();
    ports.sort_unstable();
    if ports.windows(2).any(|pair| pair[0] == pair[1]) {
        wrong("identity.ports".into(), "two devices share a port");
    }
}

/// The root ports up to the last one in use. Firmware numbers the buses in the order of the ports, so
/// a hole keeps its port, or every device behind it would move.
fn port_count(spec: &ResolvedVmSpec) -> usize {
    seed_port(spec) + usize::from(spec.seed.is_some())
}

/// Behind everything else. Guests name disks in the order of their ports, so in front of them it
/// would be the first disk, and every other name would depend on whether there is a seed. It may
/// move, because guests look for its label or its serial number.
fn seed_port(spec: &ResolvedVmSpec) -> usize {
    let last = spec.identity.ports.values().max();
    OWN_DEVICES.len() + last.map_or(0, |port| usize::from(*port) + 1)
}

fn port_of(spec: &ResolvedVmSpec, slot: &DeviceSlot) -> usize {
    let port = spec.identity.ports.get(slot).copied().unwrap_or_default();
    OWN_DEVICES.len() + usize::from(port)
}

fn own_port(device: &str) -> usize {
    let position = OWN_DEVICES.iter().position(|own| *own == device);
    position.unwrap_or_else(|| panic!("{device} has no port"))
}

const fn format_name(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Raw => "raw",
        ImageFormat::Qcow2 => "qcow2",
    }
}

/// Stands in a JSON argument where another part goes. Nothing else that ends up in one has it.
const HOLE: &str = "@";
fn json_with(value: &Value, part: Arg) -> Arg {
    let text = value.to_string();
    let Some((before, after)) = text.split_once(HOLE) else {
        panic!("{text} has no place for {part:?}");
    };
    Arg::Joined(vec![
        Arg::Lit(before.to_owned()),
        part,
        Arg::Lit(after.to_owned()),
    ])
}

struct Argv(Vec<Arg>, Accelerator);

impl Argv {
    fn flag(&mut self, flag: &str) {
        self.0.push(Arg::Lit(flag.to_owned()));
    }

    fn option(&mut self, flag: &str, value: impl Into<String>) {
        self.flag(flag);
        self.0.push(Arg::Lit(value.into()));
    }

    fn joined(&mut self, flag: &str, parts: Vec<Arg>) {
        self.flag(flag);
        self.0.push(Arg::Joined(parts));
    }

    fn json(&mut self, flag: &str, value: &Value) {
        self.option(flag, value.to_string());
    }

    /// What the host sees of QEMU.
    fn process(&mut self, spec: &ResolvedVmSpec) {
        self.option("-name", format!("guest={},debug-threads=on", spec.vm));
        for flag in ["-nodefaults", "-no-user-config", "-S"] {
            self.flag(flag);
        }
        self.option("-display", "none");
        if self.1 == Accelerator::Kvm {
            self.option(
                "-sandbox",
                "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny",
            );
        }
    }
    fn board(&mut self, arch: Arch, nested: bool) {
        match self.1 {
            Accelerator::Hvf => self.option("-accel", "hvf"),
            Accelerator::Kvm => {
                // The VM's account need not be allowed to open the device itself.
                self.descriptor(&slot_name("kvm"));
                self.joined(
                    "-accel",
                    vec![
                        Arg::Lit("kvm,device=/dev/fdset/".into()),
                        Arg::FdSet(slot_name("kvm")),
                    ],
                );
            }
        }
        self.option(
            "-machine",
            format!(
                "{},memory-backend=ram,pflash0=firmware,pflash1=nvram,{}",
                machine(arch),
                machine_options(arch, self.1, nested).join(",")
            ),
        );
    }

    fn cpu(&mut self, spec: &ResolvedVmSpec, host: &HostFacts) {
        let vcpus = spec.vcpus;
        let mut cpu = vec![spec.cpu_model.to_string()];
        if spec.nested && spec.arch == Arch::X86_64 {
            cpu.push(nesting(host).to_owned());
        } else if host.arch == Arch::X86_64 {
            cpu.extend(NO_NESTING.map(str::to_owned));
        }
        if (spec.nested && spec.arch == Arch::X86_64) || spec.cpu_model != CpuModel::Host {
            cpu.push(ENFORCE.to_owned());
        }
        self.option("-cpu", cpu.join(","));
        self.option(
            "-smp",
            format!("cpus={vcpus},sockets=1,cores={vcpus},threads=1"),
        );
    }

    fn memory(&mut self, spec: &ResolvedVmSpec) {
        self.option("-m", format!("size={}M", spec.memory.0));
        // The vhost-user backends map the guest's memory.
        self.json(
            "-object",
            &json!({
                "qom-type": self.1.memory_object(),
                "id": "ram",
                "size": spec.memory.0 << 20,
                "share": self.1 == Accelerator::Kvm,
            }),
        );
    }

    fn fixed(&mut self, arch: Arch) {
        for &(flag, value) in fixed(arch, self.1) {
            self.option(flag, value);
        }
    }

    fn vmgenid(&mut self, id: Uuid) {
        self.json(
            "-device",
            &json!({
                "driver": "vmgenid",
                "id": "vmgenid",
                "guid": id.to_string(),
            }),
        );
    }

    fn listener(&mut self, id: &str) {
        let parts = vec![
            Arg::Lit(format!("socket,id={id},server=on,wait=off,fd=")),
            Arg::Fd(slot_name(id)),
        ];
        self.joined("-chardev", parts);
    }

    fn monitors(&mut self, arch: Arch) {
        for monitor in ["qmp", "events"] {
            self.listener(monitor);
            self.json(
                "-object",
                &json!({
                    "qom-type": "monitor-qmp",
                    "id": format!("monitor-{monitor}"),
                    "chardev": monitor,
                }),
            );
        }
        self.listener("serial");
        if arch == Arch::X86_64 {
            self.json(
                "-device",
                &json!({ "driver": "isa-serial", "id": "com1", "chardev": "serial" }),
            );
        }
    }

    fn descriptor(&mut self, slot: &SlotName) {
        let set = vec![
            Arg::Lit("fd=".into()),
            Arg::Fd(slot.clone()),
            Arg::Lit(",set=".into()),
            Arg::FdSet(slot.clone()),
        ];
        self.joined("-add-fd", set);
    }

    fn block(&mut self, slot: &SlotName, format: ImageFormat, read_only: bool, more: &Value) {
        self.descriptor(slot);
        let mut node = json!({
            "node-name": slot.as_str(),
            "driver": format_name(format),
            "read-only": read_only,
            "discard": "unmap",
            "file": {
                "driver": "file",
                "filename": format!("/dev/fdset/{HOLE}"),
                "read-only": read_only,
                "discard": "unmap",
            },
        });
        if let (Value::Object(node), Value::Object(more)) = (&mut node, more) {
            node.extend(more.clone());
        }
        self.flag("-blockdev");
        self.0.push(json_with(&node, Arg::FdSet(slot.clone())));
    }

    fn flash(&mut self, firmware: FirmwareAbi) {
        let raw = ImageFormat::Raw;
        let size = |size: u64| json!({ "size": size });
        self.block(&slot_name("firmware"), raw, true, &size(firmware.code_size));
        self.block(&slot_name("nvram"), raw, false, &size(firmware.vars_size));
    }

    fn ports(&mut self, spec: &ResolvedVmSpec) {
        for port in 0..port_count(spec) {
            let PciAddr {
                device, function, ..
            } = port_addr(port);
            self.json(
                "-device",
                &json!({
                    "driver": "pcie-root-port",
                    "id": format!("port-{port}"),
                    "bus": "pcie.0",
                    "addr": format!("{device:#x}.{function}"),
                    "multifunction": function == 0,
                    "chassis": port + 1,
                    // The devices are all modern, and the machine has too few I/O ports for each
                    // bus to get some.
                    "io-reserve": 0,
                }),
            );
        }
    }

    fn device(&mut self, port: usize, mut device: Value) {
        device["bus"] = json!(format!("port-{port}"));
        device["addr"] = json!("0x0");
        self.json("-device", &device);
    }

    fn own_devices(&mut self, spec: &ResolvedVmSpec) {
        let port = own_port("channel");
        if self.1 == Accelerator::Hvf {
            self.device(
                port,
                json!({ "driver": "virtio-serial-pci", "id": "console" }),
            );
            self.json(
                "-device",
                &json!({
                    "driver": "virtconsole", "id": "com1", "bus": "console.0", "chardev": "serial"
                }),
            );
        } else {
            let vhost = vec![
                Arg::Lit("socket,id=vsock,path=".into()),
                Arg::RuntimePath(SocketFile::Vhost),
            ];
            self.joined("-chardev", vhost);
            let vsock =
                json!({ "driver": "vhost-user-vsock-pci", "id": "vsock", "chardev": "vsock" });
            self.device(port, vsock);
        }

        self.json(
            "-object",
            &json!({ "qom-type": "rng-builtin", "id": "entropy" }),
        );
        let rng = json!({ "driver": "virtio-rng-pci", "id": "rng", "rng": "entropy" });
        self.device(own_port("rng"), rng);

        let pvpanic = json!({ "driver": "pvpanic-pci", "id": "pvpanic" });
        self.device(own_port("pvpanic"), pvpanic);

        if spec.seed.is_some() {
            self.block(&slot_name("seed"), ImageFormat::Raw, true, &json!({}));
            let seed = json!({
                "driver": "virtio-blk-pci",
                "id": "seed",
                "drive": "seed",
                "serial": SEED_SERIAL,
            });
            self.device(seed_port(spec), seed);
        }
    }

    fn disks(&mut self, spec: &ResolvedVmSpec, resources: &[LaunchResource]) {
        for LaunchResource { slot, kind } in resources {
            if let LaunchResourceKind::Image { format, .. } = kind {
                // A header that names another file must not make QEMU look for it.
                let more = match format {
                    ImageFormat::Qcow2 => json!({ "backing": null }),
                    ImageFormat::Raw => json!({}),
                };
                self.block(slot, *format, true, &more);
            }
        }
        let boots = spec.boot_sequence();
        for (index, disk) in spec.disks.iter().enumerate() {
            let slot = slot_name(&format!("disk-{index}"));
            let more = match disk.base {
                Some((digest, _)) => json!({ "backing": base_slot(resources, &digest) }),
                None => json!({}),
            };
            self.block(&slot, disk.format, disk.read_only, &more);
            let device = json!({
                "driver": "virtio-blk-pci",
                "id": disk.slot,
                "drive": slot.as_str(),
                "serial": spec.identity.disk_serials.get(&disk.slot),
                "bootindex": boots.iter().position(|other| other.slot == disk.slot),
                // A full pool pauses the guest, which would lose data if it got an error.
                "werror": "stop",
                "rerror": "stop",
            });
            self.device(port_of(spec, &disk.slot), device);
        }
    }

    fn nics(&mut self, spec: &ResolvedVmSpec) {
        for (index, nic) in spec.nics.iter().enumerate() {
            let netdev = json!({
                "type": "stream",
                "id": format!("net-{index}"),
                "server": false,
                "addr": { "type": "unix", "path": HOLE },
                // passt may be restarted while the guest runs.
                "reconnect-ms": 1000,
            });
            self.flag("-netdev");
            self.0
                .push(json_with(&netdev, Arg::RuntimePath(SocketFile::Net)));
            let device = json!({
                "driver": "virtio-net-pci",
                "id": nic.slot,
                "netdev": format!("net-{index}"),
                "mac": spec.identity.macs.get(&nic.slot),
                "romfile": "",
            });
            self.device(port_of(spec, &nic.slot), device);
        }
    }
}

fn base_slot(resources: &[LaunchResource], wanted: &Sha256) -> Option<String> {
    resources.iter().find_map(|resource| match &resource.kind {
        LaunchResourceKind::Image { digest, .. } if digest == wanted => {
            Some(resource.slot.to_string())
        }
        _ => None,
    })
}

fn vsock_sidecar() -> LaunchProcess {
    LaunchProcess {
        role: ProcessRole::Sidecar(SidecarRole::Vsock),
        program: BundleProgram::VhostDeviceVsock,
        argv: vec![
            Arg::Lit("--vm".into()),
            Arg::Joined(vec![
                Arg::Lit(format!("guest-cid={GUEST_CID},socket=")),
                Arg::RuntimePath(SocketFile::Vhost),
                Arg::Lit(",uds-path=".into()),
                Arg::RuntimePath(SocketFile::VsockBase),
            ]),
        ],
    }
}

fn net(spec: &ResolvedVmSpec) -> Option<NetProcess> {
    let nic = spec.nics.first()?;
    let forwards = nic.forwards.iter().map(|forward| HostForward {
        protocol: forward.protocol,
        host: forward.host,
        guest_port: forward.guest_port,
    });
    Some(NetProcess {
        mac: *spec.identity.macs.get(&nic.slot)?,
        reach: nic.reach,
        forwards: forwards.collect(),
    })
}

fn port_addr(port: usize) -> PciAddr {
    PciAddr {
        bus: 0,
        device: narrow(FIRST_PORT_DEVICE + port / FUNCTIONS),
        function: narrow(port % FUNCTIONS),
    }
}

fn narrow(number: usize) -> u8 {
    number
        .try_into()
        .unwrap_or_else(|_| panic!("{number} is more than MAX_PORTS allows"))
}

fn abi(spec: &ResolvedVmSpec, accel: Accelerator) -> GuestAbi {
    let behind = |port: usize, model: &str, slot: DeviceSlot| PciDevice {
        addr: PciAddr {
            bus: narrow(port + 1),
            device: 0,
            function: 0,
        },
        model: model.to_owned(),
        slot,
    };
    let own = |name: &str, model: &str| behind(own_port(name), model, device_slot(name));
    let seed = || behind(seed_port(spec), "virtio-blk-pci", device_slot("seed"));
    let ports = (0..port_count(spec)).map(|port| PciDevice {
        addr: port_addr(port),
        model: "pcie-root-port".into(),
        slot: device_slot(&format!("port-{port}")),
    });
    let mut pci: Vec<_> = ports.collect();
    pci.extend([
        match accel {
            Accelerator::Kvm => behind(
                own_port("channel"),
                "vhost-user-vsock-pci",
                device_slot("vsock"),
            ),
            Accelerator::Hvf => behind(
                own_port("channel"),
                "virtio-serial-pci",
                device_slot("console"),
            ),
        },
        own("rng", "virtio-rng-pci"),
        own("pvpanic", "pvpanic-pci"),
    ]);
    pci.extend(spec.seed.map(|_| seed()));
    let disks = spec.disks.iter().map(|disk| (&disk.slot, "virtio-blk-pci"));
    let nics = spec.nics.iter().map(|nic| (&nic.slot, "virtio-net-pci"));
    pci.extend(
        disks
            .chain(nics)
            .map(|(slot, model)| behind(port_of(spec, slot), model, slot.clone())),
    );
    let identity = &spec.identity;
    let mut disk_serials = identity.disk_serials.clone();
    disk_serials.extend((spec.seed).map(|_| (device_slot("seed"), SEED_SERIAL.into())));
    GuestAbi {
        machine: machine(spec.arch)
            .parse::<MachineType>()
            .expect("valid machine type"),
        cpu_model: spec.cpu_model.to_string(),
        nested: spec.nested,
        vcpus: spec.vcpus,
        memory: spec.memory,
        firmware: firmware(spec.arch),
        pci,
        macs: identity.macs.clone(),
        disk_serials,
        smbios_uuid: spec.smbios_uuid(),
        vmgenid: spec.vmgenid(),
    }
}

fn device_slot(name: &str) -> DeviceSlot {
    name.parse()
        .unwrap_or_else(|_| panic!("{name} is not a device slot"))
}
