use std::{
    collections::BTreeMap,
    io,
    pin::{Pin, pin},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use roost_hostfx::{HostError, Paths, StartRecord, read_start};
use roost_types::{Epoch, Incarnation, Millis, VmId};
use roost_vmm_proto::{
    Ack, AgentCommand, BackendError, BudgetMeter, ClientRole, CloseReason, CmdId, CmdIds, Decoded,
    EndpointHello, Fetch, FromBackend, GuestBudget, GuestPolicy, GuestRefused, MAX_PENDING, PROTO,
    StreamId, StreamKind, ToBackend, VmmCommand, VmmEvent, encode,
};
use tokio::{
    io::AsyncWriteExt,
    net::UnixStream,
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    task::JoinSet,
    time::{Instant, sleep, sleep_until, timeout},
};

use super::{
    CtlStream, FrameReader, FrameWriter, LinkError,
    fds::Closer,
    link,
    queue::{CtlEvents, EventQueue, Overflow, queue},
};
use crate::{HostEffects, peer};

/// For the whole handshake, and for the proxy to take one frame.
const PATIENCE: Duration = Duration::from_secs(5);
/// How long after its own deadline an endpoint may still answer.
const GRACE: Duration = Duration::from_secs(1);
const FIRST_BACKOFF: Duration = Duration::from_millis(100);
const MAX_BACKOFF: Duration = Duration::from_secs(5);
/// A connection that held this long was a good one.
const STABLE: Duration = Duration::from_secs(10);
/// More than any proxy sends for a guest that misbehaves.
const MESSAGES: GuestBudget = GuestBudget {
    requests_per_second: 500,
    burst: 2000,
    concurrent: 1,
};
/// The same in bytes. A few of the largest frames may come at once.
const BYTES: GuestBudget = GuestBudget {
    requests_per_second: 1 << 20,
    burst: 4 << 20,
    concurrent: 1,
};
/// Connections of one guest that are open at the same time.
const MAX_GUESTS: usize = 32;

#[derive(Debug, thiserror::Error)]
pub enum CtlError {
    #[error("the VM has not been started")]
    NotStarted,
    #[error("the proxy does not serve the current run of the VM")]
    Stale,
    #[error("the proxy hung up: {0:?}")]
    Refused(CloseReason),
    #[error("the proxy speaks another version of the protocol")]
    Version,
    #[error("the proxy broke the protocol: {0}")]
    Protocol(&'static str),
    #[error("the proxy does not answer")]
    Timeout,
    #[error(transparent)]
    Host(#[from] HostError),
    #[error(transparent)]
    Link(#[from] LinkError),
}

impl From<io::Error> for CtlError {
    fn from(error: io::Error) -> Self {
        Self::Link(error.into())
    }
}

#[derive(Debug)]
pub enum CtlEvent {
    Event(VmmEvent),
    /// A connection from the guest that carries one HTTP request.
    Guest(CtlStream),
    Refused(GuestRefused),
    /// The connection to the proxy is gone, and a new one is being made. Says nothing about the VM.
    Lost,
    /// Always followed by an `Observed` event, once the proxy knows the state of the VMM.
    Back(EndpointHello),
}

type Dial = Pin<Box<dyn Future<Output = io::Result<UnixStream>> + Send>>;

/// Where a VM's proxy is found, again after every loss.
pub(super) struct Target {
    pub paths: Paths,
    pub vm: VmId,
    pub role: ClientRole,
    pub dial: Box<dyn Fn() -> Dial + Send + Sync>,
    /// Shared by all connections, so that a proxy gains nothing by breaking them.
    pub closer: Closer,
}

impl Target {
    pub fn at(paths: Paths, vm: VmId, role: ClientRole) -> Self {
        let own = paths.clone();
        Self {
            paths,
            vm,
            role,
            dial: Box::new(move || {
                let paths = own.clone();
                Box::pin(async move { peer::connect_ctl(&paths, &vm).await })
            }),
            closer: Closer::default(),
        }
    }

    async fn connect(&self) -> io::Result<UnixStream> {
        // Any connection can bring more to close.
        self.closer.ready().await;
        (self.dial)().await
    }

    /// Fetches a stream over a connection of its own. It is not known yet whether the proxy still
    /// has it; if not, it hangs up.
    async fn fetch(
        &self,
        incarnation: Incarnation,
        what: Fetch,
        slot: Option<OwnedSemaphorePermit>,
    ) -> Result<CtlStream, CtlError> {
        let fetch = async {
            let mut stream = CtlStream::new(self.connect().await?, self.closer.clone(), slot);
            let first = encode(&ToBackend::Fetch { incarnation, what }).map_err(LinkError::from)?;
            stream.write_all(&first).await?;
            Ok(stream)
        };
        timeout(PATIENCE, fetch)
            .await
            .map_err(|_| CtlError::Timeout)?
    }
}

/// One client of a VM's control socket. Reconnects by itself, and trusts nothing that comes from
/// there, because the proxy runs as the VM's account. Clones share the connection.
#[derive(Clone)]
pub struct CtlClient {
    requests: mpsc::Sender<Request>,
    hello: Arc<Mutex<EndpointHello>>,
}

impl CtlClient {
    /// Returns once the proxy has said hello. Whoever tries again and again uses
    /// [`Self::connect_with`].
    pub async fn connect(
        host: Arc<dyn HostEffects>,
        vm: VmId,
        role: ClientRole,
    ) -> Result<(Self, CtlEvents), CtlError> {
        Self::connect_with(host, vm, role, Closer::default()).await
    }

    /// With the same `closer` for all attempts, a proxy gains nothing by breaking them.
    pub async fn connect_with(
        host: Arc<dyn HostEffects>,
        vm: VmId,
        role: ClientRole,
        closer: Closer,
    ) -> Result<(Self, CtlEvents), CtlError> {
        Self::open(Target {
            paths: host.paths().clone(),
            vm,
            role,
            dial: Box::new(move || {
                let host = Arc::clone(&host);
                Box::pin(async move { host.connect_ctl(vm).await })
            }),
            closer,
        })
        .await
    }

    pub(super) async fn open(target: Target) -> Result<(Self, CtlEvents), CtlError> {
        let deadline = Instant::now() + PATIENCE;
        let mut backoff = FIRST_BACKOFF;
        let connection = loop {
            match greet(&target).await {
                Ok(connection) => break connection,
                Err(error) if Instant::now() + backoff > deadline => return Err(error),
                Err(_) => sleep(backoff).await,
            }
            backoff = (backoff * 2).min(MAX_BACKOFF);
        };
        let (requests, receiver) = mpsc::channel(MAX_PENDING);
        let (events, listener) = queue();
        let hello = Arc::new(Mutex::new(connection.hello.clone()));
        let driver = Driver {
            target: Arc::new(target),
            requests: receiver,
            events,
            hello: Arc::clone(&hello),
            ids: CmdIds::starting_at(random()?),
            streams: 0,
            pending: BTreeMap::new(),
            policy: None,
            guests: Arc::new(Semaphore::new(MAX_GUESTS)),
            coming: JoinSet::new(),
        };
        tokio::spawn(driver.run(connection));
        Ok((Self { requests, hello }, listener))
    }

    /// Who answered last.
    pub fn hello(&self) -> EndpointHello {
        self.hello
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Waits for a proxy that is away for as long as `timeout` allows.
    pub async fn command(&self, command: VmmCommand, timeout: Millis) -> Result<Ack, BackendError> {
        if matches!(command, VmmCommand::OpenStream { .. }) {
            return Err(BackendError::bug("use open_stream"));
        }
        match self.request(command, timeout).await? {
            Reply::Ack(ack) => Ok(ack),
            Reply::Stream(_) => Err(BackendError::protocol("a stream for another command")),
        }
    }

    pub async fn open_stream(&self, kind: StreamKind) -> Result<CtlStream, BackendError> {
        // The driver numbers streams, so that no two clones choose the same one.
        let stream = StreamId(0);
        let command = VmmCommand::OpenStream { stream, kind };
        match self.request(command, Millis(10_000)).await? {
            Reply::Stream(stream) => Ok(stream),
            Reply::Ack(_) => Err(BackendError::protocol("no stream came")),
        }
    }

    /// What the guest may ask of the API. Repeated after every reconnect to the same run of the VM.
    pub async fn set_guest_policy(&self, policy: GuestPolicy) {
        // Without a driver there is no guest either.
        let _ = self.requests.send(Request::Policy(policy)).await;
    }

    async fn request(&self, command: VmmCommand, limit: Millis) -> Result<Reply, BackendError> {
        let phase = command.phase();
        let limit = Duration::from_millis(limit.0);
        let (reply, answer) = oneshot::channel();
        let request = Request::Command {
            command,
            deadline: Instant::now().checked_add(limit),
            reply,
        };
        let answered = async {
            self.requests.send(request).await.ok()?;
            answer.await.ok()
        };
        match timeout(limit.saturating_add(GRACE), answered).await {
            Ok(Some(result)) => result,
            Ok(None) => Err(BackendError::control_lost()),
            Err(_) => Err(BackendError::timeout(phase)),
        }
    }
}

fn random() -> io::Result<u64> {
    let mut bytes = [0; 8];
    #[cfg(target_os = "macos")]
    io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut bytes)?;
    #[cfg(not(target_os = "macos"))]
    rustix::rand::getrandom(&mut bytes, rustix::rand::GetRandomFlags::empty())?;
    Ok(u64::from_ne_bytes(bytes))
}

enum Request {
    Command {
        command: VmmCommand,
        /// `None`: too far away to matter.
        deadline: Option<Instant>,
        reply: Answer,
    },
    Policy(GuestPolicy),
}

enum Reply {
    Ack(Ack),
    Stream(CtlStream),
}

type Answer = oneshot::Sender<Result<Reply, BackendError>>;

struct Connection {
    reader: FrameReader,
    writer: FrameWriter,
    hello: EndpointHello,
    /// Of the last event.
    last: Option<(Epoch, u64)>,
    messages: BudgetMeter,
    bytes: BudgetMeter,
    since: Instant,
}

impl Connection {
    async fn write(&mut self, message: &ToBackend) -> Result<(), CtlError> {
        self.write_frame(&encode(message).map_err(LinkError::from)?)
            .await
    }

    async fn write_frame(&mut self, frame: &[u8]) -> Result<(), CtlError> {
        match timeout(PATIENCE, self.writer.write_frame(frame)).await {
            Ok(result) => Ok(result?),
            Err(_) => Err(CtlError::Timeout),
        }
    }
}

/// Connects and checks that this is the proxy of the run that the launcher recorded.
async fn greet(target: &Target) -> Result<Connection, CtlError> {
    let Some(record) = read_start(&target.paths, &target.vm)? else {
        return Err(CtlError::NotStarted);
    };
    let handshake = async {
        let (mut reader, mut writer) =
            link::split_with(target.connect().await?, target.closer.clone());
        let hello = ToBackend::Hello {
            proto: PROTO,
            client: target.role,
        };
        writer.write(&hello).await?;
        let frame = reader.read().await?;
        match frame.message().map_err(LinkError::from)? {
            Some(FromBackend::Hello(hello)) => Ok((reader, writer, hello)),
            // Nothing was said yet but the version.
            Some(FromBackend::Closing {
                reason: CloseReason::Protocol(_),
            }) => Err(CtlError::Version),
            Some(FromBackend::Closing { reason }) => Err(CtlError::Refused(reason)),
            _ => Err(CtlError::Protocol("the first message must be a hello")),
        }
    };
    let handshake = timeout(PATIENCE, handshake).await;
    let (reader, writer, hello) = handshake.map_err(|_| CtlError::Timeout)??;
    if !PROTO.understands(hello.proto) {
        return Err(CtlError::Version);
    }
    let said = StartRecord {
        incarnation: hello.incarnation,
        generation: hello.generation,
    };
    if hello.vm != target.vm || said != record {
        return Err(CtlError::Stale);
    }
    Ok(Connection {
        reader,
        writer,
        hello,
        last: None,
        messages: BudgetMeter::new(MESSAGES, Millis(0)),
        bytes: BudgetMeter::new(BYTES, Millis(0)),
        since: Instant::now(),
    })
}

struct Driver {
    target: Arc<Target>,
    requests: mpsc::Receiver<Request>,
    events: EventQueue,
    hello: Arc<Mutex<EndpointHello>>,
    ids: CmdIds,
    streams: u32,
    pending: BTreeMap<CmdId, Pending>,
    policy: Option<GuestPolicy>,
    guests: Arc<Semaphore>,
    /// Connections of the guest that are being fetched.
    coming: JoinSet<Result<CtlStream, CtlError>>,
}

struct Pending {
    command: VmmCommand,
    deadline: Option<Instant>,
    reply: Answer,
    sent: bool,
}

impl Pending {
    fn fail(self, error: BackendError) {
        let _ = self.reply.send(Err(error));
    }

    /// Whether the endpoint could do it twice without harm, if it restarted and forgot the first time.
    const fn may_repeat(&self) -> bool {
        !matches!(
            self.command,
            VmmCommand::Reset
                | VmmCommand::SetPaused { .. }
                | VmmCommand::RetryDisk { .. }
                | VmmCommand::OpenStream { .. }
                | VmmCommand::Agent(AgentCommand::Shutdown { .. })
        )
    }
}

/// Every client is dropped.
struct Done;

impl Driver {
    async fn run(mut self, mut connection: Connection) {
        let mut backoff = FIRST_BACKOFF;
        loop {
            match self.serve(&mut connection).await {
                Ok(Done) => return,
                Err(error) => {
                    tracing::debug!(vm = %self.target.vm, %error, "lost the proxy");
                    backoff = match error {
                        _ if connection.since.elapsed() > STABLE => FIRST_BACKOFF,
                        CtlError::Protocol(_) => MAX_BACKOFF,
                        _ => (backoff * 2).min(MAX_BACKOFF),
                    };
                }
            }
            let run = connection.hello.incarnation;
            drop(connection);
            self.events.lost();
            self.interrupt();
            let target = Arc::clone(&self.target);
            connection = loop {
                let attempt = async {
                    sleep(backoff).await;
                    greet(&target).await
                };
                match self.idle(attempt).await {
                    Err(Done) => return,
                    Ok(Ok(connection)) => break connection,
                    Ok(Err(error)) => {
                        tracing::debug!(vm = %target.vm, %error, "cannot reach the proxy");
                    }
                }
                backoff = (backoff * 2).min(MAX_BACKOFF);
            };
            if connection.hello.incarnation != run {
                // They were meant for a VMM that is gone.
                self.policy = None;
                for (_, command) in std::mem::take(&mut self.pending) {
                    command.fail(BackendError::control_lost());
                }
            }
            let hello = connection.hello.clone();
            self.hello
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone_from(&hello);
            // It fits: the queue was emptied by `lost`, or ends with it.
            let _ = self.events.push(CtlEvent::Back(hello), 0);
        }
    }

    async fn serve(&mut self, connection: &mut Connection) -> Result<Done, CtlError> {
        if let Some(policy) = self.policy {
            connection.write(&ToBackend::GuestPolicy(policy)).await?;
        }
        let waiting: Vec<_> = self.pending.keys().copied().collect();
        for id in waiting {
            self.send(connection, id).await?;
        }
        loop {
            let expiry = self.expiry();
            tokio::select! {
                request = self.requests.recv() => match request {
                    None => return Ok(Done),
                    Some(Request::Policy(policy)) => {
                        self.policy = Some(policy);
                        connection.write(&ToBackend::GuestPolicy(policy)).await?;
                    }
                    Some(Request::Command { command, deadline, reply }) => {
                        if let Some(id) = self.admit(command, deadline, reply) {
                            self.send(connection, id).await?;
                        }
                    }
                },
                frame = connection.reader.read() => {
                    self.receive(connection, &frame?)?;
                }
                Some(guest) = self.coming.join_next() => match guest {
                    Ok(Ok(stream)) => self.push(CtlEvent::Guest(stream), 0)?,
                    Ok(Err(error)) => {
                        tracing::debug!(vm = %self.target.vm, %error, "lost a guest's connection");
                    }
                    Err(_) => {}
                },
                () = until(expiry) => self.expire(),
            }
        }
    }

    /// Takes requests while there is no connection, until there may be one.
    async fn idle<T>(&mut self, attempt: impl Future<Output = T>) -> Result<T, Done> {
        let mut attempt = pin!(attempt);
        loop {
            let expiry = self.expiry();
            tokio::select! {
                result = &mut attempt => return Ok(result),
                request = self.requests.recv() => match request {
                    None => return Err(Done),
                    Some(Request::Policy(policy)) => self.policy = Some(policy),
                    Some(Request::Command {
                        command: VmmCommand::SetPaused { .. } | VmmCommand::RetryDisk { .. },
                        reply, ..
                    }) => {
                        let _ = reply.send(Err(BackendError::control_lost()));
                    }
                    Some(Request::Command { command, deadline, reply }) => {
                        self.admit(command, deadline, reply);
                    }
                },
                () = until(expiry) => self.expire(),
            }
        }
    }

    fn admit(
        &mut self,
        mut command: VmmCommand,
        deadline: Option<Instant>,
        reply: Answer,
    ) -> Option<CmdId> {
        if self.pending.len() >= MAX_PENDING {
            self.pending.retain(|_, command| !command.reply.is_closed());
        }
        if let VmmCommand::OpenStream { stream, .. } = &mut command {
            self.streams = self.streams.wrapping_add(1);
            *stream = StreamId(self.streams);
        }
        let pending = Pending {
            command,
            deadline,
            reply,
            sent: false,
        };
        if self.pending.len() >= MAX_PENDING {
            pending.fail(BackendError::exhausted("commands"));
            return None;
        }
        let id = self.ids.allocate();
        self.pending.insert(id, pending);
        Some(id)
    }

    async fn send(&mut self, connection: &mut Connection, id: CmdId) -> Result<(), CtlError> {
        let Some(pending) = self.pending.get_mut(&id) else {
            return Ok(());
        };
        let now = Instant::now();
        if pending.reply.is_closed() || pending.deadline.is_some_and(|deadline| deadline <= now) {
            // Whoever asked stops waiting by themselves.
            return Ok(());
        }
        let message = ToBackend::Cmd {
            id,
            vm: self.target.vm,
            timeout: pending.deadline.map(|deadline| millis(deadline - now)),
            // RC1 guests must still recover from a full disk. Only the connection
            // receiving this frame can tell whether an old proxy serves this run.
            cmd: match &pending.command {
                VmmCommand::RetryDisk { incarnation, .. }
                    if *incarnation == connection.hello.incarnation
                        && !connection.hello.proto.guarded_pause() =>
                {
                    VmmCommand::Resume
                }
                other => other.clone(),
            },
        };
        let frame = match encode(&message) {
            Ok(frame) => frame,
            Err(error) => {
                if let Some(pending) = self.pending.remove(&id) {
                    pending.fail(BackendError::refused(error.to_string()));
                }
                return Ok(());
            }
        };
        pending.sent = true;
        connection.write_frame(&frame).await
    }

    fn receive(&mut self, connection: &mut Connection, frame: &Decoded) -> Result<(), CtlError> {
        let run = connection.hello.incarnation;
        let now = millis(connection.since.elapsed());
        // The size of a frame is limited to far less.
        let size = u32::try_from(frame.body.len()).unwrap_or(u32::MAX);
        if !connection.messages.spend(now, 1) || !connection.bytes.spend(now, size) {
            return Err(CtlError::Protocol("it sends too much"));
        }
        let event = match frame.message().map_err(LinkError::from)? {
            None | Some(FromBackend::Unknown) => return Ok(()),
            Some(FromBackend::Ack { id, result }) => {
                self.answer(run, id, result);
                return Ok(());
            }
            Some(FromBackend::Closing { reason }) => return Err(CtlError::Refused(reason)),
            Some(FromBackend::Event {
                vm,
                epoch,
                seq,
                event,
            }) => {
                let expected = connection
                    .last
                    .map_or((epoch, 1), |(epoch, seq)| (epoch, seq + 1));
                if vm != self.target.vm || (epoch, seq) != expected {
                    return Err(CtlError::Protocol("an event out of order"));
                }
                connection.last = Some(expected);
                if event == VmmEvent::Unknown {
                    return Ok(());
                }
                CtlEvent::Event(event)
            }
            Some(FromBackend::GuestRequest { conn }) => {
                self.guest(run, conn);
                return Ok(());
            }
            Some(FromBackend::GuestRefused(refused)) if self.is_controller() => {
                CtlEvent::Refused(refused)
            }
            Some(_) => return Err(CtlError::Protocol("a message out of place")),
        };
        self.push(event, frame.body.len())
    }

    fn push(&self, event: CtlEvent, size: usize) -> Result<(), CtlError> {
        self.events
            .push(event, size)
            .map_err(|Overflow| CtlError::Protocol("events came faster than they were read"))
    }

    fn is_controller(&self) -> bool {
        self.target.role == ClientRole::Controller
    }

    /// Leaves a connection that nobody may serve now to the proxy, which gives it up.
    fn guest(&mut self, run: Incarnation, conn: u64) {
        let allowed = self
            .policy
            .is_some_and(|policy| policy.self_enabled && policy.incarnation == run);
        let slot = Arc::clone(&self.guests).try_acquire_owned();
        if let (true, Ok(slot)) = (allowed, slot) {
            let target = Arc::clone(&self.target);
            let what = Fetch::Guest { conn };
            (self.coming).spawn(async move { target.fetch(run, what, Some(slot)).await });
        }
    }

    fn answer(&mut self, run: Incarnation, id: CmdId, result: Result<Ack, BackendError>) {
        // Its caller may have given up, and then the proxy gives up the stream.
        let Some(pending) = self.pending.remove(&id) else {
            return;
        };
        let asked = match pending.command {
            VmmCommand::OpenStream { stream, .. } => Some(stream),
            _ => None,
        };
        let reply = match result {
            Ok(Ack::Stream(stream)) if asked == Some(stream) => {
                let target = Arc::clone(&self.target);
                tokio::spawn(async move {
                    let fetched = target.fetch(run, Fetch::Stream(stream), None).await;
                    let reply = fetched.map(Reply::Stream).map_err(|error| {
                        tracing::debug!(vm = %target.vm, %error, "cannot fetch a stream");
                        BackendError::control_lost()
                    });
                    let _ = pending.reply.send(reply);
                });
                return;
            }
            Ok(Ack::Stream(_)) => Err(BackendError::protocol("a stream for another command")),
            Ok(ack) => Ok(Reply::Ack(ack)),
            Err(error) => Err(error),
        };
        let _ = pending.reply.send(reply);
    }

    /// The connection is gone. What may have happened already is not sent again.
    fn interrupt(&mut self) {
        self.coming = JoinSet::new();
        let doubtful = self
            .pending
            .extract_if(.., |_, command| command.sent && !command.may_repeat());
        for (_, command) in doubtful {
            // The endpoint closes the streams of a client that left.
            let error = if matches!(command.command, VmmCommand::OpenStream { .. }) {
                BackendError::control_lost()
            } else {
                BackendError::indeterminate("the proxy went away while it ran the command")
            };
            command.fail(error);
        }
    }

    fn expiry(&self) -> Option<Instant> {
        let deadlines = self.pending.values().filter_map(|command| command.deadline);
        deadlines.min().map(|deadline| deadline + GRACE)
    }

    fn expire(&mut self) {
        let now = Instant::now();
        let late = self.pending.extract_if(.., |_, command| {
            let deadline = command.deadline.map(|deadline| deadline + GRACE);
            deadline.is_some_and(|deadline| deadline <= now)
        });
        for (_, command) in late {
            let phase = command.command.phase();
            command.fail(BackendError::timeout(phase));
        }
    }
}

async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn millis(duration: Duration) -> Millis {
    Millis(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
}
