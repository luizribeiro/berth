//! Reads QEMU's arguments the way QEMU does. An argument, object or device that this backend does not
//! write itself is an error, so a new kind cannot slip by without a decision about what the guest sees
//! of it. Properties of devices that are not part of the ABI are left to the golden files.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Display,
    str::FromStr,
};

use roost_lower::{Arg, ReadError};
use roost_spec::{FirmwareAbi, GuestAbi, PciDevice};
use roost_types::{Arch, DeviceSlot, Mac, MachineType, MiB, PciAddr};
use serde_json::Value;
use uuid::Uuid;

use crate::lower::{Accelerator, ENFORCE, NESTING, NO_NESTING, Q35, VIRT, fixed, machine_options};

const PORT: &str = "pcie-root-port";
/// On the root bus or without a bus.
const PLATFORM_DEVICES: [&str; 2] = ["isa-serial", "vmgenid"];
const PCI_DEVICES: [&str; 5] = [
    "pvpanic-pci",
    "vhost-user-vsock-pci",
    "virtio-blk-pci",
    "virtio-net-pci",
    "virtio-rng-pci",
];
fn objects(accel: Accelerator) -> [&'static str; 3] {
    [accel.memory_object(), "monitor-qmp", "rng-builtin"]
}
const SWITCHES: [&str; 3] = ["-S", "-no-user-config", "-nodefaults"];
/// Nothing that the guest sees.
const HOST_OPTIONS: [&str; 5] = ["-add-fd", "-chardev", "-display", "-name", "-sandbox"];

/// Every QEMU device and object that a VM can have under KVM.
#[doc(alias = "abi.devices")]
pub fn parts() -> impl Iterator<Item = &'static str> {
    [PORT]
        .into_iter()
        .chain(PLATFORM_DEVICES)
        .chain(PCI_DEVICES)
        .chain(objects(Accelerator::Kvm))
}

fn error(what: impl Into<String>) -> ReadError {
    ReadError(what.into())
}

/// The argument as QEMU gets it, with names in place of descriptors and sockets.
fn text(arg: &Arg) -> String {
    match arg {
        Arg::Lit(text) => text.clone(),
        Arg::Fd(slot) | Arg::FdSet(slot) => slot.to_string(),
        Arg::RuntimePath(socket) => socket.file_name().to_owned(),
        Arg::Joined(parts) => parts.iter().map(text).collect(),
    }
}

fn parse<T: FromStr<Err: Display>>(what: &str, text: &str) -> Result<T, ReadError> {
    text.parse()
        .map_err(|problem| error(format!("{what} {text:?}: {problem}")))
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str, ReadError> {
    value[name]
        .as_str()
        .ok_or_else(|| error(format!("{name} is missing in {value}")))
}

fn known(value: &Value, name: &str, allowed: &[&str]) -> Result<(), ReadError> {
    let kind = field(value, name)?;
    if allowed.contains(&kind) {
        Ok(())
    } else {
        Err(error(format!("unexpected {name} {kind:?}")))
    }
}

#[derive(Default)]
struct Options(Vec<String>);

impl Options {
    fn first(&self) -> &str {
        self.0.first().map_or("", String::as_str)
    }

    fn get(&self, name: &str) -> Result<&str, ReadError> {
        self.0
            .iter()
            .find_map(|part| part.strip_prefix(name)?.strip_prefix('='))
            .ok_or_else(|| error(format!("{name} is missing")))
    }
}

#[derive(Default)]
struct Seen {
    options: BTreeMap<String, Options>,
    /// Only the completed argument list tells us which board they belong to.
    fixed: Vec<(String, String)>,
    objects: Vec<Value>,
    nodes: BTreeMap<String, Value>,
    netdevs: BTreeSet<String>,
    devices: Vec<Value>,
}

impl Seen {
    fn collect(args: &[Arg], accel: Accelerator) -> Result<Self, ReadError> {
        let mut seen = Self::default();
        let mut args = args.iter().map(text);
        while let Some(flag) = args.next() {
            if SWITCHES.contains(&&*flag) {
                continue;
            }
            let value = args
                .next()
                .ok_or_else(|| error(format!("{flag} has no value")))?;
            seen.option(&flag, &value, accel)?;
        }
        Ok(seen)
    }

    fn option(&mut self, flag: &str, value: &str, accel: Accelerator) -> Result<(), ReadError> {
        let json = || {
            serde_json::from_str::<Value>(value)
                .map_err(|problem| error(format!("{flag}: {problem}")))
        };
        match flag {
            "-accel" | "-machine" | "-cpu" | "-smp" | "-m" | "-uuid" => {
                let options = Options(value.split(',').map(str::to_owned).collect());
                if self.options.insert(flag.to_owned(), options).is_some() {
                    return Err(error(format!("{flag} comes twice")));
                }
            }
            "-object" => {
                let object = json()?;
                known(&object, "qom-type", &objects(accel))?;
                self.objects.push(object);
            }
            "-blockdev" => self.node(json()?)?,
            "-netdev" if accel == Accelerator::Kvm => {
                let netdev = json()?;
                known(&netdev, "type", &["stream"])?;
                self.netdevs.insert(field(&netdev, "id")?.to_owned());
            }
            "-device" => self.devices.push(json()?),
            "-rtc" | "-action" | "-global" | "-serial" => {
                self.fixed.push((flag.to_owned(), value.to_owned()));
            }
            _ if HOST_OPTIONS.contains(&flag) => {}
            _ => return Err(error(format!("unexpected argument {flag:?}"))),
        }
        Ok(())
    }

    fn node(&mut self, node: Value) -> Result<(), ReadError> {
        known(&node, "driver", &["raw", "qcow2"])?;
        let file = &node["file"];
        known(file, "driver", &["file"])?;
        if !field(file, "filename")?.starts_with("/dev/fdset/") {
            return Err(error(format!("{node} opens a file by its path")));
        }
        // Without it, QEMU opens whatever the header names.
        if node["driver"] == "qcow2" {
            match node.get("backing") {
                Some(Value::Null) => {}
                Some(Value::String(base)) if self.nodes.contains_key(base) => {}
                _ => return Err(error(format!("{node} does not say what is under it"))),
            }
        }
        self.nodes
            .insert(field(&node, "node-name")?.to_owned(), node);
        Ok(())
    }

    fn get(&self, flag: &str) -> Result<&Options, ReadError> {
        self.options
            .get(flag)
            .ok_or_else(|| error(format!("{flag} is missing")))
    }

    /// What has no place in the ABI must be as this backend writes it.
    fn check_fixed(&self, arch: Arch, accel: Accelerator, nested: bool) -> Result<(), ReadError> {
        let valid = match accel {
            Accelerator::Kvm => self.get("-accel")?.0 == ["kvm", "device=/dev/fdset/kvm"],
            Accelerator::Hvf => arch == Arch::Aarch64 && self.get("-accel")?.0 == ["hvf"],
        };
        if !valid {
            return Err(error("unexpected accelerator"));
        }
        let given = self.fixed.iter();
        if !given
            .map(|(flag, value)| (&**flag, &**value))
            .eq(fixed(arch, accel).iter().copied())
        {
            return Err(error(format!("other fixed arguments: {:?}", self.fixed)));
        }
        let own = ["memory-backend=", "pflash0=", "pflash1="];
        let machine = self.get("-machine")?.0.iter().skip(1);
        let others = machine.filter(|option| !own.iter().any(|own| option.starts_with(own)));
        if !others
            .map(String::as_str)
            .eq(machine_options(arch, accel, nested).iter().copied())
        {
            return Err(error("other options of the machine"));
        }
        Ok(())
    }

    /// Whether the guest may run VMs of its own. Fails if nothing says so, or if the host might not have
    /// what the CPU should have and nobody would hear of it.
    fn nested(&self, arch: Arch) -> Result<bool, ReadError> {
        let cpu = self.get("-cpu")?;
        if arch == Arch::Aarch64 {
            if cpu.0 != ["host"] {
                return Err(error("unexpected ARM CPU or CPU options"));
            }
            return Ok(self
                .get("-machine")?
                .0
                .iter()
                .any(|opt| opt == "virtualization=on"));
        }
        let options: Vec<_> = cpu.0.iter().skip(1).map(String::as_str).collect();
        let (options, enforced) = match options.split_last() {
            Some((&ENFORCE, rest)) => (rest, true),
            _ => (&options[..], false),
        };
        let nested = matches!(options, [option] if NESTING.contains(option));
        let known = nested || options == NO_NESTING;
        if !known || enforced != (nested || cpu.first() != "host") {
            return Err(error("other options of the CPU"));
        }
        Ok(nested)
    }

    fn flash(&self, option: &str) -> Result<u64, ReadError> {
        let node = self.get("-machine")?.get(option)?;
        let size = self.nodes.get(node).and_then(|node| node["size"].as_u64());
        size.ok_or_else(|| error(format!("{option} has no size")))
    }

    fn memory(&self) -> Result<MiB, ReadError> {
        let backend = self.get("-machine")?.get("memory-backend")?;
        let bytes = self
            .objects
            .iter()
            .find(|object| object["id"] == backend)
            .and_then(|object| object["size"].as_u64())
            .ok_or_else(|| error("the memory has no size"))?;
        let memory = MiB(bytes >> 20);
        if bytes % (1 << 20) != 0 || self.get("-m")?.get("size")? != format!("{}M", memory.0) {
            return Err(error("two sizes of the memory"));
        }
        Ok(memory)
    }

    fn vcpus(&self) -> Result<u16, ReadError> {
        let smp = self.get("-smp")?;
        if smp.get("cores")? != smp.get("cpus")?
            || smp.get("sockets")? != "1"
            || smp.get("threads")? != "1"
        {
            return Err(error("the vCPUs are not the cores of one socket"));
        }
        parse("-smp", smp.get("cpus")?)
    }
}

/// `0x2.1`, or without a function.
fn address(device: &Value) -> Result<(u8, u8), ReadError> {
    let text = field(device, "addr")?;
    let (slot, function) = text.split_once('.').unwrap_or((text, "0"));
    let slot = slot.strip_prefix("0x").unwrap_or(slot);
    let slot = u8::from_str_radix(slot, 16).map_err(|_| error(format!("address {text:?}")))?;
    Ok((slot, parse("function", function)?))
}

#[derive(Default)]
struct Devices {
    ports: BTreeMap<String, (u8, u8)>,
    pci: Vec<PciDevice>,
    macs: BTreeMap<DeviceSlot, Mac>,
    serials: BTreeMap<DeviceSlot, String>,
    vmgenid: Option<Uuid>,
}

impl Devices {
    fn read(seen: &Seen, arch: Arch, accel: Accelerator) -> Result<Self, ReadError> {
        let mut found = Self::default();
        let mut console = false;
        for device in &seen.devices {
            if field(device, "driver")? == PORT {
                found.port(device)?;
            }
        }
        for device in &seen.devices {
            match field(device, "driver")? {
                PORT => {}
                "vmgenid" if arch == Arch::X86_64 => {
                    found.vmgenid = Some(parse("vmgenid", field(device, "guid")?)?)
                }
                "isa-serial" if arch == Arch::X86_64 => {}
                "virtconsole" if accel == Accelerator::Hvf && !console => {
                    known(device, "bus", &["console.0"])?;
                    known(device, "chardev", &["serial"])?;
                    console = true;
                }
                "vhost-user-vsock-pci" if accel == Accelerator::Hvf => {
                    return Err(error("unexpected vsock"));
                }
                driver @ "virtio-serial-pci" if accel == Accelerator::Hvf => {
                    known(device, "id", &["console"])?;
                    found.endpoint(seen, driver, device)?;
                }
                driver if PCI_DEVICES.contains(&driver) => found.endpoint(seen, driver, device)?,
                driver => return Err(error(format!("unexpected device {driver:?}"))),
            }
        }
        if accel == Accelerator::Hvf
            && (!console
                || !found
                    .pci
                    .iter()
                    .any(|device| device.model == "virtio-serial-pci"))
        {
            return Err(error("missing virtio console"));
        }
        Ok(found)
    }

    fn port(&mut self, port: &Value) -> Result<(), ReadError> {
        known(port, "bus", &["pcie.0"])?;
        let (device, function) = address(port)?;
        let id = field(port, "id")?;
        self.ports.insert(id.to_owned(), (device, function));
        self.pci.push(PciDevice {
            addr: PciAddr {
                bus: 0,
                device,
                function,
            },
            model: PORT.into(),
            slot: parse("id", id)?,
        });
        Ok(())
    }

    /// Firmware counts the buses in the order of the ports they are behind.
    fn bus(&self, port: &str) -> Result<u8, ReadError> {
        let address = self
            .ports
            .get(port)
            .ok_or_else(|| error(format!("no port is called {port:?}")))?;
        let before = self.ports.values().filter(|other| *other < address).count();
        u8::try_from(before + 1).map_err(|_| error("too many buses"))
    }

    fn endpoint(&mut self, seen: &Seen, driver: &str, device: &Value) -> Result<(), ReadError> {
        let slot: DeviceSlot = parse("id", field(device, "id")?)?;
        let (number, function) = address(device)?;
        self.pci.push(PciDevice {
            addr: PciAddr {
                bus: self.bus(field(device, "bus")?)?,
                device: number,
                function,
            },
            model: driver.to_owned(),
            slot: slot.clone(),
        });
        match driver {
            "virtio-blk-pci" => {
                let drive = field(device, "drive")?;
                if !seen.nodes.contains_key(drive) {
                    return Err(error(format!("{slot} has no drive {drive:?}")));
                }
                if let Some(serial) = device["serial"].as_str() {
                    self.serials.insert(slot, serial.to_owned());
                }
            }
            "virtio-net-pci" => {
                if !seen.netdevs.contains(field(device, "netdev")?) {
                    return Err(error(format!("{slot} has no network")));
                }
                let mac = parse("mac", field(device, "mac")?)?;
                self.macs.insert(slot, mac);
            }
            _ => {}
        }
        Ok(())
    }
}

pub(crate) fn readback(args: &[Arg], accel: Accelerator) -> Result<GuestAbi, ReadError> {
    let seen = Seen::collect(args, accel)?;
    let machine: MachineType = parse("-machine", seen.get("-machine")?.first())?;
    let arch = match machine.as_str() {
        Q35 => Arch::X86_64,
        VIRT => Arch::Aarch64,
        other => return Err(error(format!("unexpected machine {other}"))),
    };
    let nested = seen.nested(arch)?;
    seen.check_fixed(arch, accel, nested)?;
    if arch == Arch::Aarch64 && seen.options.contains_key("-uuid") {
        return Err(error("unexpected ARM UUID"));
    }
    let devices = Devices::read(&seen, arch, accel)?;
    Ok(GuestAbi {
        machine,
        cpu_model: seen.get("-cpu")?.first().to_owned(),
        nested,
        vcpus: seen.vcpus()?,
        memory: seen.memory()?,
        firmware: FirmwareAbi {
            code_size: seen.flash("pflash0")?,
            vars_size: seen.flash("pflash1")?,
        },
        pci: devices.pci,
        macs: devices.macs,
        disk_serials: devices.serials,
        smbios_uuid: (seen.options.get("-uuid"))
            .map(|uuid| parse("-uuid", uuid.first()))
            .transpose()?,
        vmgenid: devices.vmgenid,
    })
}
