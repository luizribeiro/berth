use std::collections::{BTreeMap, VecDeque};

use berth_lower::{Lower, RuntimeView};
use berth_types::Millis;
use berth_vmm_proto::{
    Ack, BackendError, CloseReason, CmdId, ExitInfo, Hint, Observed, RunClass, RunState, StopCause,
    StopMode, StreamKind, VmmCommand, VmmEvent,
};

use crate::{ChannelId, Codec, In, NativeIn, Out, StreamRecipe, TimerId, Translate};

type NativeOf<R> = <<R as Rpc>::Codec as Codec>::In;
type RequestOf<R> = <<R as Rpc>::Codec as Codec>::Out;
type Outs<R> = Vec<Out<RequestOf<R>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventSource {
    /// A connection of their own. While it is down, those on the control channel count.
    Channel(ChannelId),
    /// The VMM sends none, so its state is compared this often.
    Poll { every: Millis },
    /// Between the replies on the control channel.
    InBand,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Correlation {
    /// With the serial number that [`Rpc::stamp`] put into the request, if the protocol has one.
    Reply(Option<u64>),
    Event,
    Greeting,
}

/// What a native event means.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Signal {
    Hint(Hint),
    /// Not which state: the event may be older than what is known, so the translator asks.
    StateChanged,
}

/// A backend whose VMM answers requests, in order. [`RpcTranslator`] adds correlation, polling and
/// deadlines.
pub trait Rpc: Sized + 'static {
    type L: Lower;
    type Codec: Codec;
    const EVENTS: EventSource;
    /// A VMM that takes longer for an answer counts as lost.
    const REPLY_TIMEOUT: Millis = Millis(10_000);

    fn attach(plan: &<Self::L as Lower>::Native, runtime: &RuntimeView) -> Self;
    fn correlate(msg: &NativeOf<Self>) -> Correlation;
    /// Puts a serial number into a request whose protocol has room for one.
    fn stamp(_request: &mut RequestOf<Self>, _serial: u64) {}
    /// Sent first on every connection.
    fn handshake(&self) -> Vec<RequestOf<Self>>;
    /// Queries whose replies build an [`Observed`].
    fn observe(&self) -> Vec<RequestOf<Self>>;
    fn fold_observed(&self, replies: &[NativeOf<Self>]) -> Result<Observed, BackendError>;
    /// The requests for a command that changes the state, or for `QueryStats`.
    fn command(&mut self, cmd: &VmmCommand) -> Result<Vec<RequestOf<Self>>, BackendError>;
    /// Called with the replies to the requests of the last round.
    fn complete(
        &mut self,
        cmd: &VmmCommand,
        replies: &[NativeOf<Self>],
    ) -> Result<Completion<Self>, BackendError>;
    fn stream(&self, kind: &StreamKind) -> Result<StreamRecipe, BackendError>;
    fn event(&mut self, msg: &NativeOf<Self>) -> Option<Signal>;
    /// For polled backends: the hints that explain the change.
    fn diff(&mut self, _before: &Observed, _now: &Observed) -> Vec<Hint> {
        Vec::new()
    }
    fn stop_cause(exit: &ExitInfo, hints: &[Hint]) -> StopCause {
        exit.explain(hints)
    }
}

/// A reply is often not completion: `quit` is answered before the VMM ends.
pub enum Completion<R: Rpc> {
    Done(Ack),
    /// Answers `then` once the condition holds. The command is never sent again.
    Await {
        until: Condition,
        within: Millis,
        then: Ack,
    },
    /// Sends more and calls [`Rpc::complete`] again.
    Then(Vec<RequestOf<R>>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Condition {
    Run(RunClass),
    ControlClosed,
}

const WAKE: TimerId = TimerId(0);
const FIRST_BACKOFF: Millis = Millis(100);
const MAX_BACKOFF: Millis = Millis(5_000);
/// How often the state is read while a command waits for one, or while events cannot arrive.
const RECHECK: Millis = Millis(500);
const MAX_ROUNDS: u32 = 8;
const MAX_HELD_HINTS: usize = 64;

/// Implements [`Translate`] for every [`Rpc`] backend.
pub struct RpcTranslator<R: Rpc> {
    rpc: R,
    control: Link,
    events: Link,
    serial: u64,
    /// Requests without a reply yet, in the order they were sent.
    in_flight: VecDeque<Flight<R>>,
    commands: BTreeMap<CmdId, Active>,
    /// `None` until the VMM has told its state on the current connection.
    observed: Option<Observed>,
    /// The VMM does not know that somebody pressed its power button.
    stopping: Option<StopMode>,
    /// Probes that the next observation answers.
    probes: Vec<CmdId>,
    observe_again: bool,
    observe_at: Option<Millis>,
    /// Came before the first observation, which has to come first.
    held_hints: Vec<Hint>,
    wake: Option<Millis>,
}

#[derive(Debug, Default)]
struct Link {
    up: bool,
    failures: u32,
}

impl Link {
    fn backoff(&mut self) -> Millis {
        let factor = 1u64 << self.failures.min(16);
        self.failures += 1;
        Millis(FIRST_BACKOFF.0 * factor).min(MAX_BACKOFF)
    }
}

/// Requests that were sent together, and their replies so far.
struct Flight<R: Rpc> {
    channel: ChannelId,
    job: Job,
    first_serial: u64,
    expected: usize,
    replies: Vec<NativeOf<R>>,
    deadline: Millis,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Job {
    Handshake,
    /// With the probes that arrived before the queries were sent.
    Observe(Vec<CmdId>),
    Command(CmdId),
}

struct Active {
    command: VmmCommand,
    rounds: u32,
    waiting: Option<Waiting>,
}

struct Waiting {
    until: Condition,
    deadline: Millis,
    then: Ack,
}

impl<R: Rpc> RpcTranslator<R> {
    pub fn rpc(&self) -> &R {
        &self.rpc
    }

    pub fn observed(&self) -> Option<&Observed> {
        self.observed.as_ref()
    }

    fn send(
        &mut self,
        now: Millis,
        channel: ChannelId,
        job: Job,
        requests: Vec<RequestOf<R>>,
        out: &mut Outs<R>,
    ) {
        let flight = Flight {
            channel,
            job,
            first_serial: self.serial,
            expected: requests.len(),
            replies: Vec::new(),
            deadline: now.saturating_add(R::REPLY_TIMEOUT),
        };
        for mut msg in requests {
            R::stamp(&mut msg, self.serial);
            self.serial = self.serial.wrapping_add(1);
            out.push(Out::Native { channel, msg });
        }
        if flight.expected == 0 {
            self.land(now, flight, out);
        } else {
            self.in_flight.push_back(flight);
        }
    }

    fn observe(&mut self, now: Millis, out: &mut Outs<R>) {
        self.observe_again = false;
        self.observe_at = None;
        let probes = std::mem::take(&mut self.probes);
        let requests = self.rpc.observe();
        self.send(now, ChannelId::Control, Job::Observe(probes), requests, out);
    }

    /// Reads the state now, or once the queries on their way have been answered: their answers may be
    /// older than the reason to ask.
    fn refresh(&mut self, now: Millis, out: &mut Outs<R>) {
        let observing = |flight: &Flight<R>| matches!(flight.job, Job::Observe(_));
        if self.in_flight.iter().any(observing) {
            self.observe_again = true;
        } else if self.control.up {
            self.observe(now, out);
        }
    }

    fn native(
        &mut self,
        now: Millis,
        channel: ChannelId,
        input: NativeIn<'_, NativeOf<R>>,
        out: &mut Outs<R>,
    ) {
        match input {
            NativeIn::Connected => {
                if self.link(channel).up {
                    self.close(now, channel, &CloseReason::PeerClosed, out);
                }
                self.link(channel).up = true;
                let handshake = self.rpc.handshake();
                self.send(now, channel, Job::Handshake, handshake, out);
                if channel == ChannelId::Control {
                    self.observe(now, out);
                }
            }
            NativeIn::Closed(reason) => self.disconnect(now, channel, &reason, out),
            NativeIn::Msg(_) if !self.link(channel).up => {}
            NativeIn::Msg(msg) => match R::correlate(msg) {
                Correlation::Greeting => {}
                Correlation::Event => self.event(now, channel, msg, out),
                Correlation::Reply(serial) => self.reply(now, channel, serial, msg, out),
            },
        }
    }

    const fn link(&mut self, channel: ChannelId) -> &mut Link {
        match channel {
            ChannelId::Control => &mut self.control,
            ChannelId::Events => &mut self.events,
        }
    }

    fn event(&mut self, now: Millis, channel: ChannelId, msg: &NativeOf<R>, out: &mut Outs<R>) {
        // The VMM may send every event to every connection.
        if matches!(R::EVENTS, EventSource::Channel(source) if source != channel) && self.events.up
        {
            return;
        }
        match self.rpc.event(msg) {
            None => {}
            Some(Signal::StateChanged) => self.refresh(now, out),
            Some(Signal::Hint(hint)) if self.observed.is_some() => {
                out.push(Out::Event(VmmEvent::Hint(hint)));
            }
            Some(Signal::Hint(hint)) if self.held_hints.len() < MAX_HELD_HINTS => {
                self.held_hints.push(hint);
            }
            Some(Signal::Hint(_)) => {}
        }
    }

    fn reply(
        &mut self,
        now: Millis,
        channel: ChannelId,
        serial: Option<u64>,
        msg: &NativeOf<R>,
        out: &mut Outs<R>,
    ) {
        let next = self
            .in_flight
            .iter_mut()
            .enumerate()
            .find(|(_, flight)| flight.channel == channel);
        let expected = next.filter(|(_, flight)| {
            let next = flight
                .first_serial
                .wrapping_add(flight.replies.len() as u64);
            serial.is_none_or(|serial| serial == next)
        });
        let Some((index, flight)) = expected else {
            let reason = CloseReason::Protocol("a reply to nothing".into());
            return self.disconnect(now, channel, &reason, out);
        };
        flight.replies.push(msg.clone());
        if flight.replies.len() == flight.expected
            && let Some(flight) = self.in_flight.remove(index)
        {
            self.land(now, flight, out);
        }
    }

    /// All replies are there.
    fn land(&mut self, now: Millis, flight: Flight<R>, out: &mut Outs<R>) {
        match flight.job {
            Job::Handshake => {
                if flight.channel == ChannelId::Events {
                    self.events.failures = 0;
                }
            }
            Job::Observe(probes) => match self.rpc.fold_observed(&flight.replies) {
                Ok(observed) => self.learn(now, observed, probes, out),
                Err(error) => {
                    self.probes.extend(probes);
                    let reason = CloseReason::Protocol(error.message);
                    self.disconnect(now, ChannelId::Control, &reason, out);
                }
            },
            Job::Command(id) => self.advance(now, id, &flight.replies, out),
        }
    }

    fn learn(
        &mut self,
        now: Millis,
        mut observed: Observed,
        probes: Vec<CmdId>,
        out: &mut Outs<R>,
    ) {
        if let (RunState::Running, Some(mode)) = (&observed.run, self.stopping) {
            observed.run = RunState::Stopping { mode };
        }
        self.control.failures = 0;
        let before = self.observed.replace(observed.clone());
        let hints = match &before {
            Some(before) => self.rpc.diff(before, &observed),
            None => Vec::new(),
        };
        let changed = before.as_ref().map(|before| &before.run) != Some(&observed.run);
        if before.is_none() || !probes.is_empty() {
            out.push(Out::Event(VmmEvent::Observed(observed)));
        } else if changed {
            out.push(Out::Event(VmmEvent::State(observed.run)));
        }
        let held = std::mem::take(&mut self.held_hints);
        out.extend(
            held.into_iter()
                .chain(hints)
                .map(|hint| Out::Event(VmmEvent::Hint(hint))),
        );
        out.extend(probes.into_iter().map(|id| Out::Ack(id, Ok(Ack::Done))));
        self.settle_waits(out);
        if self.observe_again {
            self.observe(now, out);
        }
    }

    fn set_run(&mut self, run: RunState, out: &mut Outs<R>) {
        self.stopping = match run {
            RunState::Stopping { mode } => Some(mode),
            _ => None,
        };
        if let Some(observed) = &mut self.observed
            && observed.run != run
        {
            observed.run = run.clone();
            out.push(Out::Event(VmmEvent::State(run)));
        }
    }

    fn command(&mut self, now: Millis, id: CmdId, command: &VmmCommand, out: &mut Outs<R>) {
        if self.observed.is_none() {
            return out.push(Out::Ack(id, Err(BackendError::control_lost())));
        }
        if *command == VmmCommand::Probe {
            self.probes.push(id);
            return self.refresh(now, out);
        }
        match self.rpc.command(command) {
            Ok(requests) => {
                let active = Active {
                    command: command.clone(),
                    rounds: 0,
                    waiting: None,
                };
                self.commands.insert(id, active);
                self.send(now, ChannelId::Control, Job::Command(id), requests, out);
            }
            Err(error) => out.push(Out::Ack(id, Err(error))),
        }
    }

    fn advance(&mut self, now: Millis, id: CmdId, replies: &[NativeOf<R>], out: &mut Outs<R>) {
        let Some(mut active) = self.commands.remove(&id) else {
            return;
        };
        let completion = match self.rpc.complete(&active.command, replies) {
            Ok(completion) => completion,
            Err(error) => return out.push(Out::Ack(id, Err(error))),
        };
        let next = self
            .observed
            .as_ref()
            .and_then(|observed| observed.run.after(&active.command));
        match completion {
            Completion::Done(ack) => {
                if let Some(run) = next {
                    self.set_run(run, out);
                }
                out.push(Out::Ack(id, Ok(ack)));
                self.settle_waits(out);
            }
            Completion::Await {
                until,
                within,
                then,
            } => {
                if let Some(run @ RunState::Stopping { .. }) = next {
                    self.set_run(run, out);
                }
                active.waiting = Some(Waiting {
                    until,
                    deadline: now.saturating_add(within),
                    then,
                });
                self.commands.insert(id, active);
                self.settle_waits(out);
                if matches!(until, Condition::Run(_)) {
                    self.refresh(now, out);
                }
            }
            Completion::Then(_) if active.rounds == MAX_ROUNDS => {
                let error = BackendError::bug("a command needs too many rounds");
                out.push(Out::Ack(id, Err(error)));
            }
            Completion::Then(requests) => {
                active.rounds += 1;
                self.commands.insert(id, active);
                self.send(now, ChannelId::Control, Job::Command(id), requests, out);
            }
        }
    }

    /// Answers the commands that waited for the state that the VMM is in now.
    fn settle_waits(&mut self, out: &mut Outs<R>) {
        let Some(class) = self.observed.as_ref().map(|observed| observed.run.class()) else {
            return;
        };
        self.answer_waits(Condition::Run(class), out);
    }

    fn answer_waits(&mut self, condition: Condition, out: &mut Outs<R>) {
        let met = |active: &mut Active| {
            let waiting = active.waiting.as_ref();
            waiting.is_some_and(|waiting| waiting.until == condition)
        };
        let done = self.commands.extract_if(.., |_, active| met(active));
        out.extend(done.filter_map(|(id, active)| {
            let waiting = active.waiting?;
            Some(Out::Ack(id, Ok(waiting.then)))
        }));
    }

    fn disconnect(
        &mut self,
        now: Millis,
        channel: ChannelId,
        reason: &CloseReason,
        out: &mut Outs<R>,
    ) {
        self.close(now, channel, reason, out);
        let after = self.link(channel).backoff();
        out.push(Out::Reconnect { channel, after });
    }

    fn close(&mut self, now: Millis, channel: ChannelId, reason: &CloseReason, out: &mut Outs<R>) {
        self.link(channel).up = false;
        let (cut, kept): (Vec<_>, _) = std::mem::take(&mut self.in_flight)
            .into_iter()
            .partition(|flight| flight.channel == channel);
        self.in_flight = kept.into();
        for flight in cut {
            if let Job::Observe(probes) = flight.job {
                self.probes.extend(probes);
            }
        }
        if channel == ChannelId::Events {
            // Whatever happened since the last event has to be found in another way.
            return self.refresh(now, out);
        }
        self.observe_again = false;
        self.observe_at = None;
        self.answer_waits(Condition::ControlClosed, out);
        let probes = std::mem::take(&mut self.probes);
        let cut_off = std::mem::take(&mut self.commands).into_keys().chain(probes);
        out.extend(cut_off.map(|id| {
            let error = BackendError::indeterminate("the VMM went away before it answered");
            Out::Ack(id, Err(error))
        }));
        if self.observed.take().is_some() {
            let reason = reason.clone();
            out.push(Out::Event(VmmEvent::ControlLost { reason }));
        }
    }

    fn wake(&mut self, now: Millis, out: &mut Outs<R>) {
        self.wake = None;
        let late = self.in_flight.iter().find(|flight| flight.deadline <= now);
        if let Some(channel) = late.map(|flight| flight.channel) {
            let reason = CloseReason::Io("no answer in time".into());
            self.disconnect(now, channel, &reason, out);
        }
        let expired = self.commands.extract_if(.., |_, active| {
            let waiting = active.waiting.as_ref();
            waiting.is_some_and(|waiting| waiting.deadline <= now)
        });
        out.extend(
            expired.map(|(id, active)| {
                Out::Ack(id, Err(BackendError::timeout(active.command.phase())))
            }),
        );
        if self.observe_at.is_some_and(|at| at <= now) {
            self.observe_at = None;
            self.refresh(now, out);
        }
    }

    /// How long the state may go unread.
    fn recheck(&self) -> Option<Millis> {
        let waits = self.commands.values().any(|active| {
            let waiting = active.waiting.as_ref();
            waiting.is_some_and(|waiting| matches!(waiting.until, Condition::Run(_)))
        });
        match R::EVENTS {
            _ if waits => Some(RECHECK),
            EventSource::Poll { every } => Some(every),
            EventSource::Channel(_) if !self.events.up => Some(RECHECK),
            _ => None,
        }
    }

    fn schedule(&mut self, now: Millis, out: &mut Outs<R>) {
        self.observe_at = match (self.observed.is_some(), self.recheck()) {
            (true, Some(every)) => {
                let latest = now.saturating_add(every);
                Some(self.observe_at.map_or(latest, |at| at.min(latest)))
            }
            _ => None,
        };
        let replies = self.in_flight.iter().map(|flight| flight.deadline);
        let waits = self.commands.values().filter_map(|active| {
            let waiting = active.waiting.as_ref();
            waiting.map(|waiting| waiting.deadline)
        });
        let next = replies.chain(waits).chain(self.observe_at).min();
        if next == self.wake {
            return;
        }
        self.wake = next;
        out.push(match next {
            Some(at) => Out::Timer { id: WAKE, at },
            None => Out::CancelTimer(WAKE),
        });
    }
}

impl<R: Rpc> Translate for RpcTranslator<R> {
    type L = R::L;
    type Codec = R::Codec;

    fn attach(plan: &<R::L as Lower>::Native, runtime: &RuntimeView) -> Self {
        Self {
            rpc: R::attach(plan, runtime),
            control: Link::default(),
            events: Link::default(),
            serial: 1,
            in_flight: VecDeque::new(),
            commands: BTreeMap::new(),
            observed: None,
            stopping: None,
            probes: Vec::new(),
            observe_again: false,
            observe_at: None,
            held_hints: Vec::new(),
            wake: None,
        }
    }

    fn handle(&mut self, now: Millis, input: In<'_, NativeOf<R>>, out: &mut Outs<R>) {
        match input {
            In::Cmd(id, command) => self.command(now, id, command, out),
            In::Native(channel, input) => self.native(now, channel, input, out),
            In::Timer(_) => self.wake(now, out),
        }
        self.schedule(now, out);
    }

    fn stream(&self, kind: &StreamKind) -> Result<StreamRecipe, BackendError> {
        self.rpc.stream(kind)
    }

    fn stop_cause(exit: &ExitInfo, hints: &[Hint]) -> StopCause {
        R::stop_cause(exit, hints)
    }
}
