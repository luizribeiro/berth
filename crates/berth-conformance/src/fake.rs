//! The fake VMM in memory. Its guest only talks: what it does goes through [`Simulation::guest`].

use std::{
    collections::BTreeMap,
    io::{Read, Write},
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use berth_backend_fake::{
    FakeEndpoint, FakeIn, FakeLower, FakeMachine, FakeOut, FakePlan, FakeReply, FakeRequest,
    FakeRun, FakeTranslate, FakeVmm,
};
use berth_caps::{CapReport, PlatformFacts};
use berth_lower::{LaunchPlan, Lower, LowerInput, RuntimeView, props};
use berth_spec::GuestAbi;
use berth_translate::{
    ChannelId, EndpointInfo, FdToken, Happening, StreamRecipe, Vmm,
    campaign::{Campaign, Simulation},
};
use berth_types::{Arch, Epoch, Generation, Incarnation, Millis, Sha256, UnixMillis, VmId};
use berth_vmm_proto::{
    BackendError, Hosting,
    model::{FaultClass, GuestAction},
};

use crate::{
    bench::{Bench, Hardware, Shape, World},
    guest,
};

pub struct FakeBench {
    vm: VmId,
    facts: PlatformFacts,
    plan: LaunchPlan<FakePlan>,
    boots: Arc<AtomicU8>,
    starts: u64,
}

impl Bench for FakeBench {
    type T = FakeTranslate;
    type W = FakeWorld;

    fn new(shape: &Shape) -> anyhow::Result<Self> {
        let vm = VmId::new(UnixMillis(1), [1; 10]);
        let facts = props::facts::<FakeLower>(Arch::X86_64, ());
        let spec = shape.resolve(vm, Sha256::of(b"guest"));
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

    fn report(&self) -> CapReport {
        FakeLower::declared(&self.facts)
    }

    fn start(&mut self) -> anyhow::Result<Campaign<FakeTranslate, FakeWorld>> {
        self.starts += 1;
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
            }),
            streams: BTreeMap::new(),
            vsock: Vec::new(),
            has_sidecar: true,
        };
        let endpoint = FakeEndpoint::new(plan, &runtime, info, []);
        let machine = FakeMachine::new(Millis(0), endpoint, world);
        Ok(Campaign::new(machine, &self.report()))
    }
}

struct Guest {
    boots: Arc<AtomicU8>,
    runs: AtomicBool,
    hangs: AtomicBool,
}

impl Guest {
    fn boot(&self) {
        self.boots.fetch_add(1, Ordering::SeqCst);
        self.hangs.store(false, Ordering::SeqCst);
    }

    fn listens(&self) -> bool {
        self.runs.load(Ordering::SeqCst) && !self.hangs.load(Ordering::SeqCst)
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
    /// The sidecar's ends.
    vsock: Vec<UnixStream>,
    has_sidecar: bool,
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
        if run.is_none() {
            self.streams.clear();
            self.vsock.clear();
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

    fn vsock(&mut self) -> anyhow::Result<UnixStream> {
        anyhow::ensure!(self.has_sidecar, "nobody listens");
        let (ours, theirs) = UnixStream::pair()?;
        self.vsock.push(theirs);
        Ok(ours)
    }

    fn kill_vsock_sidecar(&mut self) -> anyhow::Result<()> {
        self.has_sidecar = false;
        self.vsock.clear();
        Ok(())
    }

    fn hardware(&mut self) -> anyhow::Result<Hardware> {
        let abi = FakeLower::readback(&self.plan).context("reading the plan back")?;
        Ok(Hardware::of(&abi))
    }

    fn output(&self) -> String {
        String::new()
    }
}
