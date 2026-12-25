use std::{
    collections::BTreeMap,
    io::{IoSlice, Write},
    mem::MaybeUninit,
    net::{TcpListener, TcpStream},
    os::fd::{AsFd, AsRawFd, BorrowedFd},
    sync::Arc,
    time::{Duration, Instant},
};

use berth_caps::CapSet;
use berth_hostfx::{Paths, read_start};
use berth_privd_proto::{CoreRequest, HostMode, UnitVerb};
use berth_types::{Epoch, Millis, UnixMillis, VmId};
use berth_vmm_proto::{
    Ack, AgentCommand, BackendError, ClientRole, CloseReason, CmdId, EndpointHello, ErrorKind,
    FromBackend, GuestBudget, GuestPolicy, GuestRefusal, GuestRefused, HEADER_LEN, Hosting,
    MAX_BODY, MAX_PENDING, PROTO, ProtoVersion, RunState, StreamEnd, StreamKind, ToBackend,
    VmmCommand, VmmEvent, encode,
};
use proptest::{collection::vec, prelude::*, test_runner::TestRunner};
use rustix::net::{
    RecvFlags, SendAncillaryBuffer, SendAncillaryMessage, SendFlags, recv, sendmsg,
    sockopt::{set_socket_linger, set_socket_passcred},
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    time::timeout,
};

use super::{blocking::Happening, *};
use crate::{FakeEffects, HostEffects};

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
        let (reader, writer) = split(accepted.unwrap().1);
        Proxy {
            reader,
            writer,
            vm: self.vm,
            seq: 0,
        }
    }

    async fn serve(&self) -> Proxy {
        loop {
            let mut proxy = self.accept().await;
            let hello = proxy.read().await.unwrap();
            assert!(matches!(hello, ToBackend::Hello { proto: PROTO, .. }));
            let hello = FromBackend::Hello(self.hello());
            // Fails for a client that left while it waited here.
            if proxy.writer.write(&hello, &[]).await.is_ok() {
                return proxy;
            }
        }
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

    fn policy(&self) -> GuestPolicy {
        GuestPolicy {
            incarnation: self.hello().incarnation,
            self_enabled: true,
            budget: GuestBudget::default(),
        }
    }
}

struct Proxy {
    reader: FrameReader,
    writer: FrameWriter,
    vm: VmId,
    seq: u64,
}

impl Proxy {
    async fn read(&mut self) -> Option<ToBackend> {
        let frame = timeout(SOON, self.reader.read()).await.unwrap();
        frame.ok()?.0.message().unwrap()
    }

    async fn command(&mut self) -> (CmdId, VmmCommand) {
        match self.read().await {
            Some(ToBackend::Cmd { id, cmd, vm, .. }) if vm == self.vm => (id, cmd),
            other => panic!("{other:?}"),
        }
    }

    async fn write(&mut self, message: &FromBackend) {
        self.write_with(message, &[]).await;
    }

    async fn write_with(&mut self, message: &FromBackend, fds: &[BorrowedFd<'_>]) {
        self.writer.write(message, fds).await.unwrap();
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
        let (ours, theirs) = UnixStream::pair().unwrap();
        let answer = async {
            let (id, command) = proxy.command().await;
            let VmmCommand::OpenStream {
                stream,
                kind: asked,
            } = command
            else {
                panic!("{command:?}");
            };
            assert_eq!(asked, kind);
            let result = Ok(Ack::Stream(StreamEnd::Fd { index: 0 }));
            let ack = FromBackend::Ack { id, result };
            proxy.write_with(&ack, &[theirs.as_fd()]).await;
            drop(theirs);
            stream
        };
        let (stream, _id) = tokio::join!(client.open_stream(kind.clone()), answer);
        let (mut stream, mut ours) = (stream.unwrap(), ours);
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
async fn nothing_carries_over_to_the_next_run_of_the_vm() {
    let stage = Stage::new().await;
    let (client, mut events, mut proxy) = stage.connect().await;
    client.set_guest_policy(stage.policy()).await;
    let command = client.command(VmmCommand::Pause, COMMAND);
    let restart = async {
        proxy.read().await;
        proxy.command().await;
        let old = stage.hello();
        drop(proxy);
        stage.restart().await;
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
    let refused = commands.join_next().await.unwrap().unwrap().unwrap_err();
    assert!(matches!(refused.kind, ErrorKind::ResourceExhausted(_)));
    for _ in 0..MAX_PENDING {
        let (id, _) = proxy.command().await;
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
    let request = FromBackend::GuestRequest { conn: 1 };

    // Without a policy the connection is closed.
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    proxy.write_with(&request, &[theirs.as_fd()]).await;
    drop(theirs);
    assert_eq!(ours.read(&mut [0; 8]).await.unwrap(), 0);

    client.set_guest_policy(stage.policy()).await;
    assert!(matches!(
        proxy.read().await,
        Some(ToBackend::GuestPolicy(_))
    ));
    let mut open = Vec::new();
    for _ in 0..32 {
        let (_, theirs) = UnixStream::pair().unwrap();
        proxy.write_with(&request, &[theirs.as_fd()]).await;
        let CtlEvent::Guest(stream) = next(&mut events).await else {
            panic!("no stream");
        };
        open.push(stream);
    }
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    proxy.write_with(&request, &[theirs.as_fd()]).await;
    drop(theirs);
    assert_eq!(ours.read(&mut [0; 8]).await.unwrap(), 0);

    open.pop();
    let (_ours, theirs) = UnixStream::pair().unwrap();
    proxy.write_with(&request, &[theirs.as_fd()]).await;
    assert!(matches!(next(&mut events).await, CtlEvent::Guest(_)));

    let refused = GuestRefused::new(GuestRefusal::Malformed, "GET", "/", 3);
    let message = FromBackend::GuestRefused(refused.clone());
    proxy.write(&message).await;
    assert!(matches!(next(&mut events).await, CtlEvent::Refused(got) if got == refused));
}

/// The stream shares its open file description with the proxy, which may do anything to it.
#[tokio::test]
async fn a_descriptor_that_turns_blocking_stalls_nobody() {
    let stage = Stage::new().await;
    let (client, _events, mut proxy) = stage.connect().await;
    let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
    let answer = async {
        let (id, _) = proxy.command().await;
        let result = Ok(Ack::Stream(StreamEnd::Fd { index: 0 }));
        let ack = FromBackend::Ack { id, result };
        proxy.write_with(&ack, &[theirs.as_fd()]).await;
    };
    let open = client.open_stream(StreamKind::Connect { port: 1 });
    let mut stream = tokio::join!(open, answer).0.unwrap();
    theirs.set_nonblocking(false).unwrap();
    let mut buffer = [0; 8];
    // Not ready, then ready with nothing to read after the first byte.
    for _ in 0..2 {
        let wait = Duration::from_millis(50);
        timeout(wait, stream.read(&mut buffer)).await.unwrap_err();
        (&ours).write_all(b"x").unwrap();
        assert_eq!(stream.read(&mut buffer).await.unwrap(), 1);
    }
    let flood = async { while stream.write_all(&[0; 4096]).await.is_ok() {} };
    timeout(Duration::from_millis(200), flood)
        .await
        .unwrap_err();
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
    send_fds_with(to, fds, SendFlags::empty());
}

fn send_fds_with(to: impl AsFd, fds: &[BorrowedFd<'_>], flags: SendFlags) {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(253))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    assert!(control.push(SendAncillaryMessage::ScmRights(fds)));
    sendmsg(to, &[IoSlice::new(b"x")], &mut control, flags).unwrap();
}

fn stream_of(theirs: UnixStream, closer: &Closer) -> CtlStream {
    let fd = ReceivedFd::new(theirs.into_std().unwrap().into(), closer.clone());
    CtlStream::new(fd, None).unwrap()
}

/// The runtime of these tests has one thread, so whatever blocks it takes at least [`LINGER`].
#[tokio::test]
async fn no_descriptor_stalls_the_runtime() {
    let start = Instant::now();
    let stage = Stage::new().await;

    // In place of a stream.
    let (client, _events, mut proxy) = stage.connect().await;
    let (socket, _peer) = lingering();
    let answer = async {
        let (id, _) = proxy.command().await;
        let result = Ok(Ack::Stream(StreamEnd::Fd { index: 0 }));
        let ack = FromBackend::Ack { id, result };
        proxy.write_with(&ack, &[socket.as_fd()]).await;
        drop(socket);
    };
    let open = client.open_stream(StreamKind::Connect { port: 1 });
    tokio::join!(open, answer).0.unwrap_err();
    assert!(start.elapsed() < LINGER, "in place of a stream");

    // Among more than a frame may have.
    let (ours, theirs) = UnixStream::pair().unwrap();
    let (mut reader, _writer) = split(theirs);
    let (socket, _peer) = lingering();
    send_fds(
        &ours,
        &[&[ours.as_fd(); 200][..], &[socket.as_fd()]].concat(),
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

/// The kernel closes in the thread that reads what does not fit or what the read passes by. The proxy
/// has a duplicate of every stream, with which it can bring that about.
#[tokio::test]
async fn options_of_a_socket_do_not_stall_the_runtime() {
    let start = Instant::now();

    // The credentials come first in the buffer, before the most descriptors that can be sent.
    let (ours, theirs) = UnixStream::pair().unwrap();
    set_socket_passcred(&theirs, true).unwrap();
    let mut stream = stream_of(theirs, &Closer::default());
    let (socket, _peer) = lingering();
    send_fds(
        &ours,
        &[&[ours.as_fd(); 252][..], &[socket.as_fd()]].concat(),
    );
    drop(socket);
    stream.read(&mut [0; 8]).await.unwrap_err();
    assert!(start.elapsed() < LINGER, "after the credentials");

    // An urgent byte, which a read leaves out.
    let (ours, theirs) = UnixStream::pair().unwrap();
    let (mut reader, _writer) = split(theirs);
    let (socket, _peer) = lingering();
    send_fds_with(&ours, &[socket.as_fd()], SendFlags::OOB);
    drop(socket);
    let _ = timeout(Duration::from_millis(100), reader.read()).await;
    assert!(start.elapsed() < LINGER, "with an urgent byte");

    // The proxy has read the urgent byte itself, so the stream looks empty and is not.
    let (ours, theirs) = UnixStream::pair().unwrap();
    let (socket, _peer) = lingering();
    send_fds_with(&ours, &[socket.as_fd()], SendFlags::OOB);
    drop(socket);
    recv(&theirs, &mut [0_u8; 1][..], RecvFlags::OOB).unwrap();
    drop(stream_of(theirs, &Closer::default()));
    assert!(start.elapsed() < LINGER, "in a stream that looks empty");
}

/// `SO_PASSPIDFD`, for which rustix has no function.
#[allow(unsafe_code)]
fn pass_pidfd(socket: impl AsFd) {
    unsafe extern "C" {
        fn setsockopt(fd: i32, level: i32, name: i32, value: *const i32, len: u32) -> i32;
    }
    let fd = socket.as_fd().as_raw_fd();
    // SAFETY: the value is an int that lives for the call.
    assert_eq!(unsafe { setsockopt(fd, 1, 76, &1, 4) }, 0);
}

/// Every read of a socket with this option opens a descriptor.
#[tokio::test]
async fn a_descriptor_of_the_sender_is_not_left_open() {
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    pass_pidfd(&theirs);
    let mut stream = stream_of(theirs, &Closer::default());
    ours.write_all(b"x").await.unwrap();
    stream.read(&mut [0; 8]).await.unwrap_err();
    let is_left = || {
        let files = std::fs::read_dir("/proc/self/fd").unwrap();
        files.flatten().any(|file| {
            let target = std::fs::read_link(file.path()).unwrap_or_default();
            target.to_string_lossy().contains("pidfd")
        })
    };
    let closed = async {
        while is_left() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(SOON, closed).await.unwrap();
}

fn open_files() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

/// While its descriptors are being closed, a proxy cannot send more.
#[tokio::test]
async fn descriptors_that_wait_to_be_closed_are_limited() {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let (mut reader, _writer) = split(theirs);
    let (socket, _peer) = lingering();
    let frame = encode(&FromBackend::GuestRequest { conn: 1 }).unwrap();
    let (_reader, mut writer) = split(ours);
    let sent = async {
        writer.write_frame(&frame, &[socket.as_fd()]).await.unwrap();
        drop(socket);
        let file = tempfile::tempfile().unwrap();
        loop {
            writer.write_frame(&frame, &[file.as_fd()]).await.unwrap();
        }
    };
    let mut count = 0;
    let read = async {
        while reader.read().await.is_ok() {
            count += 1;
        }
    };
    let both = async { tokio::join!(read, sent) };
    timeout(Duration::from_secs(1), both).await.unwrap_err();
    assert!((8..100).contains(&count), "{count}");
}

/// Sends as many descriptors as fit, the first of which takes long to close. Returns what must stay
/// open for that.
fn flood(to: impl AsFd) -> TcpStream {
    let (socket, peer) = lingering();
    let file = tempfile::tempfile().unwrap();
    send_fds(to, &[&[socket.as_fd()][..], &[file.as_fd(); 252]].concat());
    peer
}

#[tokio::test]
async fn the_streams_of_a_vm_are_limited_together() {
    let closer = Closer::default();
    let before = open_files();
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
    let waiting = open_files() - before - 3 * kept.len();
    assert!(waiting < 300, "{waiting}");
}

#[tokio::test]
async fn a_proxy_that_never_says_hello_is_limited_over_all_attempts() {
    let stage = Stage::new().await;
    let before = open_files();
    let closer = Closer::default();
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
    let waiting = open_files() - before - 2 * kept.len();
    assert!(waiting < 300, "{waiting}");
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
    let request = frame(&FromBackend::GuestRequest { conn: 1 });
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
        (
            "no descriptor",
            [request.clone(), request.clone()].concat(),
            0,
        ),
        ("two descriptors for one", request, 2),
        ("a descriptor for nothing", event(1), 1),
        ("too many events", (1..5000).flat_map(event).collect(), 0),
        ("too many bytes", unknown.repeat(8), 0),
    ];
    let stage = Stage::new().await;
    for (name, bytes, fds) in cases {
        let (client, mut events, mut proxy) = stage.connect().await;
        let (socket, _other) = UnixStream::pair().unwrap();
        let fds = vec![socket.as_fd(); fds];
        // Fails when the client leaves early.
        let _ = proxy.writer.write_frame(&bytes, &fds).await;
        eprintln!("{name}");
        proxy.dropped().await;
        while !matches!(next(&mut events).await, CtlEvent::Lost) {}
        leave(client, events).await;
    }
}

#[tokio::test]
async fn a_descriptor_must_be_a_stream() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("listening");
    let listener = std::os::unix::net::UnixListener::bind(path).unwrap();
    let file = tempfile::tempfile().unwrap();
    let datagram = std::os::unix::net::UnixDatagram::unbound().unwrap();
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let stage = Stage::new().await;
    for fd in [
        file.as_fd(),
        datagram.as_fd(),
        tcp.as_fd(),
        listener.as_fd(),
    ] {
        let (client, events, mut proxy) = stage.connect().await;
        let answer = async {
            let (id, _) = proxy.command().await;
            let result = Ok(Ack::Stream(StreamEnd::Fd { index: 0 }));
            let ack = FromBackend::Ack { id, result };
            proxy.write_with(&ack, &[fd]).await;
            proxy.dropped().await;
        };
        let open = client.open_stream(StreamKind::Connect { port: 1 });
        let stream = tokio::join!(open, answer).0;
        assert_eq!(stream.unwrap_err().kind, ErrorKind::Protocol);
        leave(client, events).await;
    }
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
    let connect = || CtlClient::connect(stage.host.clone(), stage.vm, ClientRole::Controller);
    let mut wrong_vm = stage.hello();
    wrong_vm.vm = VmId::new(UnixMillis(3), [3; 10]);
    let mut wrong_version = stage.hello();
    wrong_version.proto = ProtoVersion { major: 9, minor: 0 };
    let reason = CloseReason::Refused;
    for (reply, wanted) in [
        (FromBackend::Hello(wrong_vm), "does not serve"),
        (FromBackend::Hello(wrong_version), "another version"),
        (FromBackend::Closing { reason }, "Refused"),
        (FromBackend::GuestRequest { conn: 1 }, "hello"),
    ] {
        let proxy = async {
            loop {
                let mut proxy = stage.accept().await;
                proxy.read().await;
                let (socket, _) = UnixStream::pair().unwrap();
                let fds: &[_] = match &reply {
                    FromBackend::GuestRequest { .. } => &[socket.as_fd()],
                    _ => &[],
                };
                proxy.write_with(&reply, fds).await;
            }
        };
        let error = tokio::select! {
            result = connect() => result.err().unwrap(),
            () = proxy => unreachable!(),
        };
        assert!(error.to_string().contains(wanted), "{error}");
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

/// berth-vmctl's way in: a real socket, and no runtime of its own.
#[test]
fn the_blocking_client_talks_to_a_real_socket() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let stage = runtime.block_on(Stage::new());
    let paths = stage.host.paths().clone();
    let socket = paths.control_socket(&stage.vm);
    let (hello, vm) = (stage.hello(), stage.vm);
    runtime.spawn(async move {
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let (reader, writer) = split(listener.accept().await.unwrap().0);
        let mut proxy = Proxy {
            reader,
            writer,
            vm,
            seq: 0,
        };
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
        let (socket, _other) = UnixStream::pair().unwrap();
        // Fails when the client leaves early.
        let _ = proxy
            .writer
            .write_frame(&bytes, &vec![socket.as_fd(); fds])
            .await;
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
