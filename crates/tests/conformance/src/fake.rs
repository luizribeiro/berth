//! The fake VMM in memory. Its guest only talks: what it does goes through [`Simulation::guest`].

use std::{
    cell::Cell,
    collections::BTreeMap,
    io::{Read, Write},
    os::unix::net::UnixStream,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use roost_backend_fake::{
    FakeEndpoint, FakeFacts, FakeIn, FakeLower, FakeMachine, FakeOut, FakePlan, FakeReply,
    FakeRequest, FakeRun, FakeTranslate, FakeVmm,
};
use roost_caps::{Cap, PlatformFacts};
use roost_lower::{LaunchPlan, Lower, LowerInput, RuntimeView, props};
use roost_spec::GuestAbi;
use roost_translate::{
    ChannelId, EndpointInfo, FdToken, Happening, StreamRecipe, Vmm,
    campaign::{Campaign, Simulation},
};
use roost_types::{Arch, Epoch, Generation, GiB, Incarnation, Millis, Sha256, UnixMillis, VmId};
use roost_vmm_proto::{
    BackendError, Hosting,
    model::{FaultClass, GuestAction},
};

use crate::{
    bench::{Bench, GUEST_ARCH, Hardware, Shape, World},
    guest,
};

thread_local! {
    static WITHOUT: Cell<Option<Cap>> = const { Cell::new(None) };
}

/// Runs a case on a pretended host that lacks something.
pub fn without<T>(cap: Cap, case: impl FnOnce() -> T) -> T {
    /// The thread runs other cases after one that panicked.
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            WITHOUT.set(None);
        }
    }
    let _restore = Restore;
    WITHOUT.set(Some(cap));
    case()
}

const NO_GUEST: &str = "no guest runs in the fake";

pub struct FakeBench {
    vm: VmId,
    facts: PlatformFacts<FakeFacts>,
    plan: LaunchPlan<FakePlan>,
    boots: Arc<AtomicU8>,
    starts: u64,
}

impl Bench for FakeBench {
    type T = FakeTranslate;
    type W = FakeWorld;

    const ARCH: Arch = GUEST_ARCH;
    const HOST_OS: &'static str = "linux";

    const SHOWN_ELSEWHERE: &'static [(Cap, &'static str)] = &[
        (Cap::VsockChannel, NO_GUEST),
        (Cap::CpuWeight, NO_GUEST),
        (Cap::ReachInternet, NO_GUEST),
        (Cap::ReachLan, NO_GUEST),
        (Cap::PortForward, NO_GUEST),
    ];

    fn facts() -> anyhow::Result<PlatformFacts<FakeFacts>> {
        let facts = FakeFacts {
            without: WITHOUT.get().into_iter().collect(),
        };
        Ok(props::facts::<FakeLower>(Self::ARCH, facts))
    }

    fn new(shape: &Shape) -> anyhow::Result<Self> {
        let vm = VmId::new(UnixMillis(1), [1; 10]);
        let facts = Self::facts()?;
        let offer = FakeLower::offer(&facts);
        let spec = shape.resolve(vm, Sha256::of(b"guest"), &offer);
        let input = LowerInput {
            spec: &spec,
            facts: &facts,
        };
        let plan = FakeLower::lower(&input)
            .map_err(|rejections| anyhow::anyhow!("rejected: {rejections}"))?;
        Ok(Self {
            vm,
            facts,
            plan,
            boots: Arc::default(),
            starts: 0,
        })
    }

    fn abi(&self) -> &GuestAbi {
        &self.plan.abi
    }

    fn start(&mut self) -> anyhow::Result<Campaign<FakeTranslate, FakeWorld>> {
        self.starts += 1;
        if self.facts.native.without.contains(&Cap::PersistentNvram) {
            self.boots.store(0, Ordering::SeqCst);
        }
        let runtime = RuntimeView {
            vm: self.vm,
            generation: Generation(1),
            incarnation: Incarnation::new(UnixMillis(self.starts), [2; 10]),
            epoch: Epoch(self.starts * 1000),
        };
        let info = EndpointInfo {
            name: "conformance".into(),
            hosting: Hosting::InProcess,
        };
        let plan = &self.plan.native;
        let world = FakeWorld {
            vmm: FakeVmm::new(plan),
            plan: plan.clone(),
            guest: Arc::new(Guest {
                boots: Arc::clone(&self.boots),
                runs: AtomicBool::new(false),
                hangs: AtomicBool::new(false),
                disks: Mutex::new(plan.disks().collect()),
                nested: plan.nested(),
            }),
            streams: BTreeMap::new(),
        };
        let endpoint = FakeEndpoint::new(plan, &runtime, info, []);
        let machine = FakeMachine::new(Millis(0), endpoint, world);
        Ok(Campaign::new(machine, &FakeLower::declared(&self.facts)))
    }
}

struct Guest {
    boots: Arc<AtomicU8>,
    runs: AtomicBool,
    hangs: AtomicBool,
    /// The size of each of them, and whether it may write there.
    disks: Mutex<Vec<(GiB, bool)>>,
    /// Whether it may run VMs of its own.
    nested: bool,
}

impl Guest {
    fn boot(&self) {
        self.boots.fetch_add(1, Ordering::SeqCst);
        self.hangs.store(false, Ordering::SeqCst);
    }

    fn listens(&self) -> bool {
        self.runs.load(Ordering::SeqCst) && !self.hangs.load(Ordering::SeqCst)
    }

    fn write_everywhere(&self) -> String {
        let disks = self.disks.lock().unwrap_or_else(PoisonError::into_inner);
        let answers = disks.iter().map(|(size, writable)| {
            let written = if *writable { guest::YES } else { guest::NO };
            format!("{written}{size}")
        });
        let letter = char::from(guest::WRITE_EVERYWHERE);
        format!("{letter}{}\n", answers.collect::<String>())
    }

    /// The console, for as long as somebody has it open.
    fn talk(&self, mut console: UnixStream) {
        let mut byte = [0];
        while matches!(console.read(&mut byte), Ok(1)) {
            while !self.listens() {
                std::thread::sleep(Duration::from_millis(1));
            }
            let boots = self.boots.load(Ordering::SeqCst);
            let answer = match byte[0] {
                guest::HELLO => format!("{}{boots}\n", guest::GREETING).into_bytes(),
                guest::WRITE_EVERYWHERE => self.write_everywhere().into_bytes(),
                // As on a host of AMD.
                guest::VIRTUALIZATION if self.nested => b"V+-+-\n".to_vec(),
                guest::VIRTUALIZATION => b"V----\n".to_vec(),
                letter => vec![letter],
            };
            if console.write_all(&answer).is_err() {
                return;
            }
        }
    }
}

pub struct FakeWorld {
    vmm: FakeVmm,
    plan: FakePlan,
    guest: Arc<Guest>,
    streams: BTreeMap<FdToken, UnixStream>,
}

impl FakeWorld {
    /// Lets the console know whether the guest runs.
    fn update<T>(&mut self, change: impl FnOnce(&mut FakeVmm) -> T) -> T {
        let before = self.vmm.run();
        let result = change(&mut self.vmm);
        let run = self.vmm.run();
        if (before, run) == (Some(FakeRun::Prelaunch), Some(FakeRun::Running)) {
            self.guest.boot();
        }
        let runs = run == Some(FakeRun::Running);
        self.guest.runs.store(runs, Ordering::SeqCst);
        let mut seen = (self.guest.disks.lock()).unwrap_or_else(PoisonError::into_inner);
        for ((seen, _), size) in seen.iter_mut().zip(self.vmm.disks()) {
            *seen = *size;
        }
        drop(seen);
        if run.is_none() {
            self.streams.clear();
        }
        result
    }
}

impl Vmm<FakeTranslate> for FakeWorld {
    fn dial(&mut self, now: Millis, channel: ChannelId) {
        self.vmm.dial(now, channel);
    }

    fn receive(&mut self, now: Millis, channel: ChannelId, msg: FakeOut) {
        if msg.request == FakeRequest::Reset {
            self.guest.boot();
        }
        self.update(|vmm| vmm.receive(now, channel, msg));
    }

    fn poll_timeout(&self) -> Option<Millis> {
        self.vmm.poll_timeout()
    }

    fn next(&mut self, now: Millis) -> Option<Happening<FakeIn>> {
        self.update(|vmm| vmm.next(now))
    }
}

impl Simulation<FakeTranslate> for FakeWorld {
    fn guest(&mut self, now: Millis, action: GuestAction) {
        match action {
            GuestAction::Reboot => self.guest.boot(),
            GuestAction::Hang => self.guest.hangs.store(true, Ordering::SeqCst),
            GuestAction::Poweroff | GuestAction::Panic => {}
        }
        self.update(|vmm| vmm.guest(now, action));
    }

    fn fault(&mut self, now: Millis, fault: FaultClass) {
        self.update(|vmm| vmm.fault(now, fault));
    }

    fn open(&mut self, fd: FdToken, _recipe: &StreamRecipe) -> Result<(), BackendError> {
        let (ours, theirs) =
            UnixStream::pair().map_err(|error| BackendError::bug(error.to_string()))?;
        let guest = Arc::clone(&self.guest);
        std::thread::spawn(move || guest.talk(theirs));
        self.streams.insert(fd, ours);
        Ok(())
    }
}

impl World<FakeTranslate> for FakeWorld {
    fn stream(&mut self, fd: FdToken) -> Option<&mut UnixStream> {
        self.streams.get_mut(&fd)
    }

    fn close_streams(&mut self) {
        self.streams.clear();
    }

    fn garble(&mut self, now: Millis) {
        let nonsense = FakeIn::Reply {
            serial: u64::MAX,
            result: Ok(FakeReply::Done),
        };
        self.vmm.say(now, ChannelId::Control, nonsense);
    }

    fn hardware(&mut self) -> anyhow::Result<Hardware> {
        let abi = FakeLower::readback(&self.plan).context("reading the plan back")?;
        Ok(Hardware::of(&abi))
    }

    fn output(&self) -> String {
        String::new()
    }
}
