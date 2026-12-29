//! What a case needs from a backend: a VM of a certain shape, on a VMM that it can start again.

use std::{
    collections::BTreeMap,
    io::{Read, Write},
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};

use anyhow::{Context, anyhow, bail, ensure};
use roost_caps::{Cap, CapReport, CapSet, Offer, PlatformFacts, Rejections};
use roost_lower::{Lower, props};
use roost_spec::{
    CpuModel, FirmwareKind, GuestAbi, GuestIdentity, ResolvedDisk, ResolvedForward, ResolvedNic,
    ResolvedVmSpec,
};
use roost_translate::{
    CodecIn, EndpointIn, FdToken, Translate,
    campaign::{Act, Campaign, Simulation},
};
use roost_types::{
    Arch, DeviceSlot, Generation, GiB, ImageFormat, Mac, MiB, Millis, Name, PciAddr, Reach, Sha256,
    UnixMillis, VmId, VolumeId,
};
use roost_vmm_proto::{
    Ack, BackendError, RunClass, RunState, StopCause, StreamId, StreamKind, VmmCommand, VmmEvent,
    model::{FaultClass, GuestAction},
};
use uuid::Uuid;

use crate::guest;

/// Firmware needs a few seconds on an idle machine, and this one may be very busy.
pub const BOOT_TIME: Duration = Duration::from_secs(180);
/// The guest is written in instructions of this architecture and expects the machine that goes with it.
pub const GUEST_ARCH: Arch = Arch::X86_64;
/// For whatever takes the VMM milliseconds.
pub const SOON: Millis = Millis(60_000);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disk {
    /// An overlay on an image that boots the guest.
    Guest(ImageFormat),
    /// An overlay on an image that boots something else.
    Stranger,
    Blank,
    ReadOnly,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shape {
    pub disks: Vec<Disk>,
    pub nic: Option<Reach>,
    pub forwards: Vec<ResolvedForward>,
    /// Whether the guest gets a disk with what cloud-init should do.
    pub seed: bool,
    /// Whether the guest may run VMs of its own.
    pub nested: bool,
    pub cpu_model: CpuModel,
    /// The place in `disks` of the one that is called `root`.
    pub root: Option<usize>,
    /// The place in `disks` of the one that the VM is told to boot from.
    pub boots: Option<usize>,
    /// The place in `disks` of the one that the VM got after another one was taken away.
    pub came_last: Option<usize>,
}

/// What a guest found out about the virtualization of its CPU: that of AMD, and that of Intel.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Nesting {
    pub shown: [bool; 2],
    pub works: [bool; 2],
}

impl Shape {
    pub fn new(disks: &[Disk]) -> Self {
        Self {
            disks: disks.to_vec(),
            nic: None,
            forwards: Vec::new(),
            seed: false,
            nested: false,
            cpu_model: CpuModel::Host,
            root: None,
            boots: None,
            came_last: None,
        }
    }

    pub fn small() -> Self {
        Self::new(&[Disk::Guest(ImageFormat::Qcow2)])
    }

    pub fn nested(_: &Offer) -> Self {
        Self {
            nested: true,
            ..Self::small()
        }
    }

    /// With a CPU of a model that the backend offers here, if it knows one of these. All of them have
    /// what a VM needs to run others, or can have it.
    pub fn named_cpu(offer: &Offer) -> Self {
        let mut known = ["EPYC-v4", "EPYC-v1", "Skylake-Server-v4", "Haswell-v4"].into_iter();
        let first = known.clone().next();
        let offered = known.find(|model| offer.cpu_models.contains(*model));
        let model = offered.or(first).and_then(|model| model.parse().ok());
        Self {
            cpu_model: model.unwrap_or_else(|| unreachable!()),
            ..Self::small()
        }
    }

    pub fn reaching(self, reach: Reach) -> Self {
        Self {
            nic: Some(reach),
            ..self
        }
    }

    /// Two disks and a network interface, or as much of it as the backend offers.
    pub fn of_each(offer: &Offer) -> Self {
        Self::new(&[Disk::Guest(ImageFormat::Qcow2), Disk::Blank]).within(offer)
    }

    /// As many devices as the backend says that a VM can have.
    pub fn largest(offer: &Offer) -> Self {
        let mut disks = vec![Disk::Blank; offer.limits.max_disks.max(1).into()];
        disks[0] = Disk::Guest(ImageFormat::Qcow2);
        Self::new(&disks).within(offer)
    }

    pub fn with_and_without_writing(offer: &Offer) -> Self {
        let disks = [Disk::Guest(ImageFormat::Raw), Disk::ReadOnly, Disk::Blank];
        let shape = Self::new(&disks).within(offer);
        Self {
            nic: None,
            seed: true,
            ..shape
        }
    }

    /// Another system is on a disk that comes before the guest's in every other respect.
    pub fn stranger_first(_: &Offer) -> Self {
        Self {
            root: Some(1),
            ..Self::new(&[Disk::Stranger, Disk::Guest(ImageFormat::Qcow2)])
        }
    }

    /// Only the boot order says that the VM boots the guest.
    pub fn stranger_called_root(_: &Offer) -> Self {
        Self {
            root: Some(0),
            boots: Some(1),
            ..Self::new(&[Disk::Stranger, Disk::Guest(ImageFormat::Qcow2)])
        }
    }

    /// Only the order in which the VM got its disks says which one has its system.
    pub fn stranger_came_last(_: &Offer) -> Self {
        Self {
            came_last: Some(0),
            ..Self::new(&[Disk::Stranger, Disk::Guest(ImageFormat::Qcow2)])
        }
    }

    fn within(mut self, offer: &Offer) -> Self {
        self.disks.truncate(offer.limits.max_disks.into());
        let nic = offer.limits.max_nics > 0 && offer.has(Cap::StableMac).is_ok();
        self.nic = nic.then(|| props::reach(offer));
        self
    }

    /// Why the backend cannot make such a VM here.
    pub fn refused(&self, offer: &Offer) -> Rejections {
        let vm = VmId::new(UnixMillis(1), [1; 10]);
        let spec = self.resolve(vm, Sha256::of(b""), offer);
        offer.refuse(&spec.needs())
    }

    /// Every number in it depends on `vm` only. It has all that a new VM gets for this offer.
    pub fn resolve(&self, vm: VmId, image: Sha256, offer: &Offer) -> ResolvedVmSpec {
        let random = |what: &str| *Sha256::of(format!("{vm} {what}").as_bytes()).as_bytes();
        let volume = |what: &str| {
            let bytes = random(what);
            VolumeId::new(UnixMillis(1), std::array::from_fn(|index| bytes[index]))
        };
        let uuid = |what: &str| {
            let bytes = random(what);
            Uuid::from_bytes(std::array::from_fn(|index| bytes[index]))
        };
        let disks = self.disks.iter().enumerate().map(|(index, disk)| {
            let name: Name = if self.root == Some(index) {
                Name::root_disk()
            } else {
                (format!("d{index}").parse()).unwrap_or_else(|_| unreachable!())
            };
            let base = match disk {
                Disk::Guest(format) => Some((image, *format)),
                Disk::Stranger => Some((Sha256::of(&guest::stranger()), ImageFormat::Raw)),
                Disk::Blank | Disk::ReadOnly => None,
            };
            ResolvedDisk {
                slot: DeviceSlot::disk(&name),
                volume: volume(name.as_str()),
                format: base.map_or(ImageFormat::Raw, |_| ImageFormat::Qcow2),
                base,
                size: GiB(1),
                read_only: *disk == Disk::ReadOnly,
                boot_order: (self.boots == Some(index)).then_some(1),
            }
        });
        let disks: Vec<_> = disks.collect();
        let nic = self.nic.map(|_| DeviceSlot::nic(&Name::default_project()));
        let mut slots: Vec<_> = disks.iter().map(|disk| disk.slot.clone()).collect();
        // As for every new VM.
        slots.sort_by_key(|slot| !slot.is_root());
        slots.extend(nic.clone());
        // The one that is gone was at the first port.
        let first_port = u8::from(self.came_last.is_some());
        if let Some(last) = self.came_last {
            let slot = slots.remove(last);
            slots.push(slot);
        }
        let serial = |slot: &DeviceSlot| uuid(slot.as_str()).simple().to_string()[..16].to_owned();
        let identity = GuestIdentity {
            smbios_uuid: uuid("smbios"),
            vmgenid: uuid("vmgenid"),
            macs: nic
                .iter()
                .map(|slot| {
                    let bytes = random("mac");
                    let mac = std::array::from_fn(|index| bytes[index]);
                    (slot.clone(), Mac::local_from(mac))
                })
                .collect(),
            disk_serials: disks
                .iter()
                .map(|disk| (disk.slot.clone(), serial(&disk.slot)))
                .collect(),
            ports: slots.into_iter().zip(first_port..).collect(),
        };
        let mut spec = ResolvedVmSpec {
            vm,
            name: Name::default_project(),
            generation: Generation(1),
            arch: offer.arch,
            vcpus: 2,
            cpu_model: self.cpu_model.clone(),
            nested: self.nested || offer.has(Cap::NestedOff).is_err(),
            memory: MiB(256),
            firmware: FirmwareKind::Uefi,
            nvram: volume("nvram"),
            seed: self.seed.then(|| volume("seed")),
            disks,
            nics: nic
                .into_iter()
                .zip(self.nic)
                .map(|(slot, reach)| ResolvedNic {
                    slot,
                    reach,
                    forwards: self.forwards.clone(),
                })
                .collect(),
            has: CapSet::new(),
            identity,
        };
        spec.has = offer.grant(&spec.needs());
        spec
    }
}

/// What the VMM says that the guest has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hardware {
    pub machine: String,
    pub macs: BTreeMap<DeviceSlot, Mac>,
    pub disk_serials: BTreeMap<DeviceSlot, String>,
    pub smbios_uuid: Option<Uuid>,
    pub vmgenid: Option<Uuid>,
    /// Where the guest finds the devices behind root ports.
    pub pci: BTreeMap<DeviceSlot, PciAddr>,
}

impl Hardware {
    pub fn of(abi: &GuestAbi) -> Self {
        let behind_ports = abi.pci.iter().filter(|device| device.addr.bus != 0);
        Self {
            machine: abi.machine.to_string(),
            macs: abi.macs.clone(),
            disk_serials: abi.disk_serials.clone(),
            smbios_uuid: abi.smbios_uuid,
            vmgenid: abi.vmgenid,
            pci: behind_ports
                .map(|device| (device.slot.clone(), device.addr))
                .collect(),
        }
    }
}

/// A VMM of one backend, real or not, with everything that a shell would do around the endpoint.
pub trait World<T: Translate>: Simulation<T> {
    /// The other end of a stream that the endpoint opened.
    fn stream(&mut self, fd: FdToken) -> Option<&mut UnixStream>;
    /// The process that held the streams is gone.
    fn close_streams(&mut self);
    /// Something that no VMM would say, on the control connection.
    fn garble(&mut self, now: Millis);
    fn hardware(&mut self) -> anyhow::Result<Hardware>;
    /// What the VMM and its launcher printed.
    fn output(&self) -> String;
}

pub type LowerOf<B> = <<B as Bench>::T as Translate>::L;
pub type FactsOf<B> = <LowerOf<B> as Lower>::Facts;

pub fn report<B: Bench>() -> anyhow::Result<CapReport> {
    Ok(LowerOf::<B>::declared(&B::facts()?))
}

pub fn offer<B: Bench>() -> anyhow::Result<Offer> {
    let facts = B::facts()?;
    let offer = LowerOf::<B>::offer(&facts);
    ensure!(
        offer.arch == B::ARCH,
        "{} cannot run on {}",
        B::id(),
        offer.arch
    );
    Ok(offer)
}

pub trait Bench: Sized + 'static {
    type T: Translate;
    type W: World<Self::T>;

    const ARCH: Arch;
    const HOST_OS: &'static str;

    fn id() -> String {
        roost_conformance::target_id(
            LowerOf::<Self>::ID,
            LowerOf::<Self>::ACCELERATOR,
            Self::ARCH,
        )
    }

    /// Capabilities that no case here can show with this backend, and what does show them.
    const SHOWN_ELSEWHERE: &'static [(Cap, &'static str)] = &[];

    /// What the backend knows about this host.
    fn facts() -> anyhow::Result<PlatformFacts<FactsOf<Self>>>;
    fn new(shape: &Shape) -> anyhow::Result<Self>;
    fn abi(&self) -> &GuestAbi;
    fn start(&mut self) -> anyhow::Result<Campaign<Self::T, Self::W>>;
}

pub struct Vm<B: Bench> {
    pub campaign: Campaign<B::T, B::W>,
    serial: Option<FdToken>,
}

impl<B: Bench> Vm<B> {
    pub fn launch(bench: &mut B) -> anyhow::Result<Self> {
        Self::attach(bench.start()?)
    }

    pub fn attach(campaign: Campaign<B::T, B::W>) -> anyhow::Result<Self> {
        let mut vm = Self {
            campaign,
            serial: None,
        };
        vm.act(&Act::Reconnect)?;
        vm.until("the state of the VMM", |events| {
            events
                .iter()
                .any(|event| matches!(event, VmmEvent::Observed(_)))
        })?;
        Ok(vm)
    }

    pub fn boot(bench: &mut B) -> anyhow::Result<Self> {
        let mut vm = Self::launch(bench)?;
        vm.expect(VmmCommand::Bringup, &Ack::BroughtUp)?;
        Ok(vm)
    }

    pub fn explain(&mut self, problem: &str) -> anyhow::Error {
        let output = self.campaign.vmm().output();
        anyhow!("{problem}\n{}\n{output}", self.campaign.story())
    }

    /// The end of every case: nothing is missing, and nothing was wrong on the way.
    pub fn finish(mut self) -> anyhow::Result<()> {
        let result = self.campaign.settle(SOON);
        result.map_err(|problem| self.explain(&problem))
    }

    /// Tells the endpoint something that only the proxy would see.
    pub fn step(&mut self, input: EndpointIn<'_, CodecIn<B::T>>) -> anyhow::Result<()> {
        let result = self.campaign.step(input);
        result.map_err(|problem| self.explain(&problem))
    }

    pub fn act(&mut self, act: &Act) -> anyhow::Result<()> {
        let result = self.campaign.act(act);
        result.map_err(|problem| self.explain(&problem))
    }

    pub fn guest(&mut self, action: GuestAction) -> anyhow::Result<()> {
        self.act(&Act::Guest(action))
    }

    pub fn wait(&mut self, time: Millis) -> anyhow::Result<()> {
        self.act(&Act::Wait(time))
    }

    pub fn events(&self) -> impl Iterator<Item = &VmmEvent> {
        self.campaign.log().iter().map(|(_, _, event)| event)
    }

    pub fn until(&mut self, what: &str, done: impl Fn(&[&VmmEvent]) -> bool) -> anyhow::Result<()> {
        let result = self.campaign.until(what, SOON, |campaign| {
            let events: Vec<_> = campaign.log().iter().map(|(_, _, event)| event).collect();
            done(&events)
        });
        result.map_err(|problem| self.explain(&problem))
    }

    pub fn request(&mut self, command: VmmCommand) -> anyhow::Result<Result<Ack, BackendError>> {
        let result = self.campaign.request(command);
        result.map_err(|problem| self.explain(&problem))
    }

    pub fn expect(&mut self, command: VmmCommand, expected: &Ack) -> anyhow::Result<()> {
        let what = format!("{command:?}");
        match self.request(command)? {
            Ok(ack) if ack == *expected => Ok(()),
            other => Err(self.explain(&format!("{what} was answered with {other:?}"))),
        }
    }

    pub fn state(&self) -> RunState {
        let observed = self.campaign.endpoint().observed();
        observed.map_or(RunState::Unknown, |observed| observed.run.clone())
    }

    pub fn expect_state(&mut self, class: RunClass) -> anyhow::Result<()> {
        let state = self.state();
        if state.class() == class {
            return Ok(());
        }
        Err(self.explain(&format!("{state:?} is not {class:?}")))
    }

    pub fn exit(&mut self) -> anyhow::Result<StopCause> {
        self.until("the end of the VMM", |events| {
            matches!(events.last(), Some(VmmEvent::Exited { .. }))
        })?;
        match self.events().last() {
            Some(VmmEvent::Exited { cause }) => Ok(cause.clone()),
            _ => bail!("the last event changed"),
        }
    }

    fn serial(&mut self) -> anyhow::Result<&mut UnixStream> {
        if self.serial.is_none() {
            let open = VmmCommand::OpenStream {
                stream: StreamId(0),
                kind: StreamKind::Serial { port: 0, replay: 0 },
            };
            if let Err(error) = self.request(open)? {
                return Err(self.explain(&format!("no serial console: {error}")));
            }
            self.serial = self.campaign.received();
        }
        let fd = self
            .serial
            .context("the stream came without a descriptor")?;
        let stream = self.campaign.vmm().stream(fd);
        stream.context("the stream is closed")
    }

    /// What the VMM has, by its own account.
    pub fn hardware(&mut self) -> anyhow::Result<Hardware> {
        let hardware = self.campaign.vmm().hardware()?;
        // Looking may have cost the endpoint its connection, and it should know before the next command.
        self.step(EndpointIn::Tick)?;
        Ok(hardware)
    }

    /// The controller dies, and everything that it had open closes.
    pub fn kill_controller(&mut self) -> anyhow::Result<()> {
        self.act(&Act::Fault(FaultClass::KillController))?;
        self.campaign.vmm().close_streams();
        self.serial = None;
        Ok(())
    }

    pub fn write(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        Ok(self.serial()?.write_all(bytes)?)
    }

    /// Everything on the console until `wanted` comes, or an error after `time`.
    pub fn read_until(&mut self, wanted: &str, time: Duration) -> anyhow::Result<String> {
        let text = self.read_for(wanted, time)?;
        if text.contains(wanted) {
            return Ok(text);
        }
        Err(self.explain(&format!("no {wanted:?} in {text:?}")))
    }

    pub fn heard(&mut self, wanted: &str, time: Duration) -> anyhow::Result<bool> {
        Ok(self.read_for(wanted, time)?.contains(wanted))
    }

    fn read_for(&mut self, wanted: &str, time: Duration) -> anyhow::Result<String> {
        let start = Instant::now();
        let mut text = String::new();
        while start.elapsed() < time {
            let mut buffer = [0; 4096];
            let stream = self.serial()?;
            stream.set_read_timeout(Some(Duration::from_millis(10)))?;
            match stream.read(&mut buffer) {
                Ok(0) => bail!("the console closed after {text:?}"),
                Ok(count) => text += &String::from_utf8_lossy(&buffer[..count]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
            if text.contains(wanted) {
                return Ok(text);
            }
            // The endpoint must not think that the VMM went silent.
            self.wait(Millis(1))?;
        }
        Ok(text)
    }

    /// Asks the guest until it answers, and returns how often it has booted with this NVRAM.
    pub fn boots(&mut self) -> anyhow::Result<u8> {
        let start = Instant::now();
        while start.elapsed() < BOOT_TIME {
            self.write(&[guest::HELLO])?;
            if let Some(count) = self.greeting(Duration::from_secs(2))? {
                return Ok(count);
            }
        }
        Err(self.explain("the guest does not answer"))
    }

    /// Lets the guest write to every disk that it finds. Returns how many took it and how many did not.
    pub fn write_everywhere(&mut self) -> anyhow::Result<(usize, usize)> {
        let disks = self.answer(guest::WRITE_EVERYWHERE)?;
        let count = |result| disks.chars().filter(|written| *written == result).count();
        Ok((count(guest::YES), count(guest::NO)))
    }

    /// How large the disks are that the guest finds, in no particular order.
    pub fn disk_sizes(&mut self) -> anyhow::Result<Vec<GiB>> {
        let disks = self.answer(guest::WRITE_EVERYWHERE)?;
        let digits = disks.chars().filter_map(|letter| letter.to_digit(10));
        Ok(digits.map(|digit| GiB(digit.into())).collect())
    }

    /// Lets the guest try to switch on what its CPU may have for running VMs.
    pub fn nesting(&mut self) -> anyhow::Result<Nesting> {
        let answer = self.answer(guest::VIRTUALIZATION)?;
        let answers = answer.chars().map(|answer| answer == guest::YES);
        match answers.collect::<Vec<_>>()[..] {
            [amd, intel, amd_works, intel_works] => Ok(Nesting {
                shown: [amd, intel],
                works: [amd_works, intel_works],
            }),
            _ => Err(self.explain(&format!("{answer:?} is no answer about virtualization"))),
        }
    }

    /// For letters that the guest answers with themselves and the rest of a line. Returns the rest.
    fn answer(&mut self, letter: u8) -> anyhow::Result<String> {
        self.write(&[letter])?;
        let start = char::from(letter);
        let mut text = self.read_until(&start.to_string(), BOOT_TIME)?;
        while !text.ends_with('\n') {
            text += &self.read_until("\n", BOOT_TIME)?;
        }
        let answer = text.rsplit(start).next().unwrap_or_default();
        Ok(answer.trim_end().to_owned())
    }

    fn greeting(&mut self, time: Duration) -> anyhow::Result<Option<u8>> {
        let mut text = self.read_for(guest::GREETING, time)?;
        if !text.contains(guest::GREETING) {
            return Ok(None);
        }
        while !text.ends_with('\n') {
            text += &self.read_until("\n", time)?;
        }
        let count = text.rsplit(guest::GREETING).next();
        Ok(count.and_then(|count| count.trim().parse().ok()))
    }
}
