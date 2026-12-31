//! Runs the endpoint of one VMM process: everything that happens goes through it, one thing after
//! the other. The hub never waits for a client, the VMM or the guest.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs, io,
    path::Path,
    pin::Pin,
    sync::Arc,
    time::{Duration, SystemTime},
};

use roost_agent_proto::{AGENT_CONTROL_PORT, AGENT_STREAM_PORT};
use roost_host::ctl::read_first;
use roost_hostfx::{Paths, Ring, StartRecord, daemon_uid, read_exit, read_start};
use roost_lower::{NativePlan, RuntimeView, SocketFile};
use roost_translate::{
    ChannelId, CodecIn, CodecOut, Endpoint, EndpointIn, EndpointInfo, EndpointOut, FdToken,
    NativeIn, NativePlanOf, SessionId, StreamRecipe, Translate,
};
use roost_types::{Millis, VmId};
use roost_vmm_proto::{
    Ack, AgentEvent, BackendError, ClientRole, CloseReason, ExitInfo, Fetch, GuestPolicy,
    GuestRefused, Hint, Hosting, PortEvent, StreamId, StreamKind, ToBackend, encode,
};
use rustix::process::geteuid;
use tokio::{
    net::{UnixListener, UnixStream},
    sync::{mpsc, watch},
    task::JoinSet,
    time::{Instant, sleep_until, timeout},
};

use crate::{
    agent::{self, Agent},
    clock::Clock,
    console::{Console, Ended},
    guest::Door,
    hints::HintLog,
    native::{Link, NativeEvent, NativeNotice, Target},
    session::Session,
    sockets::{Offer, VsockPort, offer},
    tasks::Task,
};

const MAX_NOTICES: usize = 256;
/// Even 1,024 rows with all fields at their wire limits must leave room in the
/// controller's 1 MiB/s budget for lifecycle replies and events.
const SAMPLE_INTERVAL: Millis = Millis(750);
/// How often to look at the VM's records. More often once the VMM seems to have ended.
const LOOK: Duration = Duration::from_secs(1);
const LOOK_CLOSER: Duration = Duration::from_millis(50);
const CLOSER_FOR: Duration = Duration::from_secs(10);
/// How long the VMM's last messages may take once it has ended.
const LAST_WORDS: Duration = Duration::from_millis(500);
/// How much later than the control connection the one for events may close.
const LAG: Duration = Duration::from_millis(100);
/// For clients to read the last frames of a run.
const GOODBYE: Duration = Duration::from_secs(1);
/// For a client to say what it wants.
const GREETING: Duration = Duration::from_secs(5);

/// What the parts of the proxy tell the hub.
pub enum Notice {
    /// A client that this account may let in, and its first message.
    Client(UnixStream, BTreeSet<ClientRole>, ToBackend),
    Frame(SessionId, ToBackend),
    Detached(SessionId),
    /// With the serial number of the [`Opening`].
    Opened(StreamId, u64, Result<Offer, BackendError>),
    StreamEnded(StreamId, u64, Ended),
    AgentReply(roost_translate::AgentCall, Result<Ack, BackendError>),
    Agent(AgentEvent),
    GuestConnection(Offer),
    GuestRefused(GuestRefused),
    Hint(Hint),
}

/// What outlives a run of the VM.
pub struct Site {
    pub paths: Paths,
    pub vm: VmId,
    pub control: UnixListener,
    pub guest: Option<UnixListener>,
    pub clock: Clock,
    /// Set once the proxy has to end.
    pub stop: watch::Receiver<bool>,
}

/// Why a hub is done.
#[derive(Debug)]
pub enum End {
    /// The VM was started again. The client connected after that.
    Restarted {
        client: Option<UnixStream>,
    },
    Stopped,
}

/// An input for the endpoint that owns what it speaks of.
enum Input<N> {
    Attached(SessionId, BTreeSet<ClientRole>),
    Frame(SessionId, ToBackend),
    Detached(SessionId),
    Native(ChannelId, NativeEvent<N>),
    Opened(StreamId, Result<Offer, BackendError>),
    StreamEnded(StreamId, Ended),
    AgentReply(roost_translate::AgentCall, Result<Ack, BackendError>),
    Agent(AgentEvent),
    GuestConnection(Offer),
    GuestRefused(GuestRefused),
    Ports(PortEvent),
    Hint(Hint),
    Exited(ExitInfo),
    Tick,
}

struct Stream {
    serial: u64,
    _task: Task,
}

enum Exit {
    None,
    /// Known, but the VMM's last messages, which may explain it, are still to be read.
    Seen {
        exit: ExitInfo,
        until: Instant,
    },
    Reported,
}

type Reply<T> = Pin<Box<dyn Future<Output = CodecIn<T>> + Send>>;
type Dispatch<T> = Box<dyn Fn(CodecOut<T>) -> Reply<T> + Send + Sync>;

pub struct Direct<T: Translate> {
    pub console: Console,
    pub dispatch: Dispatch<T>,
}

pub struct Hub<'a, T: Translate> {
    dispatch: Option<Dispatch<T>>,
    site: &'a Site,
    endpoint: Endpoint<T>,
    start: StartRecord,
    console: Option<Console>,
    console_up: Option<watch::Receiver<bool>>,
    agent: Agent,
    // The control channel serializes requests. Polling a slow agent must not build up
    // a backlog ahead of shutdown or metadata updates, even if callers time out.
    process_sample: Option<roost_translate::AgentCall>,
    next_sample: Millis,
    /// The agent's client starts with the VMM, whose sidecar is up by then.
    agent_requests: Option<mpsc::Receiver<agent::Request>>,
    hints: HintLog,
    /// When somebody last used a forwarded port. `None` until there is a file that says so.
    port_use: Option<SystemTime>,
    policy: watch::Sender<Option<GuestPolicy>>,
    door: Arc<Door>,

    sessions: BTreeMap<SessionId, Session>,
    streams: BTreeMap<StreamId, Stream>,
    links: BTreeMap<ChannelId, Link<CodecOut<T>>>,
    /// The control connection closed. What the VMM said before that on the other one comes first,
    /// because it may be why, and the two sockets are read in any order.
    control_closed: Option<(CloseReason, Instant)>,
    /// What the endpoint has not offered to a client yet.
    fds: BTreeMap<FdToken, Offer>,
    offers: BTreeMap<Fetch, Offer>,
    /// For sessions, streams, links and offers.
    serial: u64,
    exit: Exit,
    look_closer_until: Instant,

    notices: mpsc::Sender<Notice>,
    native: mpsc::Sender<NativeNotice<CodecIn<T>>>,
    tasks: JoinSet<()>,
}

impl<'a, T> Hub<'a, T>
where
    T: Translate,
    T::Codec: Send,
    CodecIn<T>: Send,
    CodecOut<T>: Send,
{
    pub async fn run(
        site: &'a Site,
        plan: &NativePlanOf<T>,
        runtime: RuntimeView,
        start: StartRecord,
        waiting: Option<UnixStream>,
        direct: Option<Direct<T>>,
    ) -> End {
        let (notices, mut inbox) = mpsc::channel(MAX_NOTICES);
        let (native, mut native_inbox) = mpsc::channel(MAX_NOTICES);
        let directory = site.paths.vm_private(&site.vm);
        let hints = HintLog::open(directory.join("hints.json"), start.incarnation);
        let info = EndpointInfo {
            name: concat!("roost-vmm-proxy ", env!("CARGO_PKG_VERSION")).to_owned(),
            hosting: Hosting::PerVmProxy,
        };
        let endpoint = Endpoint::<T>::new(plan, &runtime, info, hints.hints());
        let (agent, agent_requests) = Agent::new();
        let policy = watch::Sender::new(None);
        let door = Door::new(policy.subscribe(), site.clock, notices.clone());
        let mut hub = Self {
            dispatch: None,
            site,
            endpoint,
            start,
            console: None,
            console_up: None,
            agent,
            process_sample: None,
            next_sample: Millis(0),
            agent_requests: Some(agent_requests),
            hints,
            port_use: None,
            policy,
            door: Arc::new(door),
            sessions: BTreeMap::new(),
            streams: BTreeMap::new(),
            links: BTreeMap::new(),
            control_closed: None,
            fds: BTreeMap::new(),
            offers: BTreeMap::new(),
            serial: 0,
            exit: Exit::None,
            look_closer_until: Instant::now(),
            notices,
            native,
            tasks: JoinSet::new(),
        };
        if let Some(direct) = direct {
            hub.console = Some(direct.console);
            hub.dispatch = Some(direct.dispatch);
            hub.feed(Input::Native(ChannelId::Control, NativeEvent::Connected));
            if plan.caps().contains(&roost_caps::Cap::VsockChannel) {
                hub.start_agent();
            }
        } else {
            hub.open_console(plan);
            for channel in [ChannelId::Control, ChannelId::Events] {
                hub.link(channel, Millis(0));
            }
        }
        if let Some(client) = waiting {
            hub.accept(client);
        }
        hub.look();
        let end = hub.serve(&mut inbox, &mut native_inbox).await;
        hub.goodbye().await;
        end
    }

    async fn serve(
        &mut self,
        inbox: &mut mpsc::Receiver<Notice>,
        native: &mut mpsc::Receiver<NativeNotice<CodecIn<T>>>,
    ) -> End {
        let mut stop = self.site.stop.clone();
        let mut stopping = false;
        let mut next_look = Instant::now() + LOOK;
        loop {
            if stopping && !matches!(self.exit, Exit::Seen { .. }) {
                return End::Stopped;
            }
            let alarm = self
                .endpoint
                .poll_timeout()
                .map(|at| self.site.clock.at(at));
            tokio::select! {
                _ = stop.wait_for(|stop| *stop), if !stopping => {
                    stopping = true;
                    self.look();
                }
                () = sleep_until(next_look) => {
                    if self.look() {
                        return End::Restarted { client: None };
                    }
                    next_look = Instant::now() + self.look_again();
                }
                () = until(alarm) => self.feed(Input::Tick),
                () = until(self.control_closed.as_ref().map(|(_, at)| *at)) => {
                    self.report_control_closed();
                }
                client = self.site.control.accept() => match client {
                    Ok((client, _)) => {
                        // It may know already that the VM was started again.
                        if self.look() {
                            return End::Restarted { client: Some(client) };
                        }
                        self.accept(client);
                    }
                    Err(error) => self.cannot_accept(&error).await,
                },
                Some(notice) = inbox.recv() => self.notice(notice),
                Some(notice) = native.recv() => {
                    if self.native_notice(notice) {
                        // This is how the end of a VMM looks from here.
                        self.look_closer_until = Instant::now() + CLOSER_FOR;
                        next_look = Instant::now();
                    }
                }
                guest = accept_guest(self.site.guest.as_ref()) => match guest {
                    Ok((guest, _)) => self.guest(guest),
                    Err(error) => self.cannot_accept(&error).await,
                },
                Some(_) = self.tasks.join_next() => {}
            }
        }
    }

    fn look_again(&self) -> Duration {
        match self.exit {
            Exit::Seen { .. } => LOOK_CLOSER,
            Exit::None if Instant::now() < self.look_closer_until => LOOK_CLOSER,
            _ => LOOK,
        }
    }

    /// Such as when there are too many open descriptors, which takes time to change.
    async fn cannot_accept(&self, error: &io::Error) {
        tracing::warn!(%error, "cannot accept a connection");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    async fn goodbye(mut self) {
        // The next run cannot wait for more, and nobody else says why this one ended.
        if let Exit::Seen { until, .. } = &mut self.exit {
            *until = Instant::now();
            self.report_exit();
        }
        let sessions = std::mem::take(&mut self.sessions);
        let mut goodbyes = JoinSet::new();
        for session in sessions.into_values() {
            goodbyes.spawn(session.finish());
        }
        let _ = timeout(GOODBYE, goodbyes.join_all()).await;
    }

    /// Reads the VM's records. `true` when they are about another run.
    fn look(&mut self) -> bool {
        let Site { paths, vm, .. } = self.site;
        if matches!(self.exit, Exit::None) {
            match read_exit(paths, vm) {
                Ok(Some(exit)) if exit.incarnation == self.start.incarnation => {
                    let exit = ExitInfo {
                        code: exit.code,
                        signal: exit.signal,
                        oom: exit.oom,
                    };
                    let until = Instant::now() + LAST_WORDS;
                    self.exit = Exit::Seen { exit, until };
                }
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "cannot read how the VMM ended"),
            }
        }
        self.report_exit();
        self.look_at_ports();
        match read_start(paths, vm) {
            Ok(Some(start)) => start.incarnation != self.start.incarnation,
            Ok(None) => false,
            Err(error) => {
                tracing::warn!(%error, "cannot read which run of the VM this is");
                false
            }
        }
    }

    fn look_at_ports(&mut self) {
        let Some(time) = last_use(&self.site.paths.vm_port_use(&self.site.vm)) else {
            return;
        };
        match self.port_use.replace(time) {
            None => self.feed(Input::Ports(PortEvent::Watched)),
            // Not only a later one, because the clock of the host can be set back.
            Some(before) if before != time => self.feed(Input::Ports(PortEvent::Used)),
            Some(_) => {}
        }
    }

    fn report_exit(&mut self) {
        let Exit::Seen { exit, until } = self.exit else {
            return;
        };
        let is_quiet = self.links.is_empty() && self.control_closed.is_none();
        if is_quiet || until <= Instant::now() {
            self.report_control_closed();
            tracing::info!(?exit, "the VMM ended");
            self.exit = Exit::Reported;
            self.links.clear();
            self.feed(Input::Exited(exit));
        }
    }

    fn link(&mut self, channel: ChannelId, after: Millis) {
        let socket = match channel {
            ChannelId::Control => SocketFile::Qmp,
            ChannelId::Events => SocketFile::Events,
        };
        self.serial += 1;
        let target = Target {
            channel,
            serial: self.serial,
            socket: self.site.paths.vm_socket(&self.site.vm, socket),
            after,
            console: self.console_up.clone(),
        };
        let link = Link::start::<T::Codec>(target, self.site.clock, self.native.clone());
        self.links.insert(channel, link);
    }

    fn open_console(&mut self, plan: &NativePlanOf<T>) {
        let port = StreamKind::Serial { port: 0, replay: 0 };
        if !plan.caps().contains(&roost_caps::Cap::SerialConsole) {
            return;
        }
        let Ok(StreamRecipe::Connect { socket }) = self.endpoint.translator().stream(&port) else {
            return;
        };
        let directory = self.site.paths.vm_private(&self.site.vm);
        match Ring::open(&directory, self.start.incarnation) {
            Ok(ring) => {
                let socket = self.site.paths.vm_socket(&self.site.vm, socket);
                let up = watch::Sender::new(false);
                self.console_up = Some(up.subscribe());
                let (console, link) = Console::new(socket, ring, up);
                self.tasks.spawn(link);
                self.console = Some(console);
            }
            Err(error) => tracing::error!(%error, "there is no room for the console's output"),
        }
    }

    fn accept(&mut self, client: UnixStream) {
        let uid = match client.peer_cred() {
            Ok(peer) => peer.uid(),
            Err(error) => return tracing::warn!(%error, "a client without an account"),
        };
        let roles = self.roles(uid);
        if roles.is_empty() {
            return tracing::warn!(uid, "refused a client");
        }
        let notices = self.notices.clone();
        self.tasks.spawn(async move {
            let mut client = client;
            // What a newer client says first is no message that this proxy could answer.
            if let Ok(Ok(Some(first))) = timeout(GREETING, read_first(&mut client)).await {
                let _ = notices.send(Notice::Client(client, roles, first)).await;
            }
        });
    }

    fn greet(&mut self, client: UnixStream, roles: BTreeSet<ClientRole>, first: ToBackend) {
        if let ToBackend::Fetch { incarnation, what } = first {
            // The connection closes if there is no such stream, or if it has ended.
            if incarnation == self.start.incarnation
                && let Some(offer) = self.offers.remove(&what)
            {
                let _ = offer.send(client);
            }
            return;
        }
        self.serial += 1;
        let id = SessionId(self.serial);
        let session = Session::start(id, client, self.notices.clone());
        self.sessions.insert(id, session);
        self.feed(Input::Attached(id, roles));
        self.feed(Input::Frame(id, first));
    }

    fn roles(&self, uid: u32) -> BTreeSet<ClientRole> {
        let mut roles = BTreeSet::new();
        match daemon_uid(&self.site.paths) {
            Ok(daemon) if daemon == uid => drop(roles.insert(ClientRole::Controller)),
            Ok(_) => {}
            Err(error) => tracing::error!(%error, "cannot tell which account roostd has"),
        }
        if geteuid().as_raw() == uid {
            roles.insert(ClientRole::Vmctl);
        }
        roles
    }

    fn guest(&mut self, guest: UnixStream) {
        let is_sidecar = guest
            .peer_cred()
            .is_ok_and(|peer| peer.uid() == geteuid().as_raw());
        if is_sidecar && matches!(self.exit, Exit::None) {
            let stranger = self.door.enter();
            self.tasks
                .spawn(Arc::clone(&self.door).serve(guest, stranger));
        }
    }

    fn notice(&mut self, notice: Notice) {
        let input = match notice {
            Notice::Client(client, roles, first) => return self.greet(client, roles, first),
            Notice::Frame(session, frame) => Input::Frame(session, frame),
            Notice::Detached(session) => {
                self.sessions.remove(&session);
                Input::Detached(session)
            }
            Notice::Opened(stream, serial, result) => {
                if !self.is_current(stream, serial) {
                    return;
                }
                if result.is_err() {
                    self.streams.remove(&stream);
                }
                Input::Opened(stream, result)
            }
            Notice::StreamEnded(stream, serial, ended) => {
                if !self.is_current(stream, serial) {
                    return;
                }
                self.streams.remove(&stream);
                Input::StreamEnded(stream, ended)
            }
            Notice::AgentReply(call, result) => {
                if self.process_sample == Some(call) {
                    self.process_sample = None;
                }
                Input::AgentReply(call, result)
            }
            Notice::Agent(event) => Input::Agent(event),
            Notice::GuestConnection(offer) => Input::GuestConnection(offer),
            Notice::GuestRefused(refused) => Input::GuestRefused(refused),
            Notice::Hint(hint) => Input::Hint(hint),
        };
        self.feed(input);
    }

    /// A client that comes back may use the number of an old stream again.
    fn is_current(&self, stream: StreamId, serial: u64) -> bool {
        self.streams
            .get(&stream)
            .is_some_and(|stream| stream.serial == serial)
    }

    /// `true` when the VMM may have ended.
    fn native_notice(&mut self, notice: NativeNotice<CodecIn<T>>) -> bool {
        let NativeNotice {
            channel,
            serial,
            event,
        } = notice;
        if self.dispatch.is_some() {
            self.feed(Input::Native(channel, event));
            return false;
        }
        let link = self.links.get(&channel);
        if link.is_none_or(|link| link.serial != serial) {
            return false;
        }
        let NativeEvent::Closed(reason) = event else {
            self.start_agent();
            self.feed(Input::Native(channel, event));
            return false;
        };
        self.links.remove(&channel);
        if channel == ChannelId::Control && self.links.contains_key(&ChannelId::Events) {
            self.control_closed = Some((reason, Instant::now() + LAG));
        } else {
            self.report_control_closed();
            self.feed(Input::Native(channel, NativeEvent::Closed(reason)));
        }
        self.report_exit();
        matches!(self.exit, Exit::None)
    }

    fn report_control_closed(&mut self) {
        if let Some((reason, _)) = self.control_closed.take() {
            let closed = NativeEvent::Closed(reason);
            self.feed(Input::Native(ChannelId::Control, closed));
        }
    }

    fn start_agent(&mut self) {
        let Some(requests) = self.agent_requests.take() else {
            return;
        };
        if let Ok(port) = self.vsock(AGENT_CONTROL_PORT) {
            let incarnation = self.start.incarnation;
            let notices = self.notices.clone();
            self.tasks.spawn(agent::run(
                port,
                incarnation,
                self.site.clock,
                Arc::clone(&self.door),
                requests,
                notices,
            ));
        }
    }

    fn vsock(&self, port: u32) -> Result<VsockPort, BackendError> {
        match self.endpoint.vsock(port)? {
            StreamRecipe::HybridVsock { socket, port } => Ok(VsockPort {
                socket: self.site.paths.vm_socket(&self.site.vm, socket),
                port,
            }),
            StreamRecipe::Connect { .. } => Err(BackendError::bug("not a way to a vsock port")),
        }
    }

    fn feed(&mut self, input: Input<CodecIn<T>>) {
        let mut inputs = VecDeque::from([input]);
        let mut outputs = Vec::new();
        while let Some(input) = inputs.pop_front() {
            self.handle(input, &mut outputs);
            for output in outputs.drain(..) {
                inputs.extend(self.act(output));
            }
        }
    }

    fn handle(&mut self, input: Input<CodecIn<T>>, out: &mut Vec<EndpointOut<CodecOut<T>>>) {
        let now = self.site.clock.now();
        let native;
        let frame;
        let input = match input {
            Input::Attached(session, roles) => EndpointIn::Attached { session, roles },
            Input::Frame(session, message) => {
                frame = message;
                EndpointIn::Frame(session, &frame)
            }
            Input::Detached(session) => EndpointIn::Detached(session),
            Input::Native(channel, event) => {
                native = event;
                let event = match &native {
                    NativeEvent::Connected => NativeIn::Connected,
                    NativeEvent::Message(message) => NativeIn::Msg(message),
                    NativeEvent::Closed(reason) => NativeIn::Closed(reason.clone()),
                };
                EndpointIn::Native(channel, event)
            }
            Input::Opened(stream, result) => {
                EndpointIn::Opened(stream, result.map(|offer| self.keep(offer)))
            }
            Input::StreamEnded(stream, Ended { reason, lost }) => {
                if lost > 0 {
                    let input = EndpointIn::ConsoleLost {
                        stream,
                        bytes: lost,
                    };
                    self.endpoint.handle(now, input, out);
                }
                EndpointIn::StreamClosed(stream, reason)
            }
            Input::AgentReply(call, result) => EndpointIn::AgentReply(call, result),
            Input::Agent(event) => EndpointIn::Agent(event),
            Input::GuestConnection(offer) => EndpointIn::GuestConnection(self.keep(offer)),
            Input::GuestRefused(refused) => EndpointIn::GuestRefused(refused),
            Input::Ports(event) => EndpointIn::Ports(event),
            Input::Hint(hint) => EndpointIn::Hint(hint),
            Input::Exited(exit) => EndpointIn::Exited(exit),
            Input::Tick => EndpointIn::Tick,
        };
        self.endpoint.handle(now, input, out);
    }

    fn keep(&mut self, offer: Offer) -> FdToken {
        self.serial += 1;
        // They live for one step of the endpoint, so the lower half of the number is enough.
        let token = FdToken(self.serial as u32);
        self.fds.insert(token, offer);
        token
    }

    /// What follows from it at once.
    fn act(&mut self, output: EndpointOut<CodecOut<T>>) -> Option<Input<CodecIn<T>>> {
        match output {
            EndpointOut::Frame {
                session,
                frame,
                fds,
            } => {
                // Before the client can hear of it.
                let offers = fds.iter().filter_map(|fd| self.fds.remove(fd));
                self.offers.retain(|_, offer| !offer.is_closed());
                self.offers.extend(frame.offer().into_iter().zip(offers));
                let client = self.sessions.get(&session)?;
                let sent = match encode(&*frame) {
                    Ok(frame) => client.send(frame),
                    Err(error) => {
                        tracing::error!(%error, "a frame that cannot be sent");
                        false
                    }
                };
                if !sent {
                    self.sessions.remove(&session);
                    return Some(Input::Detached(session));
                }
            }
            EndpointOut::CloseSession(session) => {
                if let Some(session) = self.sessions.remove(&session) {
                    self.tasks.spawn(session.finish());
                }
            }
            EndpointOut::Native { channel, msg } => {
                if let Some(dispatch) = &self.dispatch {
                    let reply = dispatch(msg);
                    let native = self.native.clone();
                    self.tasks.spawn(async move {
                        let _ = native
                            .send(NativeNotice {
                                channel,
                                serial: 0,
                                event: NativeEvent::Message(reply.await),
                            })
                            .await;
                    });
                    return None;
                }
                let sent = self.links.get(&channel).is_none_or(|link| link.send(msg));
                if !sent {
                    self.links.remove(&channel);
                    let reason = CloseReason::TooSlow;
                    return Some(Input::Native(channel, NativeEvent::Closed(reason)));
                }
            }
            EndpointOut::Reconnect { channel, after } => {
                self.links.remove(&channel);
                if self.dispatch.is_none() && matches!(self.exit, Exit::None) {
                    self.link(channel, after);
                }
            }
            EndpointOut::Dial { stream, kind, .. } => return Some(self.attach(stream, &kind)),
            EndpointOut::AgentStream { stream, kind } => self.open_stream(stream, kind),
            EndpointOut::AgentCommand(call, command) => {
                let processes = command == roost_vmm_proto::AgentCommand::Processes;
                if processes
                    && (self.process_sample.is_some() || self.site.clock.now() < self.next_sample)
                {
                    let error = BackendError::exhausted("guest process sample rate");
                    return Some(Input::AgentReply(call, Err(error)));
                }
                if !self.agent.ask(agent::Request { call, command }) {
                    let error = BackendError::guest_unresponsive("the VM is not running yet");
                    return Some(Input::AgentReply(call, Err(error)));
                }
                if processes {
                    self.process_sample = Some(call);
                    self.next_sample = self.site.clock.now().saturating_add(SAMPLE_INTERVAL);
                }
            }
            EndpointOut::CloseStream(stream) => drop(self.streams.remove(&stream)),
            EndpointOut::DropFd(fd) => drop(self.fds.remove(&fd)),
            EndpointOut::GuestPolicy(policy) => {
                self.policy.send_replace(policy);
            }
            EndpointOut::RecordHint(hint) => {
                if let Err(error) = self.hints.append(hint) {
                    tracing::warn!(%error, "cannot record what the VMM said");
                }
            }
        }
        None
    }

    fn attach(&mut self, stream: StreamId, kind: &StreamKind) -> Input<CodecIn<T>> {
        let (StreamKind::Serial { port: 0, replay }, Some(console)) = (kind, &self.console) else {
            let error = BackendError::refused("this VM does not have that console");
            return Input::Opened(stream, Err(error));
        };
        let (offer, offered) = offer();
        let serve = console.attach(*replay, offered);
        let notices = self.notices.clone();
        self.start_stream(stream, async move |serial| {
            let ended = serve.await;
            let _ = notices
                .send(Notice::StreamEnded(stream, serial, ended))
                .await;
        });
        Input::Opened(stream, Ok(offer))
    }

    fn open_stream(&mut self, stream: StreamId, kind: StreamKind) {
        let port = self.vsock(AGENT_STREAM_PORT);
        let notices = self.notices.clone();
        self.start_stream(stream, async move |serial| {
            let (offer, offered) = offer();
            let opened = match port {
                Ok(port) => agent::open(&port, kind, offered).await,
                Err(error) => Err(error),
            };
            let (opened, carry) = match opened {
                Ok(carry) => (Ok(offer), Some(carry)),
                Err(error) => (Err(error), None),
            };
            let _ = notices.send(Notice::Opened(stream, serial, opened)).await;
            if let Some(carry) = carry {
                let reason = carry.await;
                let ended = Ended { reason, lost: 0 };
                let _ = notices
                    .send(Notice::StreamEnded(stream, serial, ended))
                    .await;
            }
        });
    }

    fn start_stream<F>(&mut self, stream: StreamId, task: impl FnOnce(u64) -> F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.serial += 1;
        let stream_task = Stream {
            serial: self.serial,
            _task: Task::spawn(task(self.serial)),
        };
        self.streams.insert(stream, stream_task);
    }
}

/// By the time of a file. The program that notes it there takes nothing else for one, so where there is
/// a link or a FIFO, nobody watches.
pub fn last_use(file: &Path) -> Option<SystemTime> {
    let file = fs::symlink_metadata(file).ok()?;
    file.is_file().then(|| file.modified().ok())?
}

async fn until(alarm: Option<Instant>) {
    match alarm {
        Some(alarm) => sleep_until(alarm).await,
        None => std::future::pending().await,
    }
}

async fn accept_guest(
    listener: Option<&UnixListener>,
) -> io::Result<(UnixStream, tokio::net::unix::SocketAddr)> {
    match listener {
        Some(listener) => listener.accept().await,
        None => std::future::pending().await,
    }
}
