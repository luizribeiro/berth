use std::collections::BTreeMap;

use berth_translate::{ChannelId, Happening, Vmm, campaign::Simulation};
use berth_types::{GiB, Millis};
use berth_vmm_proto::{
    CloseReason, ExitInfo, VmStats,
    model::{FaultClass, GuestAction},
};

use crate::{
    FakeEvent, FakeIn, FakeOut, FakePlan, FakeReply, FakeRequest, FakeRun, FakeTranslate, Mood,
    lower::VERSION,
};

/// How long the guest takes to shut down.
const SHUTDOWN_TIME: Millis = Millis(1_500);

/// The VMM's process and the guest in it. It keeps to the contract of its protocol, and an
/// adversarial one uses every freedom that this leaves.
pub struct FakeVmm {
    /// `None` once the process ended.
    run: Option<FakeRun>,
    /// The VMM takes messages and does nothing about them.
    frozen: bool,
    /// The guest reacts to its power button.
    responsive: bool,
    shutdown_at: Option<Millis>,
    panics: bool,
    disks: Vec<GiB>,
    links: BTreeMap<ChannelId, Link>,
    /// By time and then by order.
    coming: BTreeMap<(Millis, u64), Happening<FakeIn>>,
    order: u64,
    luck: Option<Luck>,
}

#[derive(Clone, Copy, Default)]
struct Link {
    up: bool,
    /// Nothing on one connection overtakes anything else.
    busy_until: Millis,
}

impl FakeVmm {
    pub fn new(plan: &FakePlan) -> Self {
        Self {
            run: Some(FakeRun::Prelaunch),
            frozen: false,
            responsive: true,
            shutdown_at: None,
            panics: false,
            disks: plan.disks().map(|(size, _)| size).collect(),
            links: BTreeMap::new(),
            coming: BTreeMap::new(),
            order: 0,
            luck: match plan.mood() {
                Mood::Nominal => None,
                Mood::Adversarial { seed } => Some(Luck(seed)),
            },
        }
    }

    /// `None` once the process ended.
    pub const fn run(&self) -> Option<FakeRun> {
        self.run
    }

    /// How large the guest's disks are now.
    pub fn disks(&self) -> &[GiB] {
        &self.disks
    }

    /// Stops the VMM from answering, for good.
    pub const fn freeze(&mut self) {
        self.frozen = true;
    }

    /// Sends a message that nobody asked for.
    pub fn say(&mut self, now: Millis, channel: ChannelId, message: FakeIn) {
        self.send(now, channel, message);
    }

    /// One in `n`, for an adversarial VMM.
    fn mishap(&mut self, n: u64) -> bool {
        self.luck.as_mut().is_some_and(|luck| luck.below(n) == 0)
    }

    fn delay(&mut self, max: u64) -> Millis {
        Millis(self.luck.as_mut().map_or(0, |luck| luck.below(max)))
    }

    fn schedule(&mut self, at: Millis, happening: Happening<FakeIn>) {
        self.order += 1;
        self.coming.insert((at, self.order), happening);
    }

    fn send(&mut self, now: Millis, channel: ChannelId, message: FakeIn) {
        let delay = self.delay(300);
        let link = self.links.entry(channel).or_default();
        if link.up {
            link.busy_until = link.busy_until.max(now.saturating_add(delay));
            let at = link.busy_until;
            self.schedule(at, Happening::Message(channel, message));
        }
    }

    fn emit(&mut self, now: Millis, event: FakeEvent) {
        for channel in [ChannelId::Control, ChannelId::Events] {
            self.send(now, channel, FakeIn::Event(event));
        }
    }

    fn enter(&mut self, now: Millis, run: FakeRun) {
        if self.run.replace(run) != Some(run) {
            self.emit(now, FakeEvent::StateChanged);
        }
    }

    /// Closes the connection after everything that is on its way.
    fn hang_up(&mut self, now: Millis, channel: ChannelId) {
        let link = self.links.entry(channel).or_default();
        if std::mem::take(&mut link.up) {
            let at = link.busy_until.max(now);
            self.schedule(at, Happening::Closed(channel, CloseReason::PeerClosed));
        }
    }

    /// Closes it at once, and what is on its way gets lost.
    fn cut(&mut self, now: Millis, channel: ChannelId) {
        self.coming.retain(
            |_, happening| !matches!(happening, Happening::Message(on, _) if *on == channel),
        );
        self.links.entry(channel).or_default().busy_until = now;
        self.hang_up(now, channel);
    }

    fn end(&mut self, now: Millis, exit: ExitInfo) {
        if self.run.take().is_some() {
            self.shutdown_at = None;
            self.hang_up(now, ChannelId::Control);
            self.hang_up(now, ChannelId::Events);
            let last = self.links.values().map(|link| link.busy_until).max();
            // The parent hears about the end of the process on a way of its own.
            let delay = self.delay(50);
            let at = last.unwrap_or(now).max(now).saturating_add(delay);
            self.schedule(at, Happening::Exited(exit));
        }
    }

    /// Lets the guest do what it is about to do. A paused one waits.
    fn live(&mut self, now: Millis) {
        if self.run != Some(FakeRun::Running) {
            return;
        }
        let last_words = if self.panics {
            FakeEvent::Panicked
        } else if self.shutdown_at.is_some_and(|at| at <= now) {
            FakeEvent::Shutdown
        } else {
            return;
        };
        self.emit(now, last_words);
        self.end(now, SUCCESS);
    }

    fn obey(&mut self, now: Millis, request: FakeRequest) -> Result<FakeReply, String> {
        let run = self.run.ok_or("the VMM is ending")?;
        match request {
            FakeRequest::Negotiate => {}
            FakeRequest::Status => {
                return Ok(FakeReply::Status {
                    run,
                    version: VERSION,
                });
            }
            FakeRequest::Stats => return Ok(FakeReply::Stats(VmStats::default())),
            FakeRequest::Continue => self.enter(now, FakeRun::Running),
            FakeRequest::Stop => self.enter(now, FakeRun::Paused),
            FakeRequest::Reset => {
                self.responsive = true;
                self.shutdown_at = None;
                self.panics = false;
            }
            FakeRequest::PressPower => {
                if self.responsive && self.shutdown_at.is_none() {
                    self.shutdown_at = Some(now.saturating_add(SHUTDOWN_TIME));
                }
            }
            // The reply leaves first, see `receive`.
            FakeRequest::Quit => {}
            FakeRequest::Size(place) => {
                let size = self.disks.get(place).ok_or("no such disk")?;
                return Ok(FakeReply::Size(*size));
            }
            FakeRequest::Resize(place, size) => {
                let disk = self.disks.get_mut(place).ok_or("no such disk")?;
                assert!(*disk <= size, "what is behind {size} GiB would be lost");
                *disk = size;
            }
        }
        Ok(FakeReply::Done)
    }
}

const SUCCESS: ExitInfo = ExitInfo {
    code: Some(0),
    signal: None,
    oom: false,
};

impl Simulation<FakeTranslate> for FakeVmm {
    fn guest(&mut self, now: Millis, action: GuestAction) {
        match action {
            GuestAction::Poweroff => self.shutdown_at = Some(now),
            GuestAction::Hang => self.responsive = false,
            GuestAction::Reboot if self.run == Some(FakeRun::Running) => {
                self.responsive = true;
                self.emit(now, FakeEvent::Reset);
            }
            GuestAction::Reboot => {}
            GuestAction::Panic => self.panics = true,
        }
        self.live(now);
    }

    fn fault(&mut self, now: Millis, fault: FaultClass) {
        match fault {
            FaultClass::KillVmm => {
                let killed = ExitInfo {
                    signal: Some(9),
                    ..ExitInfo::default()
                };
                self.end(now, killed);
            }
            FaultClass::ControlDrop => self.cut(now, ChannelId::Control),
            FaultClass::KillController => {}
        }
    }
}

impl Vmm<FakeTranslate> for FakeVmm {
    fn dial(&mut self, now: Millis, channel: ChannelId) {
        let refused = self.run.is_none() || self.mishap(8);
        if refused {
            let reason = CloseReason::Refused;
            return self.schedule(now, Happening::Closed(channel, reason));
        }
        self.cut(now, channel);
        let link = Link {
            up: true,
            busy_until: now,
        };
        self.links.insert(channel, link);
        self.schedule(now, Happening::Connected(channel));
        self.send(now, channel, FakeIn::Greeting);
    }

    fn receive(&mut self, now: Millis, channel: ChannelId, msg: FakeOut) {
        let FakeOut { serial, request } = msg;
        let up = self.links.get(&channel).is_some_and(|link| link.up);
        if self.frozen || !up || self.mishap(60) {
            return;
        }
        if self.mishap(60) {
            return self.cut(now, channel);
        }
        self.live(now);
        let refuses = request != FakeRequest::Status && self.mishap(30);
        let result = if refuses {
            Err("not now".to_owned())
        } else {
            self.obey(now, request)
        };
        self.send(now, channel, FakeIn::Reply { serial, result });
        if request == FakeRequest::Quit && !refuses {
            self.end(now, SUCCESS);
        }
    }

    fn poll_timeout(&self) -> Option<Millis> {
        let running = self.run == Some(FakeRun::Running);
        let shutdown = self.shutdown_at.filter(|_| running);
        let coming = self.coming.first_key_value().map(|((at, _), _)| *at);
        shutdown.into_iter().chain(coming).min()
    }

    fn next(&mut self, now: Millis) -> Option<Happening<FakeIn>> {
        self.live(now);
        let entry = self.coming.first_entry()?;
        (entry.key().0 <= now).then(|| entry.remove())
    }
}

/// The splitmix64 generator: small, and the same on every platform.
struct Luck(u64);

impl Luck {
    const fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % n
    }
}
