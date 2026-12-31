//! The reference model: which replies and events are legal after which inputs.
//!
//! Real VMMs race with their guests, so the model never predicts one outcome. A [`Checker`] keeps
//! every state the VMM could be in, and decides as late as possible: a command, a guest action or a
//! fault takes effect only when that is what explains the next observation.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use roost_caps::{Cap, CapReport, Relaxation};
use roost_types::Epoch;

use crate::{
    Ack, AgentCommand, AgentEvent, BackendError, CmdId, ErrorKind, Hint, MAX_PENDING, Observed,
    Retry, RunClass, RunState, StopCause, StopCauseKind, StopMode, StreamId, StreamKind, Verdict,
    VmmCommand, VmmEvent,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    Cmd(CmdId, VmmCommand),
    Guest(GuestAction),
    Fault(FaultClass),
    /// A controller attached, the first one or a later one.
    Reconnect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestAction {
    Poweroff,
    Reboot,
    Panic,
    /// The guest stops reacting to anything.
    Hang,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultClass {
    KillVmm,
    ControlDrop,
    KillController,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Observation {
    Reply(CmdId, Result<Ack, BackendError>),
    Event(VmmEvent),
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Violation {
    #[error("no legal state explains {observation:?}, candidates: {candidates:?}")]
    Rejected {
        observation: Box<Observation>,
        candidates: Vec<ModelState>,
    },
    #[error("expected before the deadline: {expected}")]
    Undischarged { expected: String },
    #[error("event {index} of the log: {why}")]
    Log { index: usize, why: &'static str },
    /// Never counts as a pass.
    #[error("inconclusive: {why}")]
    Inconclusive { why: &'static str },
}

/// One way the VMM could be, given everything sent and seen so far.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelState {
    /// Where the VMM is, also while nobody can see it.
    pub run: RunState,
    /// Control was lost and has not come back.
    lost: bool,
    /// The VMM ended for one of these reasons, and nobody has said so yet.
    pub exiting: Option<BTreeSet<StopCauseKind>>,
    /// A client attached and has not got its `Observed`.
    blind: bool,
    /// Sent, and so far without effect.
    pending: BTreeMap<CmdId, VmmCommand>,
    /// Took effect, and must still be answered like this.
    unanswered: BTreeMap<CmdId, Answer>,
    /// States that the VMM went through and must still announce, in order.
    unannounced: VecDeque<RunState>,
    latent: Vec<Latent>,
}

/// Something that takes effect at a moment of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Latent {
    cause: LatentCause,
    /// It has to happen, not only may.
    must: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LatentCause {
    Guest(GuestAction),
    Kill,
    /// Was answered without saying whether it happened.
    Command(VmmCommand),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Answer {
    Done,
    NoChange,
    DoneOrNoChange,
    BroughtUp,
    Stream,
    Stats,
    Processes,
    /// The first answer went to a client that is gone, so any answer to the command will do.
    AnyTo(VmmCommand),
}

impl Answer {
    /// A quit that may still happen after the exit can explain either reply.
    fn covers(&self, other: &Self) -> bool {
        self == other
            || matches!(
                (self, other),
                (Self::DoneOrNoChange, Self::Done | Self::NoChange)
            )
    }

    fn accepts(&self, result: &Result<Ack, BackendError>) -> bool {
        match (self, result) {
            (Self::Done | Self::DoneOrNoChange, Ok(Ack::Done))
            | (Self::NoChange | Self::DoneOrNoChange, Ok(Ack::NoChange))
            | (Self::BroughtUp, Ok(Ack::BroughtUp))
            | (Self::Stream, Ok(Ack::Stream(_)))
            | (Self::Stats, Ok(Ack::Stats(_)))
            | (Self::Processes, Ok(Ack::Processes(_))) => true,
            (Self::AnyTo(command), Ok(ack)) => {
                Self::to(command).accepts(&Ok(ack.clone())) || *ack == Ack::NoChange
            }
            (Self::AnyTo(_), Err(error)) => is_honest(error),
            _ => false,
        }
    }

    /// The answer to a command that did what it was asked for.
    const fn to(command: &VmmCommand) -> Self {
        match command {
            VmmCommand::Bringup => Self::BroughtUp,
            VmmCommand::OpenStream { .. } => Self::Stream,
            VmmCommand::QueryStats => Self::Stats,
            VmmCommand::Agent(AgentCommand::Processes) => Self::Processes,
            // The endpoint knows whether there was anything to press, grow, cancel or close.
            VmmCommand::Stop(StopMode::Acpi)
            | VmmCommand::GrowDisk { .. }
            | VmmCommand::Cancel { .. }
            | VmmCommand::CloseStream { .. } => Self::DoneOrNoChange,
            _ => Self::Done,
        }
    }
}

impl ModelState {
    fn new() -> Self {
        Self {
            run: RunState::Created,
            lost: false,
            exiting: None,
            blind: true,
            pending: BTreeMap::new(),
            unanswered: BTreeMap::new(),
            unannounced: VecDeque::new(),
            latent: Vec::new(),
        }
    }

    fn has_exited(&self) -> bool {
        self.run.class() == RunClass::Exited
    }

    fn enter(&mut self, run: RunState) {
        if self.run != run {
            self.unannounced.push_back(run.clone());
            self.run = run;
        }
    }

    fn exit(&mut self, causes: impl Into<BTreeSet<StopCauseKind>>) {
        self.exiting = Some(causes.into());
    }

    /// Settles in a state that somebody announced. Nothing older has to be announced any more.
    fn arrive(&mut self, run: &RunState) {
        self.unannounced.clear();
        if *run == RunState::Unknown {
            return;
        }
        if run.class() == RunClass::Exited {
            self.exiting = None;
            self.latent.clear();
        }
        self.run = run.clone();
        self.lost = false;
    }

    /// Commands may each happen once more, but doing the same twice changes nothing for a guest or a
    /// fault.
    fn add_latent(&mut self, cause: LatentCause, must: bool) {
        let known = self
            .latent
            .iter_mut()
            .find(|latent| latent.cause == cause && !matches!(cause, LatentCause::Command(_)));
        match known {
            Some(latent) => latent.must |= must,
            None => self.latent.push(Latent { cause, must }),
        }
    }

    /// Whether everything that `other` could still do is possible here too: what may happen need not.
    fn covers(&self, other: &Self) -> bool {
        let mut extra = self.latent.clone();
        let shared = other.latent.iter().all(|latent| {
            let found = extra.iter().position(|own| own == latent);
            found.map(|index| extra.swap_remove(index)).is_some()
        });
        shared
            && extra.iter().all(|latent| !latent.must)
            && self.run == other.run
            && self.lost == other.lost
            && self.exiting == other.exiting
            && self.blind == other.blind
            && self.pending == other.pending
            && self.unanswered.len() == other.unanswered.len()
            && other.unanswered.iter().all(|(id, answer)| {
                self.unanswered
                    .get(id)
                    .is_some_and(|own| own.covers(answer))
            })
            && self.unannounced == other.unannounced
    }

    /// Whether the guest executes instructions.
    const fn guest_runs(&self) -> bool {
        matches!(self.run, RunState::Running | RunState::Stopping { .. }) && self.exiting.is_none()
    }

    /// What is still missing, for a message.
    fn debt(&self) -> Option<String> {
        if let Some((id, command)) = self.pending.iter().next() {
            return Some(format!("a reply to {id:?} {command:?}"));
        }
        if let Some((id, answer)) = self.unanswered.iter().next() {
            return Some(format!("the reply {answer:?} to {id:?}"));
        }
        if let Some(causes) = &self.exiting {
            return Some(format!("Exited because of {causes:?}"));
        }
        if self.blind {
            return Some("Observed after a client attached".into());
        }
        if self.lost {
            return Some("Observed or Exited after control was lost".into());
        }
        if let Some(run) = self.unannounced.front() {
            return Some(format!("State({run:?})"));
        }
        let owed = self.latent.iter().find(|latent| {
            latent.must
                && match latent.cause {
                    LatentCause::Guest(_) => self.guest_runs(),
                    _ => !self.has_exited(),
                }
        });
        owed.map(|latent| format!("the effect of {:?}", latent.cause))
    }
}

/// Whether a backend may give this error at all. The rest are mistakes of its own.
fn is_honest(error: &BackendError) -> bool {
    let unknown_effect = matches!(
        error.kind,
        ErrorKind::Indeterminate
            | ErrorKind::Timeout(_)
            | ErrorKind::Native
            | ErrorKind::GuestUnresponsive
    );
    let illegal = matches!(
        error.kind,
        ErrorKind::Rejected(_) | ErrorKind::Protocol | ErrorKind::Bug | ErrorKind::Unknown
    );
    let native_is_explained = error.kind != ErrorKind::Native || error.native.is_some();
    !illegal && native_is_explained && unknown_effect == (error.retry == Retry::AfterProbe)
}

/// Whether anything but the reply could show that the command was obeyed.
const fn has_effect(command: &VmmCommand) -> bool {
    let shuts_down = matches!(
        command,
        VmmCommand::Agent(AgentCommand::Shutdown { .. } | AgentCommand::ShutdownIfUnused)
    );
    command.is_lifecycle() || shuts_down
}

/// What an error says about the effect of the command.
enum Effect {
    None,
    Unknown,
}

/// Follows every state the VMM could be in, given what was sent and seen.
#[derive(Clone, Debug)]
pub struct Checker {
    report: CapReport,
    candidates: Vec<ModelState>,
    commands: BTreeMap<CmdId, VmmCommand>,
    replies: BTreeMap<CmdId, Result<Ack, BackendError>>,
    /// Ids that were sent again after their reply, which must come again unchanged.
    repeated: BTreeSet<CmdId>,
    /// Ids that were sent again and must be refused.
    misused: BTreeSet<CmdId>,
    streams: BTreeSet<StreamId>,
}

impl Checker {
    pub const MAX_CANDIDATES: usize = 16;

    /// For a VMM that was just started and whose guest acts only when told to.
    pub fn new(report: &CapReport) -> Self {
        Self {
            report: report.clone(),
            candidates: vec![ModelState::new()],
            commands: BTreeMap::new(),
            replies: BTreeMap::new(),
            repeated: BTreeSet::new(),
            misused: BTreeSet::new(),
            streams: BTreeSet::new(),
        }
    }

    pub fn relaxations(&self) -> &BTreeSet<Relaxation> {
        &self.report.relaxations
    }

    pub fn candidates(&self) -> &[ModelState] {
        &self.candidates
    }

    /// Tell the checker before the VMM, or it takes the consequences for unexplained.
    pub fn input(&mut self, input: &Input) {
        match input {
            Input::Cmd(id, command) => self.command(*id, command),
            Input::Guest(action) => {
                let must = match action {
                    GuestAction::Poweroff => true,
                    GuestAction::Panic => self.usable(Cap::GuestPanicEvent),
                    GuestAction::Reboot | GuestAction::Hang => false,
                };
                if self.exit_of(*action).is_some() {
                    self.add(&LatentCause::Guest(*action), must);
                }
            }
            Input::Fault(FaultClass::KillController) => self.forget_client(),
            Input::Fault(FaultClass::KillVmm) => self.add(&LatentCause::Kill, true),
            // Nobody has to notice it, for a connection can come back before the next command.
            Input::Fault(FaultClass::ControlDrop) => {}
            Input::Reconnect => {
                for state in &mut self.candidates {
                    state.blind = true;
                }
            }
        }
    }

    fn add(&mut self, cause: &LatentCause, must: bool) {
        for state in &mut self.candidates {
            if !state.has_exited() {
                state.add_latent(cause.clone(), must);
            }
        }
    }

    fn command(&mut self, id: CmdId, command: &VmmCommand) {
        match self.commands.get(&id) {
            Some(known) if known != command => {
                self.misused.insert(id);
            }
            // It can be fetched only once, so nobody can give the same answer again.
            Some(VmmCommand::OpenStream { .. }) if matches!(self.replies.get(&id), Some(Ok(_))) => {
                self.misused.insert(id);
            }
            Some(_) if self.replies.contains_key(&id) => {
                self.repeated.insert(id);
            }
            // The client may have lost the reply together with its connection.
            Some(_) => {
                for state in &mut self.candidates {
                    if !state.pending.contains_key(&id) {
                        let answer = Answer::AnyTo(command.clone());
                        state.unanswered.entry(id).or_insert(answer);
                    }
                }
            }
            None => {
                self.commands.insert(id, command.clone());
                for state in &mut self.candidates {
                    state.pending.insert(id, command.clone());
                }
            }
        }
    }

    /// The controller died: whatever it asked for may still happen, but nobody hears the answers.
    fn forget_client(&mut self) {
        for state in &mut self.candidates {
            let pending = std::mem::take(&mut state.pending).into_values();
            for command in pending.filter(has_effect) {
                state.add_latent(LatentCause::Command(command), false);
            }
            state.unanswered.clear();
            state.unannounced.clear();
        }
        self.repeated.clear();
        self.misused.clear();
        self.streams.clear();
    }

    pub fn observe(&mut self, observation: &Observation) -> Result<(), Violation> {
        let next = match observation {
            Observation::Reply(id, result) => self.reply(*id, result)?,
            Observation::Event(event) => self.event(event)?,
        };
        if next.is_empty() {
            return Err(Violation::Rejected {
                observation: Box::new(observation.clone()),
                candidates: self.candidates.clone(),
            });
        }
        if next.len() > Self::MAX_CANDIDATES {
            return Err(Violation::Inconclusive {
                why: "too many states explain the observations",
            });
        }
        self.candidates = next;
        Ok(())
    }

    /// Fails when something that had to happen has not.
    pub fn settle(&self) -> Result<(), Violation> {
        let debt = |expected| Err(Violation::Undischarged { expected });
        if let Some(id) = self.repeated.first() {
            return debt(format!("the same reply to {id:?} again"));
        }
        if let Some(id) = self.misused.first() {
            return debt(format!("a refusal to use {id:?} again"));
        }
        let debts: Vec<_> = self.candidates.iter().map(ModelState::debt).collect();
        match debts.into_iter().min().flatten() {
            None => Ok(()),
            Some(expected) => debt(expected),
        }
    }

    fn reply(
        &mut self,
        id: CmdId,
        result: &Result<Ack, BackendError>,
    ) -> Result<Vec<ModelState>, Violation> {
        if let Err(error) = result
            && error.kind == ErrorKind::Refused
            && self.misused.remove(&id)
        {
            return Ok(self.candidates.clone());
        }
        if self.repeated.contains(&id) {
            if self.replies.get(&id) != Some(result) {
                return Ok(Vec::new());
            }
            self.repeated.remove(&id);
            return Ok(self.candidates.clone());
        }
        let next = self.explain(|state| {
            let mut state = state.clone();
            if let Some(answer) = state.unanswered.get(&id) {
                let uncertain = result.as_ref().is_err_and(|error| {
                    let ended = state.exiting.is_some() || state.has_exited();
                    match error.kind {
                        ErrorKind::Indeterminate | ErrorKind::Timeout(_) => is_honest(error),
                        ErrorKind::VmmExited(_) => ended && is_honest(error),
                        _ => false,
                    }
                });
                return (uncertain || answer.accepts(result)).then(|| {
                    state.unanswered.remove(&id);
                    state
                });
            }
            let command = state.pending.remove(&id)?;
            match result {
                Err(error) => {
                    let effect = self.error(&state, id, &command, error)?;
                    if matches!(effect, Effect::Unknown) && has_effect(&command) {
                        state.add_latent(LatentCause::Command(command), false);
                    }
                }
                Ok(_) if has_effect(&command) => return None,
                Ok(_) => {
                    let answer = self.obey(&mut state, &command)?;
                    return answer.accepts(result).then_some(state);
                }
            }
            Some(state)
        })?;
        if !next.is_empty() {
            self.replies.insert(id, result.clone());
            if let (Some(VmmCommand::OpenStream { stream, .. }), Ok(_)) =
                (self.commands.get(&id), result)
            {
                self.streams.insert(*stream);
            }
        }
        Ok(next)
    }

    fn event(&mut self, event: &VmmEvent) -> Result<Vec<ModelState>, Violation> {
        if let VmmEvent::StreamClosed { stream, .. } = event
            && !self.streams.remove(stream)
        {
            return Ok(Vec::new());
        }
        self.explain(|state| {
            let mut state = state.clone();
            if state.blind && !matches!(event, VmmEvent::Observed(_)) {
                return None;
            }
            match event {
                VmmEvent::Observed(observed) => self.observed(state, observed),
                // Whoever comes after the end is told that the host had asked for it.
                VmmEvent::Hint(Hint::HostStop { .. }) if state.has_exited() => Some(state),
                VmmEvent::State(_) | VmmEvent::Hint(_) if state.lost || state.has_exited() => None,
                VmmEvent::Hint(_) => Some(state),
                VmmEvent::State(run) => {
                    match state.unannounced.front() {
                        Some(next) if next == run => {
                            state.unannounced.pop_front();
                        }
                        None if state.run == *run => {}
                        _ => return None,
                    }
                    Some(state)
                }
                VmmEvent::Exited { cause } => {
                    let causes = state.exiting.as_ref()?;
                    let legal = causes.contains(&cause.kind())
                        || (state.lost && self.is_unheard(cause, causes));
                    legal.then(|| {
                        state.arrive(&RunState::Exited {
                            cause: cause.clone(),
                        });
                        state
                    })
                }
                VmmEvent::ControlLost { .. } => {
                    if state.has_exited() || state.lost {
                        return None;
                    }
                    state.lost = true;
                    state.unannounced.clear();
                    Some(state)
                }
                VmmEvent::Agent(agent) => {
                    let possible = self.report.caps.contains(&Cap::VsockChannel)
                        && (!state.has_exited() || matches!(agent, AgentEvent::Lost { .. }));
                    possible.then_some(state)
                }
                VmmEvent::Ports(_) => (!state.has_exited()).then_some(state),
                VmmEvent::StreamClosed { .. } | VmmEvent::Unknown => Some(state),
            }
        })
    }

    fn observed(&self, mut state: ModelState, observed: &Observed) -> Option<ModelState> {
        let agrees = match (&observed.run, &state.exiting) {
            (RunState::Exited { cause }, Some(causes)) => {
                causes.contains(&cause.kind()) || self.is_unheard(cause, causes)
            }
            (run, Some(_)) => {
                let quitting = RunState::Stopping {
                    mode: StopMode::Quit,
                };
                *run == quitting && state.run == quitting
            }
            (RunState::Unknown, None) => state.lost,
            (run, None) => state.run == *run,
        };
        if !agrees || !observed.caps.is_subset(&self.report.caps) {
            return None;
        }
        state.blind = false;
        state.arrive(&observed.run);
        let probes: Vec<_> = state
            .pending
            .iter()
            .filter(|(_, command)| **command == VmmCommand::Probe)
            .map(|(id, _)| *id)
            .collect();
        for id in probes {
            state.pending.remove(&id);
            state.unanswered.insert(id, Answer::Done);
        }
        Some(state)
    }

    /// Every state that explains an observation, after as few effects as possible: an effect that
    /// the observation does not need can still come later.
    fn explain(
        &self,
        explains: impl Fn(&ModelState) -> Option<ModelState>,
    ) -> Result<Vec<ModelState>, Violation> {
        const MAX_EXPLORED: usize = 1024;
        let mut found: Vec<ModelState> = Vec::new();
        let mut seen = self.candidates.clone();
        let mut next = 0;
        while let Some(state) = seen.get(next).cloned() {
            next += 1;
            if let Some(explained) = explains(&state) {
                if !found.iter().any(|known| known.covers(&explained)) {
                    found.retain(|known| !explained.covers(known));
                    found.push(explained);
                }
                continue;
            }
            for after in self.effects(&state) {
                if !seen.iter().any(|known| known.covers(&after)) {
                    seen.push(after);
                }
            }
            if seen.len() > MAX_EXPLORED {
                return Err(Violation::Inconclusive {
                    why: "too much happens at the same time",
                });
            }
        }
        // What another state can still become does not need a place of its own.
        let later: Vec<_> = found.iter().flat_map(|state| self.effects(state)).collect();
        found.retain(|state| !later.iter().any(|after| after.covers(state)));
        Ok(found)
    }

    /// Every state that is one effect away.
    fn effects(&self, state: &ModelState) -> Vec<ModelState> {
        let mut after = Vec::new();
        // Commands that change the state take turns, and only quitting may cut in.
        let quit = VmmCommand::Stop(StopMode::Quit);
        let mut running = state.unanswered.keys().map(|id| self.commands.get(id));
        let occupied = running.any(|command| {
            command.is_some_and(|command| command.is_lifecycle() && *command != quit)
        });
        for (id, command) in &state.pending {
            let waits = occupied && command.is_lifecycle() && *command != quit;
            if waits || !has_effect(command) {
                continue;
            }
            let mut next = state.clone();
            next.pending.remove(id);
            if let Some(answer) = self.obey(&mut next, command) {
                next.unanswered.insert(*id, answer);
                after.push(next);
            }
        }
        for (index, latent) in state.latent.iter().enumerate() {
            let mut next = state.clone();
            next.latent.remove(index);
            let happens = match &latent.cause {
                LatentCause::Guest(action) => {
                    let cause = self.exit_of(*action).filter(|_| state.guest_runs());
                    if let Some(cause) = cause {
                        // A guest that obeys the power button may be reported as either.
                        let asked = matches!(state.run, RunState::Stopping { .. })
                            && *action == GuestAction::Poweroff;
                        next.exit(
                            [Some(cause), asked.then_some(StopCauseKind::HostRequested)]
                                .into_iter()
                                .flatten()
                                .collect::<BTreeSet<_>>(),
                        );
                    }
                    cause.is_some()
                }
                LatentCause::Kill if state.exiting.is_none() => {
                    next.exit([StopCauseKind::Killed, StopCauseKind::VmmCrashed]);
                    true
                }
                LatentCause::Kill => false,
                LatentCause::Command(command) => self.obey(&mut next, command).is_some(),
            };
            if happens {
                after.push(next);
            }
        }
        after
    }

    /// Lets a command take effect. `None` when it cannot succeed in this state.
    fn obey(&self, state: &mut ModelState, command: &VmmCommand) -> Option<Answer> {
        if command.needs().is_some_and(|cap| !self.usable(cap)) {
            return None;
        }
        match state.run.verdict(command) {
            // Whether the VMM ended before or after the command makes no difference to anybody.
            Verdict::NoChange if state.has_exited() => return Some(Answer::DoneOrNoChange),
            Verdict::NoChange => return Some(Answer::NoChange),
            Verdict::Conflict { .. } | Verdict::Wait => return None,
            Verdict::Run => {}
        }
        match command {
            VmmCommand::Stop(StopMode::Quit) => {
                // Nobody has to announce this state: the exit follows at once.
                state.run = RunState::Stopping {
                    mode: StopMode::Quit,
                };
                if state.exiting.is_none() {
                    state.exit([StopCauseKind::HostRequested]);
                }
                return Some(Answer::Done);
            }
            // A VMM on its way out changes no more, but may still answer.
            _ if state.exiting.is_some() && has_effect(command) => return None,
            // Only an `Observed` event answers it.
            VmmCommand::Probe | VmmCommand::Stop(StopMode::Unknown) | VmmCommand::Unknown => {
                return None;
            }
            VmmCommand::Stop(StopMode::Acpi)
            | VmmCommand::Agent(
                AgentCommand::Shutdown { reboot: false } | AgentCommand::ShutdownIfUnused,
            ) => {
                state.add_latent(LatentCause::Guest(GuestAction::Poweroff), false);
            }
            VmmCommand::Reset => {
                // A guest that starts over forgets what it was about to do.
                for latent in &mut state.latent {
                    latent.must &= !matches!(latent.cause, LatentCause::Guest(_));
                }
            }
            VmmCommand::Agent(AgentCommand::Shutdown { reboot: true }) => {
                state.add_latent(LatentCause::Guest(GuestAction::Reboot), false);
            }
            _ => {}
        }
        if let Some(run) = state.run.after(command) {
            state.enter(run);
        }
        Some(Answer::to(command))
    }

    /// What the VMM ends of when the guest does this. `None`: the VMM goes on.
    fn exit_of(&self, action: GuestAction) -> Option<StopCauseKind> {
        let relaxed = |relaxation| self.report.relaxations.contains(&relaxation);
        match action {
            GuestAction::Poweroff => Some(StopCauseKind::GuestPoweroff),
            GuestAction::Reboot if !self.usable(Cap::Reset) => Some(StopCauseKind::GuestReset),
            GuestAction::Panic if self.usable(Cap::GuestPanicEvent) => {
                Some(StopCauseKind::GuestPanic)
            }
            GuestAction::Panic if relaxed(Relaxation::PanicIndistinguishable) => {
                Some(StopCauseKind::Indistinguishable)
            }
            GuestAction::Reboot | GuestAction::Panic | GuestAction::Hang => None,
        }
    }

    /// Whether a backend that missed the VMM's last words may give this answer.
    fn is_unheard(&self, cause: &StopCause, causes: &BTreeSet<StopCauseKind>) -> bool {
        let relaxed = self.relaxations().contains(&Relaxation::UnheardExit);
        matches!(cause, StopCause::Indistinguishable(kinds)
            if relaxed && !kinds.is_disjoint(causes))
    }

    fn usable(&self, cap: Cap) -> bool {
        self.report.caps.contains(&cap) && !self.report.unavailable.contains_key(&cap)
    }

    /// Whether the error is a legal answer to the command in this state.
    fn error(
        &self,
        state: &ModelState,
        id: CmdId,
        command: &VmmCommand,
        error: &BackendError,
    ) -> Option<Effect> {
        if !is_honest(error) {
            return None;
        }
        let cut_off = state.blind || state.lost || state.exiting.is_some();
        let legal = match &error.kind {
            ErrorKind::Unsupported(cap) => command.needs() == Some(*cap) && !self.usable(*cap),
            ErrorKind::Unavailable { cap, .. } => {
                command.needs() == Some(*cap) && self.report.unavailable.contains_key(cap)
            }
            ErrorKind::Conflict {
                state: class,
                valid_in,
            } => {
                let expected = Verdict::Conflict {
                    valid_in: valid_in.clone(),
                };
                !state.lost && *class == state.run.class() && state.run.verdict(command) == expected
            }
            ErrorKind::Busy { cmd } => {
                let other = self.commands.get(cmd);
                // One that was given up may still be running.
                let over = self.replies.get(cmd).is_some_and(|reply| {
                    let error = reply.as_ref().err();
                    error.is_none_or(|error| error.retry != Retry::AfterProbe)
                });
                *cmd != id
                    && !over
                    && command.is_lifecycle()
                    && other.is_some_and(VmmCommand::is_lifecycle)
            }
            ErrorKind::ResourceExhausted(_) => {
                matches!(command, VmmCommand::OpenStream { .. })
                    || state.pending.len() + state.unanswered.len() >= MAX_PENDING
            }
            ErrorKind::ControlLost => cut_off,
            ErrorKind::VmmExited(_) => cut_off || state.has_exited(),
            ErrorKind::GuestUnresponsive => command.is_for_agent(),
            ErrorKind::AgentRefused(_) => command.is_for_agent(),
            ErrorKind::Refused => match command {
                VmmCommand::Unknown
                | VmmCommand::Stop(StopMode::Unknown)
                | VmmCommand::Agent(_)
                // The VM may have no such disk.
                | VmmCommand::GrowDisk { .. } => true,
                VmmCommand::OpenStream { stream, kind } => {
                    self.streams.contains(stream) || !matches!(kind, StreamKind::Serial { .. })
                }
                _ => false,
            },
            ErrorKind::Indeterminate | ErrorKind::Timeout(_) | ErrorKind::Native => true,
            _ => false,
        };
        legal.then_some(if error.retry == Retry::AfterProbe {
            Effect::Unknown
        } else {
            Effect::None
        })
    }
}

/// Checks a recorded stream of one VMM process: epochs and sequence numbers without gaps, `Observed`
/// first and after every loss of control, and no life after the exit.
pub fn validate(log: &[(Epoch, u64, VmmEvent)]) -> Result<(), Violation> {
    let mut last: Option<(Epoch, u64)> = None;
    let (mut blind, mut exited, mut announced) = (true, false, false);
    for (index, (epoch, seq, event)) in log.iter().enumerate() {
        let check = |legal: bool, why| {
            if legal {
                Ok(())
            } else {
                Err(Violation::Log { index, why })
            }
        };
        let expected = match last {
            Some((current, seq)) if current == *epoch => seq + 1,
            Some((current, _)) => {
                check(*epoch > current, "an epoch came back")?;
                1
            }
            None => 1,
        };
        check(*seq == expected, "a sequence number is missing or repeated")?;
        last = Some((*epoch, *seq));
        if *seq == 1 {
            blind = true;
        }
        let class = match event {
            VmmEvent::Observed(observed) => Some(observed.run.class()),
            VmmEvent::State(run) => Some(run.class()),
            _ => None,
        };
        check(
            !exited || class.is_none_or(|class| class == RunClass::Exited),
            "the VMM came back after its exit",
        )?;
        match event {
            VmmEvent::Observed(_) => blind = class == Some(RunClass::Unknown),
            VmmEvent::Exited { .. } => {
                check(!announced, "a second exit")?;
                check(
                    *seq != 1,
                    "the first event of an epoch is not an observation",
                )?;
                (announced, blind) = (true, false);
            }
            VmmEvent::State(_) => check(!blind, "a state before the observation")?,
            VmmEvent::ControlLost { .. } => {
                check(!blind && !exited, "control was lost twice")?;
                blind = true;
            }
            _ => check(
                *seq != 1,
                "the first event of an epoch is not an observation",
            )?,
        }
        exited |= announced || class == Some(RunClass::Exited);
    }
    Ok(())
}
