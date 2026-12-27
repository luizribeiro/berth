//! The executor runs in user mode here, because system mode needs root. What it refuses has tests
//! of its own in berth-hostfx.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    thread::JoinHandle,
    time::Instant,
};

use berth_hostfx::{Bundle, MemoryUnits, Paths, prepare_user};
use berth_privd_proto::{
    AdmitImage, HostMode, HostReply, MAX_FRAME, PROTO, PoolId, UnitVerb, VolumeOp,
};
use berth_types::{GiB, ImageFormat, Millis, OperationId, Sha256, UnixMillis, VmId, VolumeId};
use proptest::prelude::*;
use tempfile::TempDir;

use super::*;

const PATIENCE: Duration = Duration::from_secs(20);

#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<String>>>);

impl Lines {
    fn all(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    fn wait_for(&self, text: &str) {
        let start = Instant::now();
        while !self.all().iter().any(|line| line.contains(text)) {
            assert!(
                start.elapsed() < PATIENCE,
                "{text:?} not in {:?}",
                self.all()
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Log for Lines {
    fn line(&self, level: Level, text: &str) {
        self.0.lock().unwrap().push(format!("{level}{text}"));
    }
}

struct Privd {
    root: TempDir,
    log: Lines,
    thread: JoinHandle<io::Result<()>>,
}

const PATIENT: Limits = Limits {
    idle: PATIENCE,
    connections: 3,
    settled: PATIENCE,
};

fn me() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn executor(root: &Path) -> Executor<MemoryUnits> {
    let env = BTreeMap::from([
        ("HOME".to_owned(), "/home/me".to_owned()),
        ("XDG_RUNTIME_DIR".to_owned(), "/run/user/1000".to_owned()),
    ]);
    let paths = Paths::new(HostMode::User, None, &env).unwrap().under(root);
    prepare_user(&paths).unwrap();
    let bundle = Bundle::placeholder(&paths.daemon()).unwrap();
    Executor::new(paths, bundle, MemoryUnits::default())
}

impl Privd {
    fn start(half: Half, client: u32, limits: Limits) -> Self {
        let root = tempfile::tempdir().unwrap();
        let log = Lines::default();
        let server = Server::logging_to(
            executor(root.path()),
            half,
            client,
            limits,
            Box::new(log.clone()),
        );
        let listener = UnixListener::bind(root.path().join("privd.sock")).unwrap();
        let thread = std::thread::spawn(move || server.serve(&listener));
        Self { root, log, thread }
    }

    fn socket(&self) -> PathBuf {
        self.root.path().join("privd.sock")
    }

    fn connect(&self) -> Client {
        let stream = UnixStream::connect(self.socket()).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        Client {
            stream,
            replies: FrameBuffer::default(),
        }
    }

    fn greeted(&self, hello: impl Into<HostRequest>) -> Client {
        let mut client = self.connect();
        client.call(hello).unwrap();
        client
    }
}

struct Client {
    stream: UnixStream,
    replies: FrameBuffer,
}

impl Client {
    /// `None` when the other side hung up.
    fn reply(&mut self) -> Option<HostResult> {
        let mut chunk = [0; 4096];
        loop {
            if let Some(result) = self.replies.take().unwrap() {
                return Some(result);
            }
            match self.stream.read(&mut chunk) {
                Ok(0) => return None,
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => return None,
                read => self.replies.push(&chunk[..read.unwrap()]),
            }
        }
    }

    #[track_caller]
    fn call(&mut self, request: impl Into<HostRequest>) -> HostResult {
        let request = request.into();
        self.stream.write_all(&encode(&request).unwrap()).unwrap();
        self.reply().expect("no answer")
    }

    #[track_caller]
    fn refused(&mut self, request: impl Into<HostRequest>) -> RefusalKind {
        self.call(request).unwrap_err().kind
    }
}

const CORE: CoreRequest = CoreRequest::Hello { proto: PROTO };
const STORAGE: StorageRequest = StorageRequest::Hello { proto: PROTO };

fn vm() -> VmId {
    VmId::new(UnixMillis(1), [1; 10])
}

fn pool() -> PoolId {
    PoolId("default".parse().unwrap())
}

fn volume(n: u8) -> VolumeId {
    VolumeId::new(UnixMillis(1), [n; 10])
}

fn put(path: Option<&str>) -> StorageRequest {
    StorageRequest::PutPool {
        pool: pool(),
        path: path.map(Into::into),
    }
}

fn admit(staged: &str) -> StorageRequest {
    StorageRequest::AdmitImage(AdmitImage {
        pool: pool(),
        staged: staged.parse().unwrap(),
        sha256: Sha256::of(b"what it should be"),
        format: ImageFormat::Raw,
        virtual_size: 1,
    })
}

#[test]
fn only_the_account_of_berthd_is_served() {
    let privd = Privd::start(Half::Core, me() + 1, PATIENT);
    let mut client = privd.connect();
    // Hanging up may come first.
    let _ = client
        .stream
        .write_all(&encode(&HostRequest::from(CORE)).unwrap());
    assert_eq!(client.reply(), None);
    privd
        .log
        .wait_for(&format!("uid={}: only berthd is served", me()));
    assert!(privd.log.all().iter().all(|line| !line.contains("hello")));
}

#[test]
fn each_instance_serves_its_own_half() {
    let list = || CoreRequest::UnitStates;
    let usage = || VolumeOp::Usage { pool: pool() };

    let core = Privd::start(Half::Core, me(), PATIENT);
    let mut client = core.greeted(CORE);
    assert_eq!(client.refused(usage()), RefusalKind::WrongInstance);
    assert_eq!(client.refused(STORAGE), RefusalKind::WrongInstance);
    assert_eq!(client.call(list()), Ok(HostReply::Units(Vec::new())));

    let storage = Privd::start(Half::Storage, me(), PATIENT);
    let mut client = storage.connect();
    assert_eq!(client.refused(CORE), RefusalKind::WrongInstance);
    client.call(STORAGE).unwrap();
    assert_eq!(client.refused(list()), RefusalKind::WrongInstance);
    assert_eq!(client.call(put(None)), Ok(HostReply::Done));
    client.call(usage()).unwrap();
}

#[test]
fn a_move_block_survives_a_lost_connection_and_a_late_release() {
    let privd = Privd::start(Half::Core, me(), PATIENT);
    let vm = vm();
    let first = OperationId::new(UnixMillis(1), [1; 10]);
    let next = OperationId::new(UnixMillis(2), [2; 10]);
    let block = |operation| CoreRequest::BlockMove { vm, operation };
    let release = |operation| CoreRequest::ReleaseMove { vm, operation };
    let mut client = privd.greeted(CORE);
    client.call(CoreRequest::AllocateUid { vm }).unwrap();
    assert_eq!(client.call(block(first)), Ok(HostReply::Done));
    drop(client);

    let mut client = privd.greeted(CORE);
    assert_eq!(client.call(block(first)), Ok(HostReply::Done));
    assert_eq!(client.refused(block(next)), RefusalKind::Busy);
    assert_eq!(client.refused(release(next)), RefusalKind::Busy);
    assert_eq!(client.call(release(first)), Ok(HostReply::Done));
    assert_eq!(client.call(release(first)), Ok(HostReply::Done));
    client.call(block(next)).unwrap();
    assert_eq!(client.refused(release(first)), RefusalKind::Busy);
    assert_eq!(
        client.refused(CoreRequest::Forget { vm }),
        RefusalKind::Busy
    );
    client.call(release(next)).unwrap();
    client.call(CoreRequest::Forget { vm }).unwrap();
    privd
        .log
        .wait_for(&format!("block-move vm={vm} operation={first}"));
    privd
        .log
        .wait_for(&format!("release-move vm={vm} operation={next}"));
}

#[test]
fn nothing_happens_before_a_hello_of_the_right_version() {
    let privd = Privd::start(Half::Core, me(), PATIENT);
    let mut client = privd.connect();
    let allocate = CoreRequest::AllocateUid { vm: vm() };
    assert_eq!(client.refused(allocate.clone()), RefusalKind::Unsupported);
    let other = CoreRequest::Hello { proto: PROTO + 1 };
    assert_eq!(client.refused(other), RefusalKind::Unsupported);
    assert_eq!(client.refused(allocate.clone()), RefusalKind::Unsupported);
    client.call(CORE).unwrap();
    assert_eq!(client.call(allocate), Ok(HostReply::Uid(me())));
}

#[test]
fn it_makes_room_for_the_installed_version_when_berthd_speaks_another_protocol() {
    let settled = Duration::from_millis(300);
    let start = Instant::now();
    let privd = Privd::start(Half::Core, me(), Limits { settled, ..PATIENT });
    let mut good = privd.greeted(CORE);
    let refused = privd
        .connect()
        .call(CoreRequest::Hello { proto: PROTO + 1 });
    let refusal = refused.unwrap_err();
    assert_eq!(refusal.kind, RefusalKind::Unsupported);
    let versions = format!("speaks protocol {PROTO}, and berthd {}", PROTO + 1);
    assert!(refusal.message.contains(&versions), "{refusal}");
    good.call(CoreRequest::UnitStates).unwrap();

    // The one that finds nobody any more waits in the socket for the next process.
    while !privd.thread.is_finished() {
        assert!(start.elapsed() < PATIENCE);
        UnixStream::connect(privd.socket()).ok();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(start.elapsed() >= settled);
    privd.thread.join().unwrap().unwrap();
}

/// One request for each kind of refusal that the executor has, except a full disk.
#[test]
fn what_the_executor_refuses_reaches_the_client() {
    let privd = Privd::start(Half::Storage, me(), PATIENT);
    let mut client = privd.greeted(STORAGE);
    let blank = VolumeOp::CreateBlank {
        id: volume(1),
        vm: None,
        pool: pool(),
        size: GiB(1),
    };
    assert_eq!(client.refused(put(Some("/etc"))), RefusalKind::Invalid);
    assert_eq!(client.refused(blank.clone()), RefusalKind::Missing);
    client.call(put(None)).unwrap();
    client.call(blank.clone()).unwrap();
    let attach = |vm| VolumeOp::Attach { id: volume(1), vm };
    assert_eq!(client.refused(attach(vm())), RefusalKind::Missing);
    let other = VmId::new(UnixMillis(1), [2; 10]);
    let core = executor(privd.root.path());
    for vm in [vm(), other] {
        core.handle(CoreRequest::AllocateUid { vm }.into()).unwrap();
    }
    client.call(attach(vm())).unwrap();
    assert_eq!(client.refused(attach(other)), RefusalKind::NotOwned);
    assert_eq!(client.refused(blank), RefusalKind::Exists);
    let drop_pool = StorageRequest::DropPool { pool: pool() };
    assert_eq!(client.refused(drop_pool), RefusalKind::Busy);

    assert_eq!(client.refused(admit("absent")), RefusalKind::Io);
    let staging = privd
        .root
        .path()
        .join("home/me/.local/state/berth/default/pools/default/staging");
    std::fs::write(staging.join("other"), b"what it is").unwrap();
    assert_eq!(client.refused(admit("other")), RefusalKind::DigestMismatch);

    let core = Privd::start(Half::Core, me(), PATIENT);
    let mut client = core.greeted(CORE);
    let start = CoreRequest::Unit {
        vm: vm(),
        verb: UnitVerb::Start,
    };
    assert_eq!(client.refused(start), RefusalKind::Missing);
}

#[test]
fn a_broken_frame_ends_the_connection() {
    let privd = Privd::start(Half::Core, me(), PATIENT);
    let oversized = u32::try_from(MAX_FRAME + 1).unwrap().to_be_bytes();
    let unknown = [0, 0, 0, 1, 0xff];
    for bytes in [&oversized[..], &unknown[..]] {
        let mut client = privd.greeted(CORE);
        client.stream.write_all(bytes).unwrap();
        let refusal = client.reply().unwrap().unwrap_err();
        assert_eq!(refusal.kind, RefusalKind::Invalid);
        assert_eq!(client.reply(), None);
    }
    privd.greeted(CORE).call(CoreRequest::UnitStates).unwrap();
}

#[test]
fn a_second_client_is_served_while_the_first_is_silent() {
    let privd = Privd::start(Half::Core, me(), PATIENT);
    let mut clients: Vec<_> = (0..PATIENT.connections)
        .map(|_| privd.greeted(CORE))
        .collect();
    clients[0].stream.write_all(&[0, 0]).unwrap();
    clients[1].call(CoreRequest::UnitStates).unwrap();

    assert_eq!(privd.connect().reply(), None, "one too many");
    privd.log.wait_for("too many connections");
    drop(clients);
    let start = Instant::now();
    loop {
        let mut client = privd.connect();
        let _ = client
            .stream
            .write_all(&encode(&HostRequest::from(CORE)).unwrap());
        if client.reply().is_some() {
            break;
        }
        assert!(start.elapsed() < PATIENCE);
    }
}

#[test]
fn it_leaves_when_nobody_needs_it() {
    let limits = Limits {
        idle: Duration::from_millis(100),
        ..PATIENT
    };
    let privd = Privd::start(Half::Core, me(), limits);
    let mut client = privd.greeted(CORE);
    assert_eq!(client.reply(), None);
    privd.thread.join().unwrap().unwrap();
}

#[test]
fn the_log_has_every_request_and_no_secret() {
    let privd = Privd::start(Half::Storage, me(), PATIENT);
    let mut client = privd.greeted(STORAGE);
    let seed = VolumeOp::WriteSeed {
        id: volume(2),
        vm: vm(),
        pool: pool(),
        iso: b"password: hunter2".to_vec(),
    };
    client.call(seed).unwrap_err();
    client.call(put(Some("/srv/x\n<6>#9 done"))).unwrap_err();
    let lines = privd.log.all();
    assert_eq!(lines.len(), 6, "{lines:#?}");
    assert_eq!(lines[0], format!("<7>#1 hello proto={PROTO}"));
    assert!(lines[2].starts_with("<6>#2 write-seed"));
    assert!(lines[2].ends_with("bytes=17"));
    assert!(lines[3].starts_with("<4>#2 refused Missing"));
    assert!(lines[5].starts_with("<4>#3 refused Invalid"));
    assert!(lines.iter().all(|line| !line.contains('\n')));
    assert!(!format!("{lines:?}").contains("hunter2"));
}

#[test]
fn a_request_that_changes_something_is_never_a_debug_line() {
    let operation = OperationId::new(UnixMillis(3), [3; 10]);
    let changes: [HostRequest; 9] = [
        CoreRequest::BlockMove {
            vm: vm(),
            operation,
        }
        .into(),
        CoreRequest::ReleaseMove {
            vm: vm(),
            operation,
        }
        .into(),
        CoreRequest::AllocateUid { vm: vm() }.into(),
        CoreRequest::Forget { vm: vm() }.into(),
        CoreRequest::Relay { run: true }.into(),
        CoreRequest::Unit {
            vm: vm(),
            verb: UnitVerb::Stop {
                graceful: Millis(1),
            },
        }
        .into(),
        put(None).into(),
        VolumeOp::Remove { id: volume(1) }.into(),
        admit("image").into(),
    ];
    for request in changes {
        assert_eq!(log::level(&request), Level::Info, "{request:?}");
    }
    assert_eq!(log::level(&CoreRequest::UnitStates.into()), Level::Debug);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Whatever arrives, the process goes on and answers the next client.
    #[test]
    fn hostile_bytes_do_no_harm(
        chunks in prop::collection::vec(prop::collection::vec(any::<u8>(), 1..200), 1..6),
        framed in any::<bool>(),
    ) {
        static PRIVD: std::sync::OnceLock<Privd> = std::sync::OnceLock::new();
        // A client that hung up counts until its thread has noticed.
        let limits = Limits { connections: usize::MAX, ..PATIENT };
        let privd = PRIVD.get_or_init(|| Privd::start(Half::Storage, me(), limits));
        let mut client = privd.greeted(STORAGE);
        for chunk in &chunks {
            let mut bytes = Vec::new();
            if framed {
                bytes.extend(u32::try_from(chunk.len()).unwrap().to_be_bytes());
            }
            bytes.extend(chunk);
            // It may have hung up already.
            let _ = client.stream.write_all(&bytes);
        }
        client.stream.shutdown(std::net::Shutdown::Write).unwrap_or_default();
        while client.reply().is_some() {}
        drop(client);
        privd.greeted(STORAGE);
    }
}
