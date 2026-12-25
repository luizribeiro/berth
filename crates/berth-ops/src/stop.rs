use berth_api::OpKind;
use berth_privd_proto::{CoreRequest, LaunchStop, UnitVerb};
use berth_types::{Millis, VmId};
use berth_vmm_proto::{AgentCommand, ErrorKind, RunState, StopMode, VmmCommand, VmmEvent};

use crate::{Effect, Saga, SagaIn};

pub const QUIT_GRACE: Millis = Millis(5_000);

/// How long an agent or a VMM may take to answer. Not how long the guest may take to stop.
const ANSWER: Millis = Millis(2_000);
const BETWEEN_PRESSES: Millis = Millis(500);

/// The rungs in order. Pulling the power is always the last one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum StopRung {
    Agent,
    Acpi,
    /// Some guests ignore the first press.
    AcpiAgain,
    Waiting,
    Quit,
    Kill,
}

/// Runs in `berth-vmctl stop`, inside the unit it stops, so it works without berthd.
/// [`UnitVerb::Kill`] is the last effect: berth-vmctl may simply leave, and systemd kills the rest.
#[derive(Clone, Debug)]
pub struct StopLadder {
    vm: VmId,
    stop: LaunchStop,
    rung: StopRung,
    /// When the current rung is given up. Earlier ticks belong to rungs before it.
    until: Millis,
    /// When a guest that was asked must have stopped.
    graceful_until: Millis,
    /// The guest was told in at least one way.
    asked: bool,
    /// Commands without an answer. Answers come in order, so one is for the current rung only if
    /// it is the last.
    unanswered: u32,
    finished: bool,
}

impl StopLadder {
    /// Without a grace period the guest is not asked.
    pub fn new(vm: VmId, stop: LaunchStop) -> Self {
        Self {
            vm,
            stop,
            rung: StopRung::Agent,
            until: Millis(0),
            graceful_until: Millis(0),
            asked: false,
            unanswered: 0,
            finished: false,
        }
    }

    pub fn rung(&self) -> StopRung {
        self.rung
    }

    fn climb(&mut self, now: Millis, rung: StopRung) -> Vec<Effect> {
        self.rung = rung;
        let left = self.graceful_until.saturating_sub(now);
        let acpi = || Some(VmmCommand::Stop(StopMode::Acpi));
        let (command, wait) = match rung {
            StopRung::Kill => {
                let (vm, verb) = (self.vm, UnitVerb::Kill);
                return vec![Effect::Host(CoreRequest::Unit { vm, verb }.into())];
            }
            StopRung::Quit => (Some(VmmCommand::Stop(StopMode::Quit)), self.stop.quit_grace),
            _ if left == Millis(0) => return self.climb(now, StopRung::Quit),
            StopRung::Agent => {
                let shutdown = AgentCommand::Shutdown { reboot: false };
                // Without a power button nobody else can ask, so a slow agent gets all the time.
                let wait = if self.stop.acpi { ANSWER } else { left };
                (Some(VmmCommand::Agent(shutdown)), wait.min(left))
            }
            StopRung::Acpi | StopRung::AcpiAgain if !self.stop.acpi => {
                return self.climb(now, StopRung::Waiting);
            }
            StopRung::Acpi => (acpi(), BETWEEN_PRESSES.min(left)),
            StopRung::AcpiAgain => (acpi(), ANSWER.min(left)),
            StopRung::Waiting if !self.asked => return self.climb(now, StopRung::Quit),
            StopRung::Waiting => (None, left),
        };
        self.until = now.saturating_add(wait);
        self.unanswered += u32::from(command.is_some());
        let command = command.map(Effect::Vmm);
        command.into_iter().chain([Effect::Wait(wait)]).collect()
    }

    fn answered(&mut self, now: Millis, ok: bool) -> Vec<Effect> {
        self.unanswered = self.unanswered.saturating_sub(1);
        let is_current = self.unanswered == 0;
        match self.rung {
            // Late ones too: the guest heard it all the same.
            StopRung::Agent | StopRung::Acpi | StopRung::AcpiAgain if ok => self.asked = true,
            _ => {}
        }
        match self.rung {
            StopRung::Agent => self.climb(now, StopRung::Acpi),
            StopRung::AcpiAgain | StopRung::Quit if is_current && !ok => {
                self.climb(now, self.next())
            }
            // The second press may still work.
            _ => Vec::new(),
        }
    }

    /// The rung after this one, once its time is over or it cannot work.
    fn next(&self) -> StopRung {
        match self.rung {
            StopRung::Agent => StopRung::Acpi,
            StopRung::Acpi => StopRung::AcpiAgain,
            StopRung::AcpiAgain => StopRung::Waiting,
            StopRung::Waiting => StopRung::Quit,
            StopRung::Quit | StopRung::Kill => StopRung::Kill,
        }
    }

    fn finish(&mut self) -> Vec<Effect> {
        self.finished = true;
        vec![Effect::Finish(Ok(()))]
    }
}

fn is_over(input: &SagaIn) -> bool {
    match input {
        SagaIn::VmmEvent(VmmEvent::Exited { .. } | VmmEvent::State(RunState::Exited { .. })) => {
            true
        }
        SagaIn::VmmEvent(VmmEvent::Observed(observed)) => {
            matches!(observed.run, RunState::Exited { .. })
        }
        SagaIn::VmmReply(Err(error)) => matches!(error.kind, ErrorKind::VmmExited(_)),
        _ => false,
    }
}

impl Saga for StopLadder {
    fn kind(&self) -> OpKind {
        OpKind::Stop
    }

    fn step(&mut self, now: Millis, input: SagaIn) -> Vec<Effect> {
        if self.finished {
            return Vec::new();
        }
        if is_over(&input) {
            return self.finish();
        }
        match input {
            SagaIn::Begin if self.stop.graceful == Millis(0) => self.climb(now, StopRung::Quit),
            SagaIn::Begin => {
                self.graceful_until = now.saturating_add(self.stop.graceful);
                self.climb(now, StopRung::Agent)
            }
            SagaIn::VmmReply(result) => self.answered(now, result.is_ok()),
            SagaIn::Tick if now >= self.until && self.rung != StopRung::Kill => {
                self.climb(now, self.next())
            }
            SagaIn::Host(_) if self.rung == StopRung::Kill => self.finish(),
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use berth_types::UnixMillis;
    use berth_vmm_proto::{Ack, BackendError, Retry, StopCause};
    use proptest::prelude::*;

    use super::*;

    const STOP: LaunchStop = LaunchStop {
        acpi: true,
        graceful: Millis(90_000),
        quit_grace: QUIT_GRACE,
    };

    fn ladder(stop: LaunchStop) -> StopLadder {
        StopLadder::new(VmId::new(UnixMillis(1), [1; 10]), stop)
    }

    fn error(kind: ErrorKind) -> SagaIn {
        SagaIn::VmmReply(Err(BackendError {
            kind,
            retry: Retry::Never,
            native: None,
            message: "no".into(),
        }))
    }

    fn exited() -> SagaIn {
        SagaIn::VmmEvent(VmmEvent::Exited {
            cause: StopCause::GuestPoweroff,
        })
    }

    #[derive(Clone, Copy, Debug)]
    enum Answer {
        Ok,
        Refused,
        Never,
    }

    #[derive(Clone, Debug)]
    struct Guest {
        agent: Answer,
        acpi: Answer,
        quit: Answer,
        /// Between the first request it hears and its exit.
        needs: Option<Millis>,
    }

    /// The commands sent and when the VMM was gone.
    fn walk(stop: LaunchStop, guest: &Guest) -> (Vec<(Millis, &'static str)>, Millis) {
        let mut ladder = ladder(stop);
        let mut now = Millis(0);
        let mut said = Vec::new();
        let mut ticks = Vec::new();
        let mut exit = None;
        let mut inputs = vec![SagaIn::Begin];
        loop {
            let effects: Vec<_> = std::mem::take(&mut inputs)
                .into_iter()
                .flat_map(|input| ladder.step(now, input))
                .collect();
            for effect in effects {
                let (name, answer) = match effect {
                    Effect::Wait(time) => {
                        ticks.push(now.saturating_add(time));
                        continue;
                    }
                    Effect::Finish(result) => {
                        result.unwrap();
                        return (said, now);
                    }
                    Effect::Host(_) => {
                        inputs.push(SagaIn::Host(Ok(berth_privd_proto::HostReply::Done)));
                        said.push((now, "kill"));
                        continue;
                    }
                    Effect::Vmm(VmmCommand::Agent(_)) => ("agent", guest.agent),
                    Effect::Vmm(VmmCommand::Stop(StopMode::Acpi)) => ("acpi", guest.acpi),
                    Effect::Vmm(VmmCommand::Stop(StopMode::Quit)) => ("quit", guest.quit),
                    other => panic!("{other:?}"),
                };
                said.push((now, name));
                match answer {
                    Answer::Ok => {
                        let needs = if name == "quit" {
                            Some(Millis(1))
                        } else {
                            guest.needs
                        };
                        let done = needs.map(|needs| now.saturating_add(needs));
                        exit = exit.into_iter().chain(done).min();
                        inputs.push(SagaIn::VmmReply(Ok(Ack::Done)));
                    }
                    Answer::Refused => inputs.push(error(ErrorKind::GuestUnresponsive)),
                    Answer::Never => {}
                }
            }
            if inputs.is_empty() {
                ticks.sort_unstable();
                let tick = (!ticks.is_empty()).then(|| ticks.remove(0));
                now = tick.into_iter().chain(exit).min().unwrap();
                inputs.push(if exit == Some(now) {
                    exited()
                } else {
                    SagaIn::Tick
                });
            }
        }
    }

    #[test]
    fn a_guest_that_listens_is_never_cut_off() {
        let guest = Guest {
            agent: Answer::Ok,
            acpi: Answer::Ok,
            quit: Answer::Ok,
            needs: Some(Millis(60_000)),
        };
        let (said, end) = walk(STOP, &guest);
        let start = Millis(0);
        assert_eq!(
            said,
            [(start, "agent"), (start, "acpi"), (Millis(500), "acpi")]
        );
        assert_eq!(end, Millis(60_000));
    }

    #[test]
    fn a_dead_vmm_is_killed_without_waiting() {
        let dead = Guest {
            agent: Answer::Refused,
            acpi: Answer::Refused,
            quit: Answer::Refused,
            needs: None,
        };
        let (said, end) = walk(STOP, &dead);
        let names: Vec<_> = said.iter().map(|(_, name)| *name).collect();
        assert_eq!(names, ["agent", "acpi", "acpi", "quit", "kill"]);
        assert_eq!(end, BETWEEN_PRESSES);
    }

    #[test]
    fn a_guest_that_ignores_everything_gets_its_time() {
        let deaf = Guest {
            agent: Answer::Refused,
            acpi: Answer::Ok,
            quit: Answer::Ok,
            needs: None,
        };
        let (said, _) = walk(STOP, &deaf);
        assert_eq!(said.last(), Some(&(Millis(90_000), "quit")));
    }

    #[test]
    fn a_slow_agent_is_waited_for_if_nobody_else_can_ask() {
        let mut ladder = ladder(LaunchStop {
            acpi: false,
            ..STOP
        });
        ladder.step(Millis(0), SagaIn::Begin);
        assert_eq!(ladder.step(Millis(3_000), SagaIn::Tick), []);
        let effects = ladder.step(Millis(4_000), SagaIn::VmmReply(Ok(Ack::Done)));
        assert_eq!(effects, [Effect::Wait(Millis(86_000))]);
        assert_eq!(ladder.rung(), StopRung::Waiting);
    }

    #[test]
    fn without_a_grace_period_the_guest_is_not_asked() {
        let mut ladder = ladder(LaunchStop {
            graceful: Millis(0),
            ..STOP
        });
        let effects = ladder.step(Millis(0), SagaIn::Begin);
        assert_eq!(effects[0], Effect::Vmm(VmmCommand::Stop(StopMode::Quit)));
        assert_eq!(ladder.rung(), StopRung::Quit);
        assert_eq!(ladder.step(Millis(1), exited()), [Effect::Finish(Ok(()))]);
    }

    fn answer() -> impl Strategy<Value = Answer> {
        prop_oneof![Just(Answer::Ok), Just(Answer::Refused), Just(Answer::Never)]
    }

    proptest! {
        /// systemd allows exactly this much, so the ladder may not take longer.
        #[test]
        fn the_ladder_keeps_its_time_and_order(
            acpi: bool,
            graceful in 0..100_000u64,
            quit_grace in 0..10_000u64,
            guest in (answer(), answer(), answer(), prop::option::of(0..200_000u64)),
        ) {
            let stop = LaunchStop {
                acpi,
                graceful: Millis(graceful),
                quit_grace: Millis(quit_grace),
            };
            let guest = Guest {
                agent: guest.0,
                acpi: guest.1,
                quit: guest.2,
                needs: guest.3.map(Millis),
            };
            let (said, end) = walk(stop, &guest);
            prop_assert!(end.0 <= graceful + quit_grace);
            let order = |name| ["agent", "acpi", "quit", "kill"].iter().position(|n| *n == name);
            prop_assert!(said.is_sorted_by_key(|(_, name)| order(*name)));
            prop_assert_eq!(said.iter().any(|(_, name)| *name == "agent"), graceful > 0);
            if !acpi {
                prop_assert!(said.iter().all(|(_, name)| *name != "acpi"));
            }
        }
    }
}
