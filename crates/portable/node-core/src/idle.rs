//! Counts how long nobody has used a VM. The count goes on only while the node knows that nobody
//! does, so whatever it cannot see is no reason to stop a VM.

use roost_types::{GuestActivity, Millis, UnixMillis, VmUse};

/// Looks are about two seconds apart. What one sees holds for a moment before it, and says little about
/// a longer time in which the node or the host hung.
pub const MOST_PER_LOOK: Millis = Millis(5_000);
/// The proxy asks the agent every 30 seconds. An agent that hangs keeps its last report, which says
/// nothing about now.
const REPORT_HOLDS: Millis = Millis(90_000);
/// Somebody may have opened a connection before the node was there to hear of it. While it is open, it
/// shows itself about every 90 seconds.
const UNTIL_PORTS_TELL: Millis = Millis(120_000);
/// For so long the node may have no word of the ports and still take the VM for unused meanwhile. A VM
/// that starts again by itself needs a few seconds until its new proxy watches them, and one that
/// crashes over and over would never be idle if that alone started the count over.
const PORTS_UNHEARD: Millis = Millis(30_000);
/// The same for logins and inhibitors. Until the agent tells of them, the guest has to boot.
const LOGINS_UNHEARD: Millis = Millis(300_000);

/// What the node knows of a VM at one look. Times are on the monotonic clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sight {
    /// What somebody has open to the guest, or the guest to roost.
    pub open: Option<VmUse>,
    /// An operation works on the VM.
    pub is_changing: bool,
    pub run: Run,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Run {
    /// It is down, and stays so until somebody starts it.
    Down,
    /// It is down and starts again by itself.
    Restarting,
    /// Another version of roost started it, and this one cannot talk to it.
    Foreign,
    /// The node does not hear what the VM does.
    Unheard,
    Up(Guest),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestState {
    Running,
    Paused,
    /// It is about to run or to end.
    Unsettled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Guest {
    pub state: GuestState,
    pub agent_is_ready: bool,
    /// The last that the agent told.
    pub report: Option<Report>,
    pub ports: Ports,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    pub at: Millis,
    /// `None` if the agent cannot tell.
    pub activity: Option<GuestActivity>,
}

impl Report {
    fn is_old(&self, now: Millis) -> bool {
        now.saturating_sub(self.at) > REPORT_HOLDS
    }
}

/// Whether the node would hear of it if somebody used a port of the guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ports {
    /// The VM has no network card.
    None,
    Unwatched,
    WatchedSince(Millis),
}

/// Why the node cannot tell whether somebody uses a VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Blind {
    #[error("an operation on the VM is under way")]
    Changing,
    #[error("the VM is down")]
    Down,
    #[error(
        "another version of roost started the VM, so this one cannot see what it does until it has \
         been stopped and started"
    )]
    Foreign,
    #[error("roost has no connection to the VM right now")]
    Unheard,
    #[error("the guest is paused")]
    Paused,
    #[error("the guest does not run")]
    Unsettled,
    #[error(
        "the roost agent in the guest is not ready, and only it can tell whether somebody is logged in"
    )]
    NoAgent,
    #[error("the roost agent in the guest has not told lately whether somebody is logged in")]
    NoReport,
    #[error(
        "the roost agent in the guest cannot tell whether somebody is logged in, because it is too \
         old or the guest has no systemd-logind"
    )]
    NoActivity,
    #[error("roost cannot see whether somebody uses the network of the VM")]
    NoPorts,
    #[error("roost has watched the ports of the VM for less than two minutes")]
    PortsTooNew,
}

/// What became of a VM since its guest was asked to shut down, if that still runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Since {
    /// Certainly nobody has used it.
    Unused,
    /// Somebody may have, and the node would not have heard of it.
    #[default]
    Unheard,
    Used,
}

/// Only in memory: whoever starts afresh has not seen what happened meanwhile, and so begins at zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdleCounter {
    unused: Millis,
    looked_at: Option<Millis>,
    /// For how long a use of a port would have gone unheard, up to the last look.
    ports_unheard: Millis,
    logins_unheard: Millis,
    last_use: Option<(VmUse, UnixMillis)>,
    blind: Option<Blind>,
    since_asked: Since,
}

impl IdleCounter {
    /// How long the node has known that nobody uses the VM, all in all since the last use.
    pub fn unused(&self) -> Millis {
        self.unused
    }

    /// When the count reaches so much, if it goes on from the last look. `None` if it stood still then.
    pub fn reaches(&self, unused: Millis) -> Option<Millis> {
        let since = self.looked_at.filter(|_| self.blind.is_none())?;
        Some(since.saturating_add(unused.saturating_sub(self.unused)))
    }

    /// `None` if the node has seen none since it began to watch.
    pub fn last_use(&self) -> Option<(VmUse, UnixMillis)> {
        self.last_use
    }

    /// Why the count stood still at the last look, if it did.
    pub fn blind(&self) -> Option<Blind> {
        self.blind
    }

    pub fn since_asked(&self) -> Since {
        self.since_asked
    }

    /// The guest is asked to shut down, because nobody uses the VM.
    pub fn asked(&mut self) {
        self.since_asked = Since::Unused;
    }

    /// Somebody uses the VM now. `wall` is for people, who read when that was.
    pub fn used(&mut self, by: VmUse, now: Millis, wall: UnixMillis) {
        self.last_use = Some((by, wall));
        self.since_asked = Since::Used;
        self.start_over(now);
    }

    /// The guest did not shut down, and gets the whole time again before the next question.
    pub fn count_again(&mut self, now: Millis) {
        self.unused = Millis(0);
        self.looked_at = Some(now);
    }

    /// Somebody may have used the VM meanwhile, and nobody would have told.
    pub fn start_over(&mut self, now: Millis) {
        self.count_again(now);
        self.since_asked = self.since_asked.max(Since::Unheard);
    }

    pub fn look(&mut self, sight: &Sight, now: Millis, wall: UnixMillis) {
        let since = self.looked_at.replace(now).unwrap_or(now);
        // The clock stands still while the host sleeps, so the VM may have run in all of this time. It
        // counts as unheard even if the node hears now, because nobody knows since when it does.
        let gap = now.saturating_sub(since);
        let ports = self.ports_unheard.saturating_add(gap);
        let logins = self.logins_unheard.saturating_add(gap);
        let goes_on = |tells, unheard| if tells { Millis(0) } else { unheard };
        self.ports_unheard = goes_on(sight.run.tells_of_ports(now), ports);
        self.logins_unheard = goes_on(sight.run.tells_of_logins(), logins);
        let mut passed = gap.min(MOST_PER_LOOK);
        if ports > PORTS_UNHEARD || logins > LOGINS_UNHEARD {
            self.start_over(now);
            passed = Millis(0);
        }
        self.blind = None;
        match sight.used_by(now) {
            Ok(Some(by)) => self.used(by, now, wall),
            Ok(None) => self.unused = self.unused.saturating_add(passed),
            Err(blind) => self.blind = Some(blind),
        }
    }
}

impl Run {
    /// Whether the node would hear of it if somebody used a port.
    fn tells_of_ports(&self, now: Millis) -> bool {
        match self {
            // Nobody can use a guest that does not run.
            Self::Down | Self::Restarting => true,
            Self::Foreign | Self::Unheard => false,
            Self::Up(guest) => {
                // The proxy brings the reports as well, so it may hang if there is no new one.
                let is_silent = guest.report.is_some_and(|report| report.is_old(now));
                guest.state == GuestState::Paused || (guest.ports != Ports::Unwatched && !is_silent)
            }
        }
    }

    /// The same for a login or an inhibitor. An old report means that no port is heard of either, which
    /// may last for a shorter time.
    fn tells_of_logins(&self) -> bool {
        match self {
            Self::Down | Self::Restarting => true,
            Self::Foreign | Self::Unheard => false,
            Self::Up(guest) => {
                let activity = guest.report.and_then(|report| report.activity);
                guest.state == GuestState::Paused || (guest.agent_is_ready && activity.is_some())
            }
        }
    }
}

impl Sight {
    /// `Ok(None)` if certainly nobody uses the VM.
    fn used_by(&self, now: Millis) -> Result<Option<VmUse>, Blind> {
        if self.open.is_some() {
            return Ok(self.open);
        }
        if self.is_changing {
            return Err(Blind::Changing);
        }
        let guest = match &self.run {
            Run::Down => return Err(Blind::Down),
            Run::Restarting => return Ok(None),
            Run::Foreign => return Err(Blind::Foreign),
            Run::Unheard => return Err(Blind::Unheard),
            Run::Up(guest) => guest,
        };
        match guest.state {
            GuestState::Running => {}
            GuestState::Paused => return Err(Blind::Paused),
            GuestState::Unsettled => return Err(Blind::Unsettled),
        }
        if !guest.agent_is_ready {
            return Err(Blind::NoAgent);
        }
        let report = guest.report.filter(|report| !report.is_old(now));
        let report = report.ok_or(Blind::NoReport)?;
        let activity = report.activity.ok_or(Blind::NoActivity)?;
        if activity.logged_in {
            return Ok(Some(VmUse::Login));
        }
        if activity.inhibited {
            return Ok(Some(VmUse::Inhibitor));
        }
        match guest.ports {
            Ports::None => Ok(None),
            Ports::Unwatched => Err(Blind::NoPorts),
            Ports::WatchedSince(at) if now.saturating_sub(at) < UNTIL_PORTS_TELL => {
                Err(Blind::PortsTooNew)
            }
            Ports::WatchedSince(_) => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Millis = Millis(1_000_000);
    const NOBODY: GuestActivity = GuestActivity {
        logged_in: false,
        inhibited: false,
    };

    /// One that the node sees in every way, with nobody there.
    const QUIET: Guest = Guest {
        state: GuestState::Running,
        agent_is_ready: true,
        report: Some(Report {
            at: NOW,
            activity: Some(NOBODY),
        }),
        ports: Ports::WatchedSince(Millis(0)),
    };

    fn see(open: Option<VmUse>, run: Run) -> Sight {
        Sight {
            open,
            is_changing: false,
            run,
        }
    }

    fn sees(run: Run) -> Result<Option<VmUse>, Blind> {
        see(None, run).used_by(NOW)
    }

    fn guest(change: impl FnOnce(&mut Guest)) -> Run {
        let mut guest = QUIET;
        change(&mut guest);
        Run::Up(guest)
    }

    fn paused() -> Run {
        guest(|guest| guest.state = GuestState::Paused)
    }

    fn told(ago: u64, activity: Option<GuestActivity>) -> Run {
        guest(|guest| {
            let at = Millis(NOW.0 - ago);
            guest.report = Some(Report { at, activity });
        })
    }

    #[test]
    fn nobody_uses_a_vm_only_if_the_node_knows_all_of_it() {
        for (run, expected) in [
            (Run::Up(QUIET), Ok(None)),
            (guest(|guest| guest.ports = Ports::None), Ok(None)),
            (Run::Restarting, Ok(None)),
            (Run::Down, Err(Blind::Down)),
            (Run::Foreign, Err(Blind::Foreign)),
            (Run::Unheard, Err(Blind::Unheard)),
            (paused(), Err(Blind::Paused)),
            (
                guest(|guest| guest.state = GuestState::Unsettled),
                Err(Blind::Unsettled),
            ),
            (
                guest(|guest| guest.agent_is_ready = false),
                Err(Blind::NoAgent),
            ),
            (guest(|guest| guest.report = None), Err(Blind::NoReport)),
            (told(90_000, Some(NOBODY)), Ok(None)),
            (told(90_001, Some(NOBODY)), Err(Blind::NoReport)),
            (told(0, None), Err(Blind::NoActivity)),
            (
                guest(|guest| guest.ports = Ports::Unwatched),
                Err(Blind::NoPorts),
            ),
            (
                guest(|guest| guest.ports = Ports::WatchedSince(Millis(NOW.0 - 119_999))),
                Err(Blind::PortsTooNew),
            ),
            (
                guest(|guest| guest.ports = Ports::WatchedSince(Millis(NOW.0 - 120_000))),
                Ok(None),
            ),
        ] {
            assert_eq!(sees(run), expected, "{run:?}");
            let sight = Sight {
                is_changing: true,
                ..see(None, run)
            };
            assert_eq!(sight.used_by(NOW), Err(Blind::Changing), "{run:?}");
        }
    }

    #[test]
    fn whoever_is_logged_in_or_holds_an_inhibitor_uses_the_vm() {
        for (logged_in, inhibited, expected) in [
            (false, false, None),
            (true, false, Some(VmUse::Login)),
            (false, true, Some(VmUse::Inhibitor)),
            (true, true, Some(VmUse::Login)),
        ] {
            let activity = GuestActivity {
                logged_in,
                inhibited,
            };
            assert_eq!(sees(told(0, Some(activity))), Ok(expected));
            // Nobody has to see the ports as well to know that.
            let blind = guest(|guest| {
                guest.ports = Ports::Unwatched;
                guest.report = Some(Report {
                    at: NOW,
                    activity: Some(activity),
                });
            });
            let expected = expected.map(Some).ok_or(Blind::NoPorts);
            assert_eq!(sees(blind), expected);
        }
        // It may be over by now.
        let activity = GuestActivity {
            logged_in: true,
            inhibited: true,
        };
        assert_eq!(sees(told(90_001, Some(activity))), Err(Blind::NoReport));
    }

    #[test]
    fn what_is_open_counts_whatever_else_the_node_knows() {
        for run in [
            Run::Up(QUIET),
            Run::Foreign,
            Run::Unheard,
            paused(),
            Run::Restarting,
        ] {
            let open = Some(VmUse::Stream);
            for is_changing in [false, true] {
                let sight = Sight {
                    is_changing,
                    ..see(open, run)
                };
                assert_eq!(sight.used_by(NOW), Ok(open), "{run:?}");
            }
        }
    }

    /// A counter that is looked at with the clock that the test moves.
    #[derive(Default)]
    struct Watched {
        counter: IdleCounter,
        now: Millis,
    }

    impl Watched {
        fn wall(&self) -> UnixMillis {
            UnixMillis(self.now.0 + 5)
        }

        fn after(&mut self, passed: u64, run: Run) -> u64 {
            self.sees(passed, see(None, run))
        }

        fn sees(&mut self, passed: u64, sight: Sight) -> u64 {
            self.now = self.now.saturating_add(Millis(passed));
            self.counter.look(&sight, self.now, self.wall());
            self.counter.unused().0
        }
    }

    #[test]
    fn each_look_adds_what_passed_and_never_more_than_a_few_seconds() {
        let mut vm = Watched::default();
        // The time before the first look is nobody's to count.
        assert_eq!(vm.after(700, Run::Restarting), 0);
        assert_eq!(vm.after(2_000, Run::Restarting), 2_000);
        assert_eq!(vm.after(2_500, Run::Restarting), 4_500);
        assert_eq!(vm.after(0, Run::Restarting), 4_500);
        assert_eq!(vm.after(30_000, Run::Restarting), 9_500);
        assert_eq!(vm.counter.last_use(), None);
    }

    #[test]
    fn the_count_stands_still_while_nobody_can_tell() {
        let mut vm = Watched::default();
        vm.after(0, Run::Restarting);
        assert_eq!(vm.after(2_000, Run::Restarting), 2_000);
        assert_eq!(vm.counter.blind(), None);
        for _ in 0..3 {
            assert_eq!(vm.after(2_000, paused()), 2_000);
            assert_eq!(vm.counter.blind(), Some(Blind::Paused));
        }
        // What passed before the last look is not made up for.
        assert_eq!(vm.after(2_000, Run::Restarting), 4_000);
        assert_eq!(vm.counter.blind(), None);
    }

    /// Looks every two seconds for so long, and returns what the count was at each.
    fn watch(vm: &mut Watched, time: u64, run: impl Fn(Millis) -> Run) -> Vec<u64> {
        let looks = 0..time / 2_000;
        let look = |_| vm.after(2_000, run(vm.now.saturating_add(Millis(2_000))));
        looks.map(look).collect()
    }

    /// A guest that nobody uses, with a report of right now.
    fn up(now: Millis, change: impl FnOnce(&mut Guest)) -> Run {
        guest(|guest| {
            guest.report = Some(Report {
                at: now,
                activity: Some(NOBODY),
            });
            change(guest);
        })
    }

    #[test]
    fn a_time_in_which_a_use_would_go_unheard_starts_the_count_over() {
        const PORTS: Option<u64> = Some(30_000);
        const LOGINS: Option<u64> = Some(300_000);
        type Runs = fn(Millis) -> Run;
        let runs: [(&str, Option<u64>, Runs); 13] = [
            ("foreign", PORTS, |_| Run::Foreign),
            ("no connection", PORTS, |_| Run::Unheard),
            ("nobody watches", PORTS, |now| {
                up(now, |guest| guest.ports = Ports::Unwatched)
            }),
            ("nobody watches, no agent", PORTS, |now| {
                up(now, |guest| {
                    (guest.agent_is_ready, guest.report) = (false, None);
                    guest.ports = Ports::Unwatched;
                })
            }),
            ("the proxy hangs", PORTS, |now| {
                let at = Millis(now.0 - 90_001);
                up(now, |guest| {
                    guest.report.as_mut().unwrap().at = at;
                })
            }),
            ("no agent", LOGINS, |now| {
                up(now, |guest| {
                    (guest.agent_is_ready, guest.report) = (false, None);
                })
            }),
            ("no report", LOGINS, |now| {
                up(now, |guest| guest.report = None)
            }),
            ("no logind", LOGINS, |now| {
                up(now, |guest| {
                    guest.report.as_mut().unwrap().activity = None;
                })
            }),
            ("about to end", None, |now| {
                up(now, |guest| guest.state = GuestState::Unsettled)
            }),
            ("paused", None, |now| {
                up(now, |guest| {
                    (guest.state, guest.report) = (GuestState::Paused, None);
                })
            }),
            ("new ports", None, |now| {
                up(now, |guest| guest.ports = Ports::WatchedSince(now))
            }),
            ("no card", None, |now| {
                up(now, |guest| guest.ports = Ports::None)
            }),
            ("down", None, |_| Run::Down),
        ];
        for (what, most, run) in runs {
            let mut vm = Watched {
                now: NOW,
                ..Watched::default()
            };
            watch(&mut vm, 42_000, |_| Run::Restarting);
            let before = vm.counter.unused().0;
            assert_eq!(before, 40_000);
            let within = watch(&mut vm, most.unwrap_or(3_600_000), run);
            assert!(within.iter().all(|unused| *unused >= before), "{what}");
            if most.is_some() {
                assert_eq!(watch(&mut vm, 600_000, run), [0; 300], "{what}");
                assert_eq!(vm.after(2_000, Run::Restarting), 0, "{what}");
                assert_eq!(vm.after(2_000, Run::Restarting), 2_000, "{what}");
            }
        }
    }

    /// Its count would never come to an end otherwise.
    #[test]
    fn a_vm_that_crashes_before_its_agent_is_ready_keeps_its_count() {
        let mut vm = Watched::default();
        watch(&mut vm, 2_000, |_| Run::Restarting);
        for crashes in 1..=20 {
            watch(&mut vm, 28_000, |_| Run::Unheard);
            watch(&mut vm, 240_000, |now| {
                up(now, |guest| {
                    (guest.agent_is_ready, guest.report) = (false, None);
                })
            });
            let unused = watch(&mut vm, 60_000, |_| Run::Restarting);
            assert_eq!(unused.last(), Some(&(crashes * 60_000)));
        }
    }

    /// The host did not answer, so nobody saw that the proxy was gone, and by now the VM may be down.
    #[test]
    fn a_long_time_without_a_look_starts_the_count_over() {
        type Runs = fn(Millis) -> Run;
        let runs: [Runs; 5] = [
            |_| Run::Down,
            |_| Run::Restarting,
            |_| Run::Unheard,
            |now| up(now, |_| {}),
            |now| up(now, |guest| guest.state = GuestState::Paused),
        ];
        for run in runs {
            for (unheard, gap, is_kept) in [
                (0, 30_000, true),
                (0, 30_001, false),
                (0, 3_600_000, false),
                // What was unheard before it counts as well.
                (10_000, 20_000, true),
                (10_000, 20_001, false),
            ] {
                let mut vm = Watched::default();
                watch(&mut vm, 42_000, |_| Run::Restarting);
                watch(&mut vm, unheard, |_| Run::Unheard);
                let now = vm.now.saturating_add(Millis(gap));
                let unused = vm.after(gap, run(now));
                let least = if is_kept { 40_000 } else { 0 };
                assert_eq!(unused.min(40_000), least, "{:?} {gap}", run(now));
            }
        }
    }

    #[test]
    fn the_node_knows_what_it_saw_of_a_vm_since_its_guest_was_asked() {
        let mut vm = Watched::default();
        vm.after(0, Run::Restarting);
        assert_eq!(vm.counter.since_asked(), Since::Unheard);
        vm.counter.asked();
        watch(&mut vm, 60_000, |now| up(now, |_| {}));
        assert_eq!(vm.counter.since_asked(), Since::Unused);
        vm.after(30_001, Run::Unheard);
        assert_eq!(vm.counter.since_asked(), Since::Unheard);
        vm.sees(2_000, see(Some(VmUse::Stream), Run::Unheard));
        assert_eq!(vm.counter.since_asked(), Since::Used);
        // Whatever goes unheard after that, somebody has used it.
        vm.after(30_001, Run::Unheard);
        assert_eq!(vm.counter.since_asked(), Since::Used);
        vm.counter.asked();
        vm.counter.count_again(vm.now);
        assert_eq!(vm.counter.since_asked(), Since::Unused);
        assert_eq!(vm.counter.unused(), Millis(0));
        vm.counter.start_over(vm.now);
        assert_eq!(vm.counter.since_asked(), Since::Unheard);
    }

    #[test]
    fn a_use_starts_the_count_over_and_is_remembered() {
        let mut vm = Watched::default();
        vm.after(0, Run::Restarting);
        vm.after(2_000, Run::Restarting);
        vm.now = Millis(2_500);
        let wall = vm.wall();
        vm.counter.used(VmUse::Port, vm.now, wall);
        assert_eq!(vm.counter.unused(), Millis(0));
        // Only what passed since the use.
        assert_eq!(vm.after(1_500, Run::Restarting), 1_500);
        assert_eq!(vm.counter.last_use(), Some((VmUse::Port, wall)));

        let open = Some(VmUse::Grant);
        let run = Run::Restarting;
        for _ in 0..3 {
            assert_eq!(vm.sees(2_000, see(open, run)), 0);
            let last_use = Some((VmUse::Grant, vm.wall()));
            assert_eq!(vm.counter.last_use(), last_use);
        }
        let last_use = vm.counter.last_use();
        assert_eq!(vm.after(2_000, Run::Restarting), 2_000);
        // The last use that the node saw is still the last one that it saw.
        vm.counter.start_over(vm.now);
        assert_eq!(vm.counter.unused(), Millis(0));
        assert_eq!(vm.counter.last_use(), last_use);
        assert_eq!(vm.after(2_000, Run::Restarting), 2_000);
    }
}
