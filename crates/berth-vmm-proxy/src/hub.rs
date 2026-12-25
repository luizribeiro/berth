//! Runs the endpoint of one VMM process: everything that happens goes through it, one thing after
//! the other. The hub never waits for a client, the VMM or the guest.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io,
    os::fd::OwnedFd,
    time::Duration,
};

use berth_hostfx::{Paths, StartRecord, daemon_uid, read_exit, read_start};
use berth_lower::{ControlPlan, RuntimeView};
use berth_translate::{
    ChannelId, CodecIn, CodecOut, Endpoint, EndpointIn, EndpointInfo, EndpointOut, FdToken,
    NativeIn, NativePlanOf, SessionId, Translate,
};
use berth_types::{Millis, VmId};
use berth_vmm_proto::{
    Ack, BackendError, ClientRole, CloseReason, ExitInfo, Hosting, StreamId, ToBackend, encode,
};
use rustix::process::geteuid;
use tokio::{
    net::{UnixListener, UnixStream},
    sync::{mpsc, watch},
    task::JoinSet,
    time::{Instant, sleep_until, timeout},
};

use crate::{
    clock::Clock,
    hints::HintLog,
    native::{Link, NativeEvent, NativeNotice, Target},
    session::Session,
};

const MAX_NOTICES: usize = 256;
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

/// What the parts of the proxy tell the hub.
pub enum Notice {
    Frame(SessionId, ToBackend),
    Detached(SessionId),
}

/// What outlives a run of the VM.
pub struct Site {
    pub paths: Paths,
    pub vm: VmId,
    pub control: UnixListener,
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
    Opened(StreamId, Result<OwnedFd, BackendError>),
    AgentReply(berth_translate::AgentCall, Result<Ack, BackendError>),
    Exited(ExitInfo),
    Tick,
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

pub struct Hub<'a, T: Translate> {
    site: &'a Site,
    endpoint: Endpoint<T>,
    start: StartRecord,
    control: ControlPlan,
    hints: HintLog,

    sessions: BTreeMap<SessionId, Session>,
    links: BTreeMap<ChannelId, Link<CodecOut<T>>>,
    /// The control connection closed. What the VMM said before that on the other one comes first,
    /// because it may be why, and the two sockets are read in any order.
    control_closed: Option<(CloseReason, Instant)>,
    fds: BTreeMap<FdToken, OwnedFd>,
    /// For sessions, links and descriptors.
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
        control: ControlPlan,
        runtime: RuntimeView,
        start: StartRecord,
        waiting: Option<UnixStream>,
    ) -> End {
        let (notices, mut inbox) = mpsc::channel(MAX_NOTICES);
        let (native, mut native_inbox) = mpsc::channel(MAX_NOTICES);
        let directory = site.paths.vm_private(&site.vm);
        let hints = HintLog::open(directory.join("hints.json"), start.incarnation);
        let info = EndpointInfo {
            name: concat!("berth-vmm-proxy ", env!("CARGO_PKG_VERSION")).to_owned(),
            hosting: Hosting::PerVmProxy,
        };
        let endpoint = Endpoint::<T>::new(plan, &runtime, info, hints.hints());
        let mut hub = Self {
            site,
            endpoint,
            start,
            control,
            hints,
            sessions: BTreeMap::new(),
            links: BTreeMap::new(),
            control_closed: None,
            fds: BTreeMap::new(),
            serial: 0,
            exit: Exit::None,
            look_closer_until: Instant::now(),
            notices,
            native,
            tasks: JoinSet::new(),
        };
        for channel in hub.channels() {
            hub.link(channel, Millis(0));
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
        match read_start(paths, vm) {
            Ok(Some(start)) => start.incarnation != self.start.incarnation,
            Ok(None) => false,
            Err(error) => {
                tracing::warn!(%error, "cannot read which run of the VM this is");
                false
            }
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

    fn channels(&self) -> Vec<ChannelId> {
        match self.control {
            ControlPlan::Qmp { .. } => vec![ChannelId::Control, ChannelId::Events],
            _ => vec![ChannelId::Control],
        }
    }

    fn link(&mut self, channel: ChannelId, after: Millis) {
        let socket = match (self.control, channel) {
            (
                ControlPlan::Qmp { control, .. } | ControlPlan::Rest { control },
                ChannelId::Control,
            ) => control,
            (ControlPlan::Qmp { events, .. }, ChannelId::Events) => events,
            _ => return,
        };
        self.serial += 1;
        let target = Target {
            channel,
            serial: self.serial,
            socket: self.site.paths.vm_socket(&self.site.vm, socket),
            after,
        };
        let link = Link::start::<T::Codec>(target, self.site.clock, self.native.clone());
        self.links.insert(channel, link);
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
        self.serial += 1;
        let id = SessionId(self.serial);
        let session = Session::start(id, client, self.notices.clone());
        self.sessions.insert(id, session);
        self.feed(Input::Attached(id, roles));
    }

    fn roles(&self, uid: u32) -> BTreeSet<ClientRole> {
        let mut roles = BTreeSet::new();
        match daemon_uid(&self.site.paths) {
            Ok(daemon) if daemon == uid => drop(roles.insert(ClientRole::Controller)),
            Ok(_) => {}
            Err(error) => tracing::error!(%error, "cannot tell which account berthd has"),
        }
        if geteuid().as_raw() == uid {
            roles.insert(ClientRole::Vmctl);
        }
        roles
    }

    fn notice(&mut self, notice: Notice) {
        let input = match notice {
            Notice::Frame(session, frame) => Input::Frame(session, frame),
            Notice::Detached(session) => {
                self.sessions.remove(&session);
                Input::Detached(session)
            }
        };
        self.feed(input);
    }

    /// `true` when the VMM may have ended.
    fn native_notice(&mut self, notice: NativeNotice<CodecIn<T>>) -> bool {
        let NativeNotice {
            channel,
            serial,
            event,
        } = notice;
        let link = self.links.get(&channel);
        if link.is_none_or(|link| link.serial != serial) {
            return false;
        }
        let NativeEvent::Closed(reason) = event else {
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
                EndpointIn::Opened(stream, result.map(|fd| self.keep(fd)))
            }
            Input::AgentReply(call, result) => EndpointIn::AgentReply(call, result),
            Input::Exited(exit) => EndpointIn::Exited(exit),
            Input::Tick => EndpointIn::Tick,
        };
        self.endpoint.handle(now, input, out);
    }

    fn keep(&mut self, fd: OwnedFd) -> FdToken {
        self.serial += 1;
        // They live for one step of the endpoint, so the lower half of the number is enough.
        let token = FdToken(self.serial as u32);
        self.fds.insert(token, fd);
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
                let fds = fds.iter().filter_map(|fd| self.fds.remove(fd)).collect();
                let client = self.sessions.get(&session)?;
                let sent = match encode(&*frame) {
                    Ok(frame) => client.send(frame, fds),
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
                let sent = self.links.get(&channel).is_none_or(|link| link.send(msg));
                if !sent {
                    self.links.remove(&channel);
                    let reason = CloseReason::TooSlow;
                    return Some(Input::Native(channel, NativeEvent::Closed(reason)));
                }
            }
            EndpointOut::Reconnect { channel, after } => {
                self.links.remove(&channel);
                if matches!(self.exit, Exit::None) {
                    self.link(channel, after);
                }
            }
            EndpointOut::Dial { stream, .. } => {
                let error = BackendError::refused("this proxy cannot show the console yet");
                return Some(Input::Opened(stream, Err(error)));
            }
            EndpointOut::AgentStream { stream, .. } => {
                return Some(Input::Opened(stream, Err(no_agent())));
            }
            EndpointOut::AgentCommand(call, _) => {
                return Some(Input::AgentReply(call, Err(no_agent())));
            }
            EndpointOut::CloseStream(_) => {}
            EndpointOut::DropFd(fd) => drop(self.fds.remove(&fd)),
            // Guests have no way to the API yet.
            EndpointOut::GuestPolicy(_) => {}
            EndpointOut::RecordHint(hint) => {
                if let Err(error) = self.hints.append(hint) {
                    tracing::warn!(%error, "cannot record what the VMM said");
                }
            }
        }
        None
    }
}

fn no_agent() -> BackendError {
    BackendError::refused("this proxy cannot speak to the guest's agent yet")
}

async fn until(alarm: Option<Instant>) {
    match alarm {
        Some(alarm) => sleep_until(alarm).await,
        None => std::future::pending().await,
    }
}
