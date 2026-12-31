mod commands;
mod guest;
mod sessions;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use roost_caps::{BackendId, Cap, CapSet};
use roost_lower::{Lower, NativePlan, RuntimeView};
use roost_types::{Blake3, Epoch, Millis};
use roost_vmm_proto::{
    Ack, AgentCommand, AgentEvent, BackendError, ClientRole, CloseReason, CmdId, ExitInfo,
    FromBackend, GuestPolicy, GuestRefusal, GuestRefused, Hint, Hosting, Observed, PortEvent,
    RunState, StreamId, StreamKind, ToBackend, VmmCommand, VmmEvent,
};

use commands::quits;

use crate::{
    ChannelId, CodecIn, CodecOut, In, NativeIn, NativePlanOf, Out, StreamRecipe, TimerId, Translate,
};

/// An open stream that the shell holds until its client fetches it; the core only passes the token
/// around.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FdToken(pub u32);

/// A client's connection. The shell never uses a number twice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(pub u64);

/// A request to the guest's agent that waits for [`EndpointIn::AgentReply`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AgentCall(u64);

#[derive(Debug)]
pub enum EndpointIn<'a, N> {
    /// `roles` is what the peer's uid allows.
    Attached {
        session: SessionId,
        roles: BTreeSet<ClientRole>,
    },
    Detached(SessionId),
    Frame(SessionId, &'a ToBackend),
    Native(ChannelId, NativeIn<'a, N>),
    /// The answer to [`EndpointOut::Dial`] and [`EndpointOut::AgentStream`].
    Opened(StreamId, Result<FdToken, BackendError>),
    /// An open stream ended by itself.
    StreamClosed(StreamId, CloseReason),
    /// Serial output dropped because the stream's reader was too slow.
    ConsoleLost {
        stream: StreamId,
        bytes: u64,
    },
    AgentReply(AgentCall, Result<Ack, BackendError>),
    Agent(AgentEvent),
    Ports(PortEvent),
    /// A connection from the guest that passed the filter.
    GuestConnection(FdToken),
    GuestRefused(GuestRefused),
    /// Something that the shell saw itself, such as the end of a sidecar.
    Hint(Hint),
    /// The VMM's process ended.
    Exited(ExitInfo),
    /// The time that [`Endpoint::poll_timeout`] named has come.
    Tick,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EndpointOut<N> {
    Frame {
        session: SessionId,
        frame: Box<FromBackend>,
        /// What the frame offers, see [`FromBackend::offer`].
        fds: Vec<FdToken>,
    },
    /// After everything sent to it so far.
    CloseSession(SessionId),
    Native {
        channel: ChannelId,
        msg: N,
    },
    /// Drop the connection if there still is one, and dial again.
    Reconnect {
        channel: ChannelId,
        after: Millis,
    },
    /// Open a serial console.
    Dial {
        stream: StreamId,
        kind: StreamKind,
        recipe: StreamRecipe,
    },
    /// Open an exec or connect stream through the guest's agent.
    AgentStream {
        stream: StreamId,
        kind: StreamKind,
    },
    AgentCommand(AgentCall, AgentCommand),
    /// Also ends an attempt to open it.
    CloseStream(StreamId),
    DropFd(FdToken),
    /// What to do with the guest's requests. `None`: refuse them all.
    GuestPolicy(Option<GuestPolicy>),
    /// Appended to the VM's hint log, so the stop cause survives without roostd.
    RecordHint(Hint),
}

/// What an endpoint says about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointInfo {
    /// The program and its version, for people.
    pub name: String,
    pub hosting: Hosting,
}

/// Longer than a client needs to learn that its connection broke.
const GREETING_TIMEOUT: Millis = Millis(5_000);
const MAX_SESSIONS: usize = 8;
const MAX_STREAMS: usize = 64;
const MAX_HINTS: usize = 64;
/// Older replies are forgotten; a client never repeats a command that old.
const MAX_REPLIES: usize = 1024;
const MAX_TIMEOUT: Millis = Millis(60 * 60 * 1000);
const REFUSAL_INTERVAL: Millis = Millis(1_000);

/// Each client counts for itself.
type CommandKey = (ClientRole, CmdId);

/// The protocol rules of the control socket, written once for every backend: handshake, repeated
/// commands, epochs and sequence numbers, `Observed` first, one `Exited`, streams and time limits.
pub struct Endpoint<T: Translate> {
    translator: T,
    runtime: RuntimeView,
    info: EndpointInfo,
    backend: BackendId,
    caps: CapSet,

    sessions: BTreeMap<SessionId, Session>,
    epoch: Epoch,
    /// Kept up to date with every `State`. `None` while the VMM cannot be reached.
    observed: Option<Observed>,
    exit: Option<ExitInfo>,

    commands: BTreeMap<CommandKey, Command>,
    /// Wait for the VMM's state, in the order they came.
    held: VecDeque<CommandKey>,
    replies: BTreeMap<CommandKey, Remembered>,
    replied: VecDeque<CommandKey>,
    /// The numbers that the translator and the shell know a running command by.
    running: BTreeMap<u64, CommandKey>,
    next_run: u64,
    /// Commands that change the state and that the translator has not answered. Their clients may have
    /// given up on them.
    changing: BTreeMap<u64, Change>,

    streams: BTreeMap<StreamId, Stream>,
    hints: VecDeque<Hint>,
    /// What a new session hears about the agent: its state, and what it reported in it.
    agent: Vec<AgentEvent>,
    /// Whether somebody does, which a new session hears as well.
    watches_ports: bool,
    /// Whether somebody has used one. Only a new session hears of what was before it.
    used_ports: bool,
    policy: Option<GuestPolicy>,
    next_guest: u64,
    refusals: BTreeMap<GuestRefusal, Refusals>,
    timers: BTreeMap<TimerId, Millis>,
    /// What the translator said and nobody looked at yet.
    said: VecDeque<Out<CodecOut<T>>>,
}

enum Session {
    Greeting {
        roles: BTreeSet<ClientRole>,
        deadline: Millis,
    },
    Open {
        role: ClientRole,
        epoch: Epoch,
        seq: u64,
        /// Has got an `Observed`, which comes first in every epoch.
        informed: bool,
        /// The last `Observed` still holds.
        synced: bool,
    },
}

struct Command {
    session: SessionId,
    command: VmmCommand,
    fingerprint: Blake3,
    deadline: Millis,
    /// `None` while the command is held.
    run: Option<u64>,
}

struct Change {
    id: CmdId,
    quits: bool,
}

struct Remembered {
    fingerprint: Blake3,
    result: Result<Ack, BackendError>,
}

struct Stream {
    session: SessionId,
    /// The command that is opening it.
    opening: Option<CommandKey>,
    lost_bytes: u64,
}

#[derive(Default)]
struct Refusals {
    waiting: Option<GuestRefused>,
    next: Millis,
}

type Outs<T> = Vec<EndpointOut<CodecOut<T>>>;

impl<T: Translate> Endpoint<T> {
    /// `hints` are those that an earlier endpoint of this VMM recorded.
    pub fn new(
        plan: &NativePlanOf<T>,
        runtime: &RuntimeView,
        info: EndpointInfo,
        hints: impl IntoIterator<Item = Hint>,
    ) -> Self {
        Self {
            translator: T::attach(plan, runtime),
            runtime: *runtime,
            info,
            backend: T::L::ID
                .parse()
                .unwrap_or_else(|_| panic!("{} is not a backend id", T::L::ID)),
            caps: plan.caps(),
            sessions: BTreeMap::new(),
            epoch: runtime.epoch,
            observed: None,
            exit: None,
            commands: BTreeMap::new(),
            held: VecDeque::new(),
            replies: BTreeMap::new(),
            replied: VecDeque::new(),
            running: BTreeMap::new(),
            next_run: 0,
            changing: BTreeMap::new(),
            streams: BTreeMap::new(),
            hints: hints.into_iter().collect(),
            agent: Vec::new(),
            watches_ports: false,
            used_ports: false,
            policy: None,
            next_guest: 0,
            refusals: BTreeMap::new(),
            timers: BTreeMap::new(),
            said: VecDeque::new(),
        }
    }

    pub const fn translator(&self) -> &T {
        &self.translator
    }

    pub const fn runtime(&self) -> &RuntimeView {
        &self.runtime
    }

    /// `None` while the VMM cannot be reached.
    pub const fn observed(&self) -> Option<&Observed> {
        self.observed.as_ref()
    }

    /// How the shell reaches a vsock port of the guest, for its agent client.
    pub fn vsock(&self, port: u32) -> Result<StreamRecipe, BackendError> {
        if !self.caps.contains(&Cap::VsockChannel) {
            return Err(BackendError::unsupported(Cap::VsockChannel));
        }
        self.translator.stream(&StreamKind::Vsock { port })
    }

    /// When to send [`EndpointIn::Tick`], at the latest.
    pub fn poll_timeout(&self) -> Option<Millis> {
        let greetings = self.sessions.values().filter_map(|session| match session {
            Session::Greeting { deadline, .. } => Some(*deadline),
            Session::Open { .. } => None,
        });
        let commands = self.commands.values().map(|command| command.deadline);
        let refusals = self.refusals.values().filter_map(|refusals| {
            let controlled = self.controller().is_some();
            (controlled && refusals.waiting.is_some()).then_some(refusals.next)
        });
        let timers = self.timers.values().copied();
        greetings
            .chain(commands)
            .chain(refusals)
            .chain(timers)
            .min()
    }

    pub fn handle(&mut self, now: Millis, input: EndpointIn<'_, CodecIn<T>>, out: &mut Outs<T>) {
        match input {
            EndpointIn::Attached { session, roles } => self.attach(now, session, roles, out),
            EndpointIn::Detached(session) => self.detach(session, out),
            EndpointIn::Frame(session, frame) => self.frame(now, session, frame, out),
            EndpointIn::Native(channel, input) => self.tell(now, In::Native(channel, input)),
            EndpointIn::Opened(stream, result) => self.opened(stream, result, out),
            EndpointIn::StreamClosed(stream, reason) => self.stream_closed(stream, reason, out),
            EndpointIn::ConsoleLost { stream, bytes } => {
                if let Some(stream) = self.streams.get_mut(&stream) {
                    stream.lost_bytes = stream.lost_bytes.saturating_add(bytes);
                }
            }
            EndpointIn::AgentReply(AgentCall(run), result) => self.finish(run, result, out),
            EndpointIn::Agent(event) => self.agent(event, out),
            EndpointIn::Ports(event) => self.ports(event, out),
            EndpointIn::GuestConnection(fd) => self.guest_connection(fd, out),
            EndpointIn::GuestRefused(refused) => self.guest_refused(now, refused, out),
            EndpointIn::Hint(hint) => self.hint(hint, out),
            EndpointIn::Exited(exit) => self.exited(exit, out),
            EndpointIn::Tick => self.tick(now, out),
        }
        self.settle(now, out);
    }

    /// Works off what the translator said, then lets one more command go that waited for it.
    fn settle(&mut self, now: Millis, out: &mut Outs<T>) {
        loop {
            while let Some(said) = self.said.pop_front() {
                self.said(now, said, out);
            }
            if *self.state() == RunState::Unknown {
                return;
            }
            let Some(key) = self.held.pop_front() else {
                return;
            };
            self.admit(now, key, out);
        }
    }

    fn state(&self) -> &RunState {
        self.observed
            .as_ref()
            .map_or(&RunState::Unknown, |observed| &observed.run)
    }

    fn tell(&mut self, now: Millis, input: In<'_, CodecIn<T>>) {
        // After the exit there is nobody left to talk to.
        if self.exit.is_none() {
            let mut said = Vec::new();
            self.translator.handle(now, input, &mut said);
            self.said.extend(said);
        }
    }

    fn said(&mut self, now: Millis, said: Out<CodecOut<T>>, out: &mut Outs<T>) {
        match said {
            Out::Ack(CmdId(run), result) => {
                self.changing.remove(&run);
                self.finish(run, result, out);
            }
            Out::Event(VmmEvent::Observed(observed)) => self.learn(observed, out),
            Out::Event(VmmEvent::State(run)) => {
                if let Some(observed) = &mut self.observed {
                    observed.run = run.clone();
                    self.broadcast(&VmmEvent::State(run), out);
                }
            }
            Out::Event(event @ VmmEvent::ControlLost { .. }) => {
                self.broadcast(&event, out);
                self.observed = None;
                for session in self.sessions.values_mut() {
                    if let Session::Open { synced, .. } = session {
                        *synced = false;
                    }
                }
            }
            Out::Event(VmmEvent::Hint(hint)) => self.hint(hint, out),
            Out::Event(event) => self.broadcast(&event, out),
            Out::Native { channel, msg } => out.push(EndpointOut::Native { channel, msg }),
            Out::Timer { id, at } => {
                // A timer that is due already waits for the next tick, so the shell stays in charge.
                self.timers.insert(id, at.max(now));
            }
            Out::CancelTimer(id) => {
                self.timers.remove(&id);
            }
            Out::Reconnect { channel, after } => {
                out.push(EndpointOut::Reconnect { channel, after });
            }
        }
    }

    fn learn(&mut self, mut observed: Observed, out: &mut Outs<T>) {
        observed.incarnation = self.runtime.incarnation;
        observed.caps.clone_from(&self.caps);
        // Control loss invalidates the disk hint even if the controller stayed attached.
        let refresh = self.observed.replace(observed).is_some();
        for session in self.open_sessions() {
            if refresh && self.is_informed(session) {
                if let Some(observed) = self.current() {
                    self.notify(session, VmmEvent::Observed(observed), out);
                }
            } else {
                self.sync(session, out);
            }
        }
    }

    fn record(&mut self, hint: Hint, out: &mut Outs<T>) {
        if self.hints.len() >= MAX_HINTS {
            self.hints.pop_front();
        }
        self.hints.push_back(hint.clone());
        out.push(EndpointOut::RecordHint(hint));
    }

    fn hint(&mut self, hint: Hint, out: &mut Outs<T>) {
        if self.exit.is_none() {
            self.record(hint.clone(), out);
            self.broadcast(&VmmEvent::Hint(hint), out);
        }
    }

    fn agent(&mut self, event: AgentEvent, out: &mut Outs<T>) {
        if self.exit.is_some() || !self.caps.contains(&Cap::VsockChannel) {
            return;
        }
        match &event {
            AgentEvent::Connected { .. } | AgentEvent::Ready { .. } | AgentEvent::Lost { .. } => {
                self.agent = vec![event.clone()];
            }
            AgentEvent::Report(_) => {
                self.agent.truncate(1);
                self.agent.push(event.clone());
            }
            _ => {}
        }
        self.broadcast(&VmmEvent::Agent(event), out);
    }

    fn ports(&mut self, event: PortEvent, out: &mut Outs<T>) {
        if self.exit.is_none() {
            self.watches_ports |= event == PortEvent::Watched;
            self.used_ports |= event == PortEvent::Used;
            self.broadcast(&VmmEvent::Ports(event), out);
        }
    }

    fn exited(&mut self, exit: ExitInfo, out: &mut Outs<T>) {
        if self.exit.is_some() {
            return;
        }
        self.exit = Some(exit);
        self.agent.clear();
        self.watches_ports = false;
        self.used_ports = false;
        self.timers.clear();
        self.changing.clear();
        if self.policy.take().is_some() {
            out.push(EndpointOut::GuestPolicy(None));
        }
        let cause = exit.explain(self.hints.make_contiguous());
        let observed = self
            .observed
            .get_or_insert_with(|| Observed::new(RunState::Unknown, self.runtime.incarnation));
        observed.caps.clone_from(&self.caps);
        observed.run = RunState::Exited {
            cause: cause.clone(),
        };
        for session in self.open_sessions() {
            if self.is_informed(session) {
                let cause = cause.clone();
                self.notify(session, VmmEvent::Exited { cause }, out);
            } else {
                self.sync(session, out);
            }
        }
        // Commands that never started are judged by the new state instead.
        let started: Vec<_> = self.running.values().copied().collect();
        for key in started {
            let entry = self.commands.get(&key);
            if entry.is_some_and(|entry| quits(&entry.command)) {
                self.answer(key, Ok(Ack::Done), out);
            } else {
                self.abandon(key, BackendError::vmm_exited(exit), out);
            }
        }
    }

    fn tick(&mut self, now: Millis, out: &mut Outs<T>) {
        let due: Vec<_> = self
            .timers
            .extract_if(.., |_, at| *at <= now)
            .map(|(id, _)| id)
            .collect();
        for id in due {
            self.tell(now, In::Timer(id));
        }
        // An answer that is ready counts, however late the tick came.
        self.settle(now, out);

        let late = self.commands.iter();
        let late: Vec<_> = late
            .filter(|(_, command)| command.deadline <= now)
            .map(|(key, command)| (*key, command.run.is_some(), command.command.phase()))
            .collect();
        for (key, started, phase) in late {
            let error = if started {
                BackendError::timeout(phase)
            } else {
                BackendError::control_lost()
            };
            self.abandon(key, error, out);
        }
        let silent: Vec<_> = self
            .sessions
            .iter()
            .filter(|(_, session)| {
                matches!(session, Session::Greeting { deadline, .. } if *deadline <= now)
            })
            .map(|(id, _)| *id)
            .collect();
        for session in silent {
            self.close(session, CloseReason::TooSlow, out);
        }
        self.report_refusals(now, out);
    }
}
