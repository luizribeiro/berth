use std::collections::VecDeque;

use berth_api::OpKind;
use berth_privd_proto::{CoreRequest, LaunchStop, UnitVerb};
use berth_types::{Millis, VmId};
use berth_vmm_proto::{
    AgentCommand, AgentEvent, ErrorKind, RunState, StopMode, VmmCommand, VmmEvent,
};

use crate::{Effect, Saga, SagaIn};

pub const QUIT_GRACE: Millis = Millis(5_000);

/// How long an agent or a VMM may take to answer. Not how long the guest may take to stop.
const ANSWER: Millis = Millis(2_000);
const BETWEEN_PRESSES: Millis = Millis(500);
/// A guest that is still booting loses every press until its system listens. One that is on its way
/// down does not mind another.
const PRESS_EVERY: Millis = Millis(5_000);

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
    /// The agent took it on itself to shut the guest down, so nobody has to press any more.
    agent_acts: bool,
    /// Commands without an answer. Answers come in order, so one is for the current rung only if
    /// it is the last.
    unanswered: VecDeque<To>,
    finished: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum To {
    Agent,
    Vmm,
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
            agent_acts: false,
            unanswered: VecDeque::new(),
            finished: false,
        }
    }

    pub fn rung(&self) -> StopRung {
        self.rung
    }

    /// Leaves the guest no longer than this from now on. More than it has left changes nothing.
    pub fn hurry(&mut self, now: Millis, graceful: Millis) -> Vec<Effect> {
        let until = now.saturating_add(graceful);
        if self.finished || self.rung >= StopRung::Quit || until >= self.graceful_until {
            return Vec::new();
        }
        self.graceful_until = until;
        match self.rung {
            _ if graceful == Millis(0) => self.climb(now, StopRung::Quit),
            StopRung::Waiting => self.climb(now, StopRung::Waiting),
            // The guest may just be asked, and that is over soon.
            _ => Vec::new(),
        }
    }

    fn send(&mut self, command: VmmCommand) -> Effect {
        self.unanswered.push_back(match &command {
            VmmCommand::Agent(_) => To::Agent,
            _ => To::Vmm,
        });
        Effect::Vmm(command)
    }

    /// Asks the agent if it may be asked, unless it acts already or has not answered yet.
    fn ask_agent(&mut self) -> Option<Effect> {
        let shutdown = AgentCommand::Shutdown { reboot: false };
        let is_busy = self.agent_acts || self.unanswered.contains(&To::Agent);
        let is_new = self.stop.agent && !is_busy;
        is_new.then(|| self.send(VmmCommand::Agent(shutdown)))
    }

    fn press_again(&mut self) -> Vec<Effect> {
        if self.agent_acts {
            return Vec::new();
        }
        let agent = self.ask_agent();
        let acpi = (self.stop.acpi).then(|| self.send(VmmCommand::Stop(StopMode::Acpi)));
        agent.into_iter().chain(acpi).collect()
    }

    fn climb(&mut self, now: Millis, rung: StopRung) -> Vec<Effect> {
        self.rung = rung;
        let left = self.graceful_until.saturating_sub(now);
        let acpi = VmmCommand::Stop(StopMode::Acpi);
        let (mut effects, wait) = match rung {
            StopRung::Kill => {
                let (vm, verb) = (self.vm, UnitVerb::Kill);
                return vec![Effect::Host(CoreRequest::Unit { vm, verb }.into())];
            }
            StopRung::Quit => {
                let quit = self.send(VmmCommand::Stop(StopMode::Quit));
                (vec![quit], self.stop.quit_grace)
            }
            _ if left == Millis(0) => return self.climb(now, StopRung::Quit),
            StopRung::Agent if !self.stop.agent => return self.climb(now, StopRung::Acpi),
            StopRung::Agent => {
                // Without a power button nobody else can ask, so a slow agent gets all the time.
                let wait = if self.stop.acpi { ANSWER } else { left };
                (self.ask_agent().into_iter().collect(), wait.min(left))
            }
            StopRung::Acpi | StopRung::AcpiAgain if !self.stop.acpi => {
                return self.climb(now, StopRung::Waiting);
            }
            StopRung::Acpi => (vec![self.send(acpi)], BETWEEN_PRESSES.min(left)),
            StopRung::AcpiAgain => (vec![self.send(acpi)], ANSWER.min(left)),
            StopRung::Waiting if !self.asked => return self.climb(now, StopRung::Quit),
            StopRung::Waiting => (self.press_again(), PRESS_EVERY.min(left)),
        };
        self.until = now.saturating_add(wait);
        effects.push(Effect::Wait(wait));
        effects
    }

    fn answered(&mut self, now: Millis, ok: bool) -> Vec<Effect> {
        let answered = self.unanswered.pop_front();
        let is_current = self.unanswered.is_empty();
        // Late ones too: the guest heard it all the same.
        if ok && self.rung < StopRung::Quit {
            self.asked = true;
            self.agent_acts |= answered == Some(To::Agent);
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
            // Until there is no time left.
            StopRung::AcpiAgain | StopRung::Waiting => StopRung::Waiting,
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
            // The guest has only just booted.
            SagaIn::VmmEvent(VmmEvent::Agent(AgentEvent::Ready { .. }))
                if self.rung < StopRung::Quit =>
            {
                self.ask_agent().into_iter().collect()
            }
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
        agent: true,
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

    /// Its firmware and its boot loader take no notice of the button.
    #[test]
    fn a_guest_that_still_boots_is_asked_until_it_listens() {
        let mut ladder = ladder(STOP);
        let mut pressed = Vec::new();
        let mut agent = Vec::new();
        let mut inputs = VecDeque::from([(Millis(0), SagaIn::Begin)]);
        while let Some((now, input)) = inputs.pop_front() {
            for effect in ladder.step(now, input) {
                match effect {
                    Effect::Vmm(VmmCommand::Agent(_)) => {
                        agent.push(now);
                        inputs.push_back((now, error(ErrorKind::GuestUnresponsive)));
                    }
                    Effect::Vmm(VmmCommand::Stop(StopMode::Acpi)) => {
                        pressed.push(now);
                        inputs.push_back((now, SagaIn::VmmReply(Ok(Ack::Done))));
                    }
                    Effect::Wait(time) if now < Millis(20_000) => {
                        inputs.push_back((now.saturating_add(time), SagaIn::Tick));
                    }
                    Effect::Wait(_) => {}
                    other => panic!("{other:?}"),
                }
            }
            inputs.make_contiguous().sort_by_key(|(at, _)| *at);
        }
        let every_five = [2_500, 7_500, 12_500, 17_500, 22_500].map(Millis);
        assert_eq!(pressed[..2], [Millis(0), BETWEEN_PRESSES]);
        assert_eq!(pressed[2..], every_five);
        assert_eq!(agent[0], Millis(0));
        assert_eq!(agent[1..], every_five);

        // As soon as the agent is there, it does the rest.
        let ready = AgentEvent::ready("1", "boot");
        let ready = || SagaIn::VmmEvent(VmmEvent::Agent(ready.clone()));
        let shutdown = AgentCommand::Shutdown { reboot: false };
        let asked = ladder.step(Millis(23_000), ready());
        assert_eq!(asked, [Effect::Vmm(VmmCommand::Agent(shutdown))]);
        assert_eq!(ladder.step(Millis(23_000), ready()), []);
        ladder.step(Millis(23_001), SagaIn::VmmReply(Ok(Ack::Done)));
        assert_eq!(
            ladder.step(Millis(27_500), SagaIn::Tick),
            [Effect::Wait(PRESS_EVERY)]
        );
    }

    #[test]
    fn only_less_time_counts() {
        let mut ladder = ladder(STOP);
        ladder.step(Millis(0), SagaIn::Begin);
        let mut early = ladder.clone();
        ladder.step(Millis(0), SagaIn::VmmReply(Ok(Ack::Done)));
        ladder.step(Millis(500), SagaIn::Tick);
        ladder.step(Millis(2_500), SagaIn::Tick);
        assert_eq!(ladder.rung(), StopRung::Waiting);
        assert_eq!(ladder.hurry(Millis(3_000), Millis(87_000)), []);
        assert_eq!(
            ladder.hurry(Millis(3_000), Millis(1_000)),
            [Effect::Wait(Millis(1_000))]
        );
        let quit = Effect::Vmm(VmmCommand::Stop(StopMode::Quit));
        let quit = [quit, Effect::Wait(QUIT_GRACE)];
        assert_eq!(ladder.step(Millis(4_000), SagaIn::Tick), quit);

        // The answer to the first request is still on its way.
        assert_eq!(early.hurry(Millis(1), Millis(1_000)), []);
        assert_eq!(early.rung(), StopRung::Agent);
        assert_eq!(early.hurry(Millis(2), Millis(0)), quit);
        assert_eq!(early.hurry(Millis(3), Millis(0)), []);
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
        assert_eq!(effects, [Effect::Wait(PRESS_EVERY)]);
        assert_eq!(ladder.rung(), StopRung::Waiting);
    }

    #[test]
    fn an_agent_that_may_not_be_asked_hears_nothing() {
        let stop = LaunchStop {
            agent: false,
            ..STOP
        };
        let begin = |stop| ladder(stop).step(Millis(0), SagaIn::Begin);
        let press = Effect::Vmm(VmmCommand::Stop(StopMode::Acpi));
        let mut again = ladder(stop);
        let mut said = again.step(Millis(0), SagaIn::Begin);
        for now in [500, 2_500, 7_500] {
            said.extend(again.step(Millis(now), SagaIn::VmmReply(Ok(Ack::Done))));
            said.extend(again.step(Millis(now), SagaIn::Tick));
        }
        said.retain(|effect| matches!(effect, Effect::Vmm(_)));
        assert_eq!(again.rung(), StopRung::Waiting);
        assert_eq!(said, vec![press; 4]);
        let nobody = LaunchStop {
            acpi: false,
            ..stop
        };
        let quit = Effect::Vmm(VmmCommand::Stop(StopMode::Quit));
        assert_eq!(begin(nobody)[0], quit, "nobody can ask");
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
            agent: bool,
            graceful in 0..100_000u64,
            quit_grace in 0..10_000u64,
            guest in (answer(), answer(), answer(), prop::option::of(0..200_000u64)),
        ) {
            let stop = LaunchStop {
                acpi,
                agent,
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
            let order = ["agent", "acpi", "quit", "kill"];
            let first = |name: &str| said.iter().position(|(_, said)| *said == name);
            prop_assert!(order.iter().filter_map(|name| first(name)).is_sorted());
            // Once the VMM is told to quit, nobody asks the guest any more.
            let rest = said.iter().skip_while(|(_, name)| *name != "quit").skip(1);
            prop_assert!(rest.clone().all(|(_, name)| *name == "kill"));
            let asked: Vec<_> = said.iter().filter(|(_, name)| *name == "acpi").collect();
            let pause = |pair: &[&(Millis, &str)]| pair[1].0.saturating_sub(pair[0].0);
            let mut pauses = asked.windows(2).map(pause);
            prop_assert!(pauses.all(|pause| pause >= BETWEEN_PRESSES && pause <= PRESS_EVERY));
            let hears = said.iter().any(|(_, name)| *name == "agent");
            prop_assert_eq!(hears, agent && graceful > 0);
            if !acpi {
                prop_assert!(said.iter().all(|(_, name)| *name != "acpi"));
            }
        }
    }
}
