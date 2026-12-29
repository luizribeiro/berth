use std::{
    collections::BTreeMap,
    io::{IoSlice, Write},
    mem::MaybeUninit,
    net::{TcpListener, TcpStream},
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    sync::Arc,
    time::{Duration, Instant},
};

use proptest::{collection::vec, prelude::*, test_runner::TestRunner};
use roost_caps::CapSet;
use roost_hostfx::{Paths, read_start};
use roost_privd_proto::{CoreRequest, HostMode, UnitVerb};
use roost_types::{Epoch, Millis, UnixMillis, VmId};
use roost_vmm_proto::{
    Ack, AgentCommand, BackendError, ClientRole, CloseReason, CmdId, EndpointHello, ErrorKind,
    FromBackend, GuestBudget, GuestPolicy, GuestRefusal, GuestRefused, HEADER_LEN, Hosting,
    MAX_BODY, MAX_PENDING, PROTO, ProtoVersion, RunState, StreamId, StreamKind, ToBackend,
    VmmCommand, VmmEvent, encode,
};
use rustix::net::{
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg, sockopt::set_socket_linger,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    time::timeout,
};

use super::{blocking::Happening, *};
use crate::{FakeEffects, HostEffects};

const FLOOD: usize = 253;
const SOON: Duration = Duration::from_secs(10);
const COMMAND: Millis = Millis(10_000);

/// A host with one running VM, whose proxy the test plays.
struct Stage {
    _root: TempDir,
    host: Arc<FakeEffects>,
    vm: VmId,
}

impl Stage {
    async fn new() -> Self {
        // The path of a socket must be short.
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let env = BTreeMap::from([
            ("HOME".to_owned(), "/home/me".to_owned()),
            ("XDG_RUNTIME_DIR".to_owned(), "/run/user/1000".to_owned()),
        ]);
        let paths = Paths::new(HostMode::User, None, &env)
            .unwrap()
            .under(root.path());
        let host = Arc::new(FakeEffects::new(paths).unwrap());
        let vm = VmId::new(UnixMillis(1), [1; 10]);
        let launch = Box::new(crate::test_launch(vm, host.executor().bundle().id()));
        let apply = CoreRequest::Apply {
            launch,
            autostart: None,
        };
        for request in [CoreRequest::AllocateUid { vm }, apply] {
            host.call(request.into()).await.unwrap();
        }
        let stage = Self {
            _root: root,
            host,
            vm,
        };
        stage.unit(UnitVerb::Start).await;
        stage
    }

    async fn unit(&self, verb: UnitVerb) {
        let vm = self.vm;
        let request = CoreRequest::Unit { vm, verb };
        self.host.call(request.into()).await.unwrap();
    }

    async fn restart(&self) {
        self.unit(UnitVerb::Kill).await;
        self.unit(UnitVerb::ResetFailed).await;
        self.unit(UnitVerb::Start).await;
    }

    fn hello(&self) -> EndpointHello {
        let record = read_start(self.host.paths(), &self.vm).unwrap().unwrap();
        EndpointHello {
            proto: PROTO,
            endpoint: "test".to_owned(),
            backend: "fake".parse().unwrap(),
            hosting: Hosting::PerVmProxy,
            vm: self.vm,
            generation: record.generation,
            incarnation: record.incarnation,
            caps: CapSet::default(),
        }
    }

    /// Takes the next connection without a word.
    async fn accept(&self) -> Proxy {
        let accepted = timeout(SOON, self.host.accept_ctl()).await.unwrap();
        Proxy::new(accepted.unwrap().1, self.vm)
    }

    async fn serve(&self) -> Proxy {
        loop {
            let mut proxy = self.accept().await;
            match proxy.read().await {
                Some(ToBackend::Hello { proto: PROTO, .. }) => {}
                // Of a client that is gone.
                Some(ToBackend::Fetch { .. }) | None => continue,
                other => panic!("{other:?}"),
            }
            let hello = FromBackend::Hello(self.hello());
            // Fails for a client that left while it waited here.
            if proxy.writer.write(&hello).await.is_ok() {
                return proxy;
            }
        }
    }

    /// Offers a stream with this message, and returns its end once the client has fetched it.
    async fn offer(&self, proxy: &mut Proxy, message: &FromBackend) -> UnixStream {
        proxy.write(message).await;
        let accepted = timeout(SOON, self.host.accept_ctl()).await.unwrap();
        let mut stream = accepted.unwrap().1;
        let fetched = timeout(SOON, read_first(&mut stream)).await.unwrap();
        let fetch = ToBackend::Fetch {
            incarnation: self.hello().incarnation,
            what: message.offer().unwrap(),
        };
        assert_eq!(fetched.unwrap(), Some(fetch));
        stream
    }

    /// Answers the next command, which has to ask for a stream.
    async fn open(&self, proxy: &mut Proxy) -> UnixStream {
        let (id, command) = proxy.command().await;
        let VmmCommand::OpenStream { stream, .. } = command else {
            panic!("{command:?}");
        };
        let result = Ok(Ack::Stream(stream));
        self.offer(proxy, &FromBackend::Ack { id, result }).await
    }

    async fn connect(&self) -> (CtlClient, CtlEvents, Proxy) {
        self.connect_as(ClientRole::Controller).await
    }

    async fn connect_as(&self, role: ClientRole) -> (CtlClient, CtlEvents, Proxy) {
        let client = CtlClient::connect(self.host.clone(), self.vm, role);
        let (client, proxy) = tokio::join!(client, self.serve());
        let (client, events) = client.unwrap();
        (client, events, proxy)
    }

    /// Why a client gives up that gets this answer every time.
    async fn turn_away(&self, reply: FromBackend) -> CtlError {
        let proxy = async {
            loop {
                let mut proxy = self.accept().await;
                proxy.read().await;
                proxy.write(&reply).await;
            }
        };
        let connect = CtlClient::connect(self.host.clone(), self.vm, ClientRole::Controller);
        tokio::select! {
            result = connect => result.err().unwrap(),
            () = proxy => unreachable!(),
        }
    }

    fn policy(&self) -> GuestPolicy {
        GuestPolicy {
            incarnation: self.hello().incarnation,
            self_enabled: true,
            budget: GuestBudget::default(),
        }
    }
}

fn other_versions() -> [ProtoVersion; 3] {
    let ProtoVersion { major, minor } = PROTO;
    [
        (major, minor.wrapping_sub(1)),
        (major, minor + 1),
        (major + 1, minor),
    ]
    .map(|(major, minor)| ProtoVersion { major, minor })
}

struct Proxy {
    reader: FrameReader,
    writer: FrameWriter,
    /// For what no honest proxy sends.
    raw: OwnedFd,
    vm: VmId,
    seq: u64,
}

impl Proxy {
    fn new(socket: UnixStream, vm: VmId) -> Self {
        let raw = socket.as_fd().try_clone_to_owned().unwrap();
        let (reader, writer) = split(socket);
        Self {
            reader,
            writer,
            raw,
            vm,
            seq: 0,
        }
    }

    async fn read(&mut self) -> Option<ToBackend> {
        let frame = timeout(SOON, self.reader.read()).await.unwrap();
        frame.ok()?.message().unwrap()
    }

    async fn command(&mut self) -> (CmdId, VmmCommand) {
        match self.read().await {
            Some(ToBackend::Cmd { id, cmd, vm, .. }) if vm == self.vm => (id, cmd),
            other => panic!("{other:?}"),
        }
    }

    async fn write(&mut self, message: &FromBackend) {
        self.writer.write(message).await.unwrap();
    }

    async fn ack(&mut self, id: CmdId) {
        let result = Ok(Ack::Done);
        self.write(&FromBackend::Ack { id, result }).await;
    }

    async fn event(&mut self, event: VmmEvent) {
        self.seq += 1;
        let message = event_frame(self.vm, self.seq, event);
        self.write(&message).await;
    }

    /// Waits until the client has closed the connection.
    async fn dropped(&mut self) {
        while self.read().await.is_some() {}
    }
}

fn event_frame(vm: VmId, seq: u64, event: VmmEvent) -> FromBackend {
    FromBackend::Event {
        vm,
        epoch: Epoch(7),
        seq,
        event,
    }
}

fn running() -> VmmEvent {
    VmmEvent::State(RunState::Running)
}

async fn next(events: &mut CtlEvents) -> CtlEvent {
    timeout(SOON, events.next()).await.unwrap().unwrap()
}

#[tokio::test]
async fn commands_events_and_streams_pass() {
    let stage = Stage::new().await;
    let (client, mut events, mut proxy) = stage.connect().await;
    assert_eq!(client.hello(), stage.hello());

    let command = client.command(VmmCommand::Pause, COMMAND);
    let answer = async {
        let (id, command) = proxy.command().await;
        assert_eq!(command, VmmCommand::Pause);
        proxy.event(running()).await;
        proxy.ack(id).await;
    };
    assert_eq!(tokio::join!(command, answer).0, Ok(Ack::Done));
    assert!(matches!(next(&mut events).await, CtlEvent::Event(event) if event == running()));

    let kind = StreamKind::Serial { port: 0, replay: 5 };
    for _ in 0..2 {
        let opened = client.open_stream(kind.clone());
        let (stream, mut ours) = tokio::join!(opened, stage.open(&mut proxy));
        let mut stream = stream.unwrap();
        ours.write_all(b"login:").await.unwrap();
        let mut login = [0; 6];
        stream.read_exact(&mut login).await.unwrap();
        assert_eq!(&login, b"login:");
        stream.write_all(b"root").await.unwrap();
        stream.shutdown().await.unwrap();
        let mut typed = String::new();
        ours.read_to_string(&mut typed).await.unwrap();
        assert_eq!(typed, "root");
    }
}

#[tokio::test]
async fn a_proxy_that_restarts_is_found_again() {
    let stage = Stage::new().await;
    let (client, mut events, mut proxy) = stage.connect().await;
    client.set_guest_policy(stage.policy()).await;
    let policy = ToBackend::GuestPolicy(stage.policy());
    assert_eq!(proxy.read().await, Some(policy.clone()));

    let shutdown = VmmCommand::Agent(AgentCommand::Shutdown { reboot: false });
    let commands = async {
        tokio::join!(
            client.command(VmmCommand::Pause, COMMAND),
            client.command(VmmCommand::Reset, COMMAND),
            client.command(shutdown, COMMAND),
            client.open_stream(StreamKind::Connect { port: 22 }),
        )
    };
    let proxies = async {
        let (pause, _) = proxy.command().await;
        for _ in 0..3 {
            proxy.command().await;
        }
        drop(proxy);
        let mut proxy = stage.serve().await;
        assert_eq!(proxy.read().await, Some(policy));
        assert_eq!(proxy.command().await, (pause, VmmCommand::Pause));
        proxy.ack(pause).await;
        proxy
    };
    let ((pause, reset, shutdown, stream), _proxy) = tokio::join!(commands, proxies);
    assert_eq!(pause, Ok(Ack::Done));
    assert_eq!(reset.unwrap_err().kind, ErrorKind::Indeterminate);
    assert_eq!(shutdown.unwrap_err().kind, ErrorKind::Indeterminate);
    assert_eq!(stream.unwrap_err().kind, ErrorKind::ControlLost);
    assert!(matches!(next(&mut events).await, CtlEvent::Lost));
    assert!(matches!(next(&mut events).await, CtlEvent::Back(hello) if hello == stage.hello()));
}

#[tokio::test]
async fn losing_control_does_not_queue_a_pause_or_retry() {
    let stage = Stage::new().await;
    let (client, mut events, mut proxy) = stage.connect().await;
    let incarnation = stage.hello().incarnation;
    let pause = VmmCommand::SetPaused {
        incarnation,
        paused: true,
    };
    let command = client.command(pause.clone(), COMMAND);
    let lost = async {
        assert_eq!(proxy.command().await.1, pause);
        drop(proxy);
    };
    assert_eq!(
        tokio::join!(command, lost).0.unwrap_err().kind,
        ErrorKind::Indeterminate
    );
    assert!(matches!(next(&mut events).await, CtlEvent::Lost));
    for command in [
        VmmCommand::SetPaused {
            incarnation,
            paused: false,
        },
        VmmCommand::RetryDisk {
            incarnation,
            disk: "disk-data".parse().unwrap(),
        },
    ] {
        assert_eq!(
            client.command(command, COMMAND).await.unwrap_err().kind,
            ErrorKind::ControlLost
        );
    }
}

#[tokio::test]
async fn nothing_carries_over_to_the_next_run_of_the_vm() {
    let stage = Stage::new().await;
    let (client, mut events, mut proxy) = stage.connect().await;
    client.set_guest_policy(stage.policy()).await;
    let command = client.command(VmmCommand::Pause, COMMAND);
    let restart = async {
        proxy.read().await;
        proxy.command().await;
        let old = stage.hello();
        stage.restart().await;
        // Only now, or the client would look for the next proxy while the old run is still there.
        drop(proxy);
        // A proxy that has not noticed yet.
        let mut late = stage.accept().await;
        late.read().await;
        late.write(&FromBackend::Hello(old)).await;
        late.dropped().await;
        stage.serve().await
    };
    let (paused, mut proxy) = tokio::join!(command, restart);
    assert_eq!(paused.unwrap_err().kind, ErrorKind::ControlLost);
    assert!(matches!(next(&mut events).await, CtlEvent::Lost));
    assert!(matches!(next(&mut events).await, CtlEvent::Back(_)));

    let probe = client.command(VmmCommand::Probe, COMMAND);
    let answer = async {
        let (id, command) = proxy.command().await;
        assert_eq!(command, VmmCommand::Probe);
        proxy.ack(id).await;
    };
    assert_eq!(tokio::join!(probe, answer).0, Ok(Ack::Done));
}

#[tokio::test]
async fn a_command_ends_in_time_whatever_the_proxy_does() {
    let stage = Stage::new().await;
    let (client, _events, mut proxy) = stage.connect().await;
    let slow = client.command(VmmCommand::Probe, Millis(50)).await;
    assert!(matches!(slow.unwrap_err().kind, ErrorKind::Timeout(_)));
    let (id, _) = proxy.command().await;
    // Nobody waits for it any more.
    proxy.ack(id).await;

    drop(proxy);
    let away = client.command(VmmCommand::Probe, Millis(50)).await;
    assert!(matches!(away.unwrap_err().kind, ErrorKind::Timeout(_)));
}

#[tokio::test]
async fn too_many_commands_are_refused() {
    let stage = Stage::new().await;
    let (client, _events, mut proxy) = stage.connect().await;
    let mut commands = tokio::task::JoinSet::new();
    for _ in 0..=MAX_PENDING {
        let client = client.clone();
        commands.spawn(async move { client.command(VmmCommand::Probe, COMMAND).await });
    }
    // A Darwin socket can fill before all requests are pending.
    let mut ids = Vec::new();
    for _ in 0..MAX_PENDING {
        ids.push(proxy.command().await.0);
    }
    let refused = commands.join_next().await.unwrap().unwrap().unwrap_err();
    assert!(matches!(refused.kind, ErrorKind::ResourceExhausted(_)));
    for id in ids {
        proxy.ack(id).await;
    }
    while let Some(result) = commands.join_next().await {
        assert_eq!(result.unwrap(), Ok(Ack::Done));
    }
}

#[tokio::test]
async fn a_guest_gets_through_only_under_its_policy() {
    let stage = Stage::new().await;
    let (client, mut events, mut proxy) = stage.connect().await;
    let request = |conn| FromBackend::GuestRequest { conn };

    // Without a policy nobody fetches the connection.
    proxy.write(&request(1)).await;
    proxy.event(running()).await;
    assert!(matches!(next(&mut events).await, CtlEvent::Event(_)));
    client.set_guest_policy(stage.policy()).await;
    assert!(matches!(
        proxy.read().await,
        Some(ToBackend::GuestPolicy(_))
    ));
    let mut open = Vec::new();
    for conn in 2..34 {
        let ours = stage.offer(&mut proxy, &request(conn)).await;
        let CtlEvent::Guest(stream) = next(&mut events).await else {
            panic!("no stream");
        };
        open.push((ours, stream));
    }
    // One too many is left alone as well.
    proxy.write(&request(34)).await;
    proxy.event(running()).await;
    assert!(matches!(next(&mut events).await, CtlEvent::Event(_)));

    open.pop();
    let _ours = stage.offer(&mut proxy, &request(35)).await;
    assert!(matches!(next(&mut events).await, CtlEvent::Guest(_)));

    let refused = GuestRefused::new(GuestRefusal::Malformed, "GET", "/", 3);
    let message = FromBackend::GuestRefused(refused.clone());
    proxy.write(&message).await;
    assert!(matches!(next(&mut events).await, CtlEvent::Refused(got) if got == refused));
}

/// How long it takes to close the last descriptor of a socket from [`lingering`].
const LINGER: Duration = Duration::from_secs(30);

/// Also returns its other end, which must stay open.
fn lingering() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let peer = listener.accept().unwrap().0;
    socket.set_nonblocking(true).unwrap();
    while socket.write(&[0; 1 << 16]).is_ok() {}
    set_socket_linger(&socket, Some(LINGER)).unwrap();
    (socket, peer)
}

/// Sends one byte with the descriptors, as many as the kernel allows.
fn send_fds(to: impl AsFd, fds: &[BorrowedFd<'_>]) {
    send_fds_with(to, fds, SendFlags::empty()).unwrap();
}

fn send_fds_with(
    to: impl AsFd,
    fds: &[BorrowedFd<'_>],
    flags: SendFlags,
) -> rustix::io::Result<usize> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(FLOOD))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    assert!(control.push(SendAncillaryMessage::ScmRights(fds)));
    sendmsg(to, &[IoSlice::new(b"x")], &mut control, flags)
}

fn stream_of(theirs: UnixStream, closer: &Closer) -> CtlStream {
    CtlStream::new(theirs, closer.clone(), None)
}

/// The runtime of these tests has one thread, so whatever blocks it takes at least [`LINGER`].
#[tokio::test]
async fn no_descriptor_stalls_the_runtime() {
    let start = Instant::now();
    let stage = Stage::new().await;

    let (client, _events, mut proxy) = stage.connect().await;
    let open = client.open_stream(StreamKind::Connect { port: 1 });
    let (stream, ours) = tokio::join!(open, stage.open(&mut proxy));
    let mut stream = stream.unwrap();
    let (socket, _peer) = lingering();
    send_fds(&ours, &[socket.as_fd()]);
    drop(socket);
    stream.read(&mut [0; 8]).await.unwrap_err();
    assert!(start.elapsed() < LINGER, "on a stream that was fetched");

    // Among as many as can be sent.
    let (ours, theirs) = UnixStream::pair().unwrap();
    let (mut reader, _writer) = split(theirs);
    let (socket, _peer) = lingering();
    send_fds(
        &ours,
        &[&[ours.as_fd(); FLOOD - 1][..], &[socket.as_fd()]].concat(),
    );
    drop(socket);
    let read = async {
        reader.read().await.unwrap_err();
    };
    timeout(SOON, read).await.unwrap();
    assert!(start.elapsed() < LINGER, "among others");

    // On a control socket that is closed before anybody has read it.
    let (ours, theirs) = UnixStream::pair().unwrap();
    let (socket, _peer) = lingering();
    send_fds(&ours, &[socket.as_fd()]);
    drop((socket, split(theirs)));
    assert!(start.elapsed() < LINGER, "unread on the control socket");

    // Inside a stream.
    for reads in [true, false] {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let mut stream = stream_of(theirs, &Closer::default());
        let (socket, _peer) = lingering();
        send_fds(&ours, &[socket.as_fd()]);
        drop(socket);
        if reads {
            stream.read(&mut [0; 8]).await.unwrap_err();
            stream.write(b"x").await.unwrap_err();
        }
        drop(stream);
        assert!(start.elapsed() < LINGER, "inside a stream: {reads}");
    }
}

/// A read leaves out an urgent byte, and the kernel closes what came with it in the thread that reads.
/// The proxy cannot bring that about, whatever it does to its own end.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_urgent_byte_does_not_stall_the_runtime() {
    let start = Instant::now();
    let stage = Stage::new().await;
    let (client, _events, mut proxy) = stage.connect().await;
    let open = client.open_stream(StreamKind::Connect { port: 1 });
    let (stream, ours) = tokio::join!(open, stage.open(&mut proxy));
    let mut stream = stream.unwrap();
    rustix::net::sockopt::set_socket_oobinline(&ours, false).unwrap();
    let (socket, _peer) = lingering();
    send_fds_with(&ours, &[socket.as_fd()], SendFlags::OOB).unwrap();
    drop(socket);
    let read = timeout(SOON, stream.read(&mut [0; 8])).await;
    read.unwrap().unwrap_err();
    assert!(start.elapsed() < LINGER);
}

/// Sends as many descriptors as fit, the first of which takes long to close. Returns what must stay
/// open for that.
fn flood(to: impl AsFd) -> TcpStream {
    let (socket, peer) = lingering();
    let file = tempfile::tempfile().unwrap();
    send_fds(
        to,
        &[&[socket.as_fd()][..], &[file.as_fd(); FLOOD - 1]].concat(),
    );
    peer
}

#[tokio::test]
async fn a_proxy_is_left_alone_while_its_descriptors_close() {
    let stage = Stage::new().await;
    let closer = Closer::default();
    #[cfg(target_os = "macos")]
    let _held = closer.stall();
    let connect =
        CtlClient::connect_with(stage.host.clone(), stage.vm, ClientRole::Controller, closer);
    let (connected, mut proxy) = tokio::join!(connect, stage.serve());
    let (_client, _events) = connected.unwrap();
    let _peer = flood(&proxy.raw);
    proxy.dropped().await;
    let again = timeout(Duration::from_secs(1), stage.host.accept_ctl()).await;
    assert!(again.is_err(), "it could send more over a new connection");
}

#[test]
fn a_new_client_of_a_vm_waits_for_what_the_last_one_left() {
    let vm = |number| VmId::new(UnixMillis(1), [number; 10]);
    let closers = Closers::default();
    let (socket, _peer) = lingering();
    #[cfg(target_os = "macos")]
    let (closer, _held) = {
        let closer = closers.of(vm(1));
        let held = closer.stall();
        (closer, held)
    };
    #[cfg(not(target_os = "macos"))]
    let closer = closers.of(vm(1));
    closer.close(socket.into());
    drop(closer);
    let file = || tempfile::tempfile().unwrap().into();
    (0..32).for_each(|_| closers.of(vm(1)).close(file()));
    assert!(closers.of(vm(1)).is_full());
    assert!(!closers.of(vm(2)).is_full());
}

#[tokio::test]
async fn the_streams_of_a_vm_are_limited_together() {
    let closer = Closer::default();
    let pending = closer.stall();
    let mut kept = Vec::new();
    for number in 0..3 {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let mut stream = stream_of(theirs, &closer);
        let peer = flood(&ours);
        let read = timeout(Duration::from_millis(100), async {
            stream.read(&mut [0; 8]).await.unwrap_err();
        });
        // The first one fills the queue, and the others are not read for now.
        assert_eq!(read.await.is_ok(), number == 0);
        kept.push((ours, stream, peer));
    }
    let waiting = pending.len();
    assert!((FLOOD..300).contains(&waiting), "{waiting}");
}

#[tokio::test]
async fn a_proxy_that_never_says_hello_is_limited_over_all_attempts() {
    let stage = Stage::new().await;
    let closer = Closer::default();
    let pending = closer.stall();
    let mut kept = Vec::new();
    for _ in 0..2 {
        let connect = CtlClient::connect_with(
            stage.host.clone(),
            stage.vm,
            ClientRole::Controller,
            closer.clone(),
        );
        let hostile = async {
            loop {
                let (_, socket) = stage.host.accept_ctl().await.unwrap();
                kept.push((flood(&socket), socket));
            }
        };
        tokio::select! {
            connected = connect => assert!(connected.is_err()),
            () = hostile => {}
        }
    }
    assert_eq!(kept.len(), 1);
    let waiting = pending.len();
    assert!((FLOOD..300).contains(&waiting), "{waiting}");
}

#[tokio::test]
async fn hostile_proxies_are_dropped() {
    let vm = VmId::new(UnixMillis(1), [1; 10]);
    let other = VmId::new(UnixMillis(2), [2; 10]);
    let frame = |message: &FromBackend| encode(message).unwrap();
    let event = |seq| frame(&event_frame(vm, seq, running()));
    let later = frame(&FromBackend::Event {
        vm,
        epoch: Epoch(8),
        seq: 2,
        event: running(),
    });
    let mut oversized = (MAX_BODY as u32 + 1).to_be_bytes().to_vec();
    oversized.extend([0; 4]);
    // Of the largest size, and from a newer release, so nothing else is wrong with it.
    let mut unknown = (MAX_BODY as u32).to_be_bytes().to_vec();
    unknown.extend([0, 9, 0, 0]);
    unknown.resize(HEADER_LEN + MAX_BODY, 0);
    let cases: Vec<(&str, Vec<u8>, usize)> = vec![
        ("garbage", vec![0xff; 64], 0),
        ("an oversized frame", oversized, 0),
        ("a skipped event", event(2), 0),
        ("a repeated event", [event(1), event(1)].concat(), 0),
        ("another epoch", [event(1), later].concat(), 0),
        ("another VM", frame(&event_frame(other, 1, running())), 0),
        (
            "a goodbye",
            frame(&FromBackend::Closing {
                reason: CloseReason::Requested,
            }),
            0,
        ),
        ("a descriptor", event(1), 1),
        ("several descriptors", Vec::new(), 4),
        ("too many events", (1..5000).flat_map(event).collect(), 0),
        ("too many bytes", unknown.repeat(8), 0),
    ];
    let stage = Stage::new().await;
    for (name, bytes, fds) in cases {
        let (client, mut events, mut proxy) = stage.connect().await;
        // Fails when the client leaves early.
        let _ = proxy.writer.write_frame(&bytes).await;
        if fds > 0 {
            send_fds(&proxy.raw, &vec![proxy.raw.as_fd(); fds]);
        }
        eprintln!("{name}");
        proxy.dropped().await;
        while !matches!(next(&mut events).await, CtlEvent::Lost) {}
        leave(client, events).await;
    }
}

#[tokio::test]
async fn a_stream_that_nobody_asked_for_is_not_fetched() {
    let stage = Stage::new().await;
    let (client, _events, mut proxy) = stage.connect().await;
    let result = Ok(Ack::Stream(StreamId(99)));
    let wrong = async {
        for _ in 0..2 {
            let (id, result) = (proxy.command().await.0, result.clone());
            proxy.write(&FromBackend::Ack { id, result }).await;
        }
    };
    let commands = async {
        let stream = client.open_stream(StreamKind::Connect { port: 1 }).await;
        let probe = client.command(VmmCommand::Probe, COMMAND).await;
        (stream.unwrap_err().kind, probe.unwrap_err().kind)
    };
    let (kinds, ()) = tokio::join!(commands, wrong);
    assert_eq!(kinds, (ErrorKind::Protocol, ErrorKind::Protocol));
}

#[tokio::test]
async fn a_vmctl_gets_nothing_about_the_guest() {
    let stage = Stage::new().await;
    let (_client, _events, mut proxy) = stage.connect_as(ClientRole::Vmctl).await;
    let refused = GuestRefused::new(GuestRefusal::Malformed, "GET", "/", 1);
    proxy.write(&FromBackend::GuestRefused(refused)).await;
    proxy.dropped().await;
}

#[tokio::test]
async fn connecting_fails_for_the_right_reason() {
    let stage = Stage::new().await;
    let mut wrong_vm = stage.hello();
    wrong_vm.vm = VmId::new(UnixMillis(3), [3; 10]);
    let reason = CloseReason::Refused;
    let version = CloseReason::Protocol("this endpoint speaks version 9.0".into());
    for (reply, wanted) in [
        (FromBackend::Closing { reason: version }, "another version"),
        (FromBackend::Hello(wrong_vm), "does not serve"),
        (FromBackend::Closing { reason }, "Refused"),
        (FromBackend::GuestRequest { conn: 1 }, "hello"),
    ] {
        let error = stage.turn_away(reply).await;
        assert!(error.to_string().contains(wanted), "{error}");
    }
}

#[tokio::test]
async fn a_client_speaks_only_its_own_version() {
    let refuses = async |proto: ProtoVersion| {
        let stage = Stage::new().await;
        let hello = EndpointHello {
            proto,
            vm: VmId::new(UnixMillis(3), [3; 10]),
            ..stage.hello()
        };
        let error = stage.turn_away(FromBackend::Hello(hello)).await;
        assert!(matches!(error, CtlError::Version), "{proto}: {error}");
        assert!(error.to_string().contains("start it again"), "{error}");
    };
    for version in other_versions() {
        refuses(version).await;
    }
}

#[tokio::test]
async fn a_proxy_that_comes_back_with_another_version_gets_no_commands() {
    let stage = Stage::new().await;
    let hellos = other_versions().map(|proto| {
        FromBackend::Hello(EndpointHello {
            proto,
            ..stage.hello()
        })
    });
    let reason = CloseReason::Protocol("this endpoint speaks version 9.0".into());
    let closing = FromBackend::Closing { reason };
    for reply in hellos.into_iter().chain([closing]) {
        let (client, mut events, mut proxy) = stage.connect().await;
        let command = client.command(VmmCommand::Probe, COMMAND);
        let replaced = async {
            proxy.command().await;
            drop(proxy);
            let mut proxy = stage.accept().await;
            proxy.read().await;
            proxy.write(&reply).await;
            assert_eq!(proxy.read().await, None);
        };
        let (failed, ()) = tokio::join!(command, replaced);
        assert_eq!(failed.unwrap_err().kind, ErrorKind::ControlLost);
        assert!(matches!(next(&mut events).await, CtlEvent::Lost));
        assert!(timeout(SOON, events.next()).await.unwrap().is_none());
        let later = client.command(VmmCommand::Probe, COMMAND).await;
        assert_eq!(later.unwrap_err().kind, ErrorKind::ControlLost);
    }
}

#[tokio::test]
async fn a_silent_proxy_is_given_up() {
    let stage = Stage::new().await;
    let silent = async {
        let mut open = Vec::new();
        loop {
            open.push(stage.accept().await);
        }
    };
    let connect = CtlClient::connect(stage.host.clone(), stage.vm, ClientRole::Controller);
    let error = tokio::select! {
        result = connect => result.err().unwrap(),
        () = silent => unreachable!(),
    };
    assert!(matches!(error, CtlError::Timeout));
}

/// roost-vmctl's way in: a real socket, and no runtime of its own.
#[test]
fn the_blocking_client_talks_to_a_real_socket() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let stage = runtime.block_on(Stage::new());
    let paths = stage.host.paths().clone();
    let socket = paths.control_socket(&stage.vm);
    let (hello, vm) = (stage.hello(), stage.vm);
    runtime.spawn(async move {
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let mut proxy = Proxy::new(listener.accept().await.unwrap().0, vm);
        proxy.read().await;
        proxy.write(&FromBackend::Hello(hello)).await;
        for _ in 0..2 {
            let (id, _) = proxy.command().await;
            proxy.event(running()).await;
            proxy.ack(id).await;
        }
        // The later one is answered first.
        let (first, _) = proxy.command().await;
        let (second, _) = proxy.command().await;
        proxy.ack(second).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let result = Err(BackendError::refused("no"));
        proxy.write(&FromBackend::Ack { id: first, result }).await;
        while proxy.read().await.is_some() {}
    });
    let mut client = blocking::CtlClient::connect(&paths, vm, ClientRole::Vmctl).unwrap();
    assert_eq!(client.hello().vm, vm);
    assert_eq!(client.command(VmmCommand::Probe, COMMAND), Ok(Ack::Done));
    client.send(VmmCommand::Bringup, COMMAND);
    let (mut replies, mut events) = (0, 0);
    while (replies, events) != (1, 2) {
        match client.wait(COMMAND).unwrap() {
            Happening::Reply(result) => {
                assert_eq!(result, Ok(Ack::Done));
                replies += 1;
            }
            Happening::Event(CtlEvent::Event(_)) => events += 1,
            Happening::Event(other) => panic!("{other:?}"),
        }
    }
    client.send(VmmCommand::Pause, COMMAND);
    client.send(VmmCommand::Resume, COMMAND);
    for wanted in [Err(BackendError::refused("no")), Ok(Ack::Done)] {
        let happened = client.wait(COMMAND);
        assert!(
            matches!(&happened, Some(Happening::Reply(reply)) if *reply == wanted),
            "{happened:?}"
        );
    }
    assert!(client.wait(Millis(20)).is_none());
}

fn hostile_bytes() -> impl Strategy<Value = Vec<u8>> {
    let vm = VmId::new(UnixMillis(1), [1; 10]);
    let error = BackendError::bug("x".repeat(100));
    let valid = [
        event_frame(vm, 1, running()),
        FromBackend::Ack {
            id: CmdId(1),
            result: Err(error),
        },
        FromBackend::GuestRequest { conn: 1 },
        FromBackend::Closing {
            reason: CloseReason::Requested,
        },
    ];
    let valid = valid.map(|message| encode(&message).unwrap());
    let mutated = (
        proptest::sample::select(valid.to_vec()),
        vec((any::<prop::sample::Index>(), any::<u8>()), 0..4),
    )
        .prop_map(|(mut frame, changes)| {
            for (index, byte) in changes {
                let index = index.index(frame.len());
                frame[index] = byte;
            }
            frame
        });
    let part = prop_oneof![mutated, vec(any::<u8>(), 0..64)];
    vec(part, 1..8).prop_map(|parts| parts.concat())
}

/// Until the client has no connection left that a later one could be confused with.
async fn leave(client: CtlClient, mut events: CtlEvents) {
    drop(client);
    while timeout(SOON, events.next()).await.unwrap().is_some() {}
}

/// Whatever a proxy sends after its hello, the client neither panics nor hangs.
#[test]
fn no_bytes_break_the_client() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let stage = runtime.block_on(Stage::new());
    let attack = async |bytes: Vec<u8>, fds: usize| {
        let (client, mut events, mut proxy) = stage.connect().await;
        client.set_guest_policy(stage.policy()).await;
        proxy.read().await;
        // Fails when the client leaves early.
        let _ = proxy.writer.write_frame(&bytes).await;
        if fds > 0 {
            let fds = vec![proxy.raw.as_fd(); fds];
            let _ = send_fds_with(&proxy.raw, &fds, SendFlags::empty());
        }
        drop(proxy);
        // A driver that panicked would end the events without this.
        let mut count = 0;
        while !matches!(next(&mut events).await, CtlEvent::Lost) {
            count += 1;
        }
        assert!(count <= 8);
        leave(client, events).await;
    };
    TestRunner::default()
        .run(&(hostile_bytes(), 0usize..4), |(bytes, fds)| {
            runtime.block_on(attack(bytes, fds));
            Ok(())
        })
        .unwrap();
}
