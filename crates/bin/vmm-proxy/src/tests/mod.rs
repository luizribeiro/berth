//! The whole proxy over real sockets, with a VMM, a sidecar and a guest that the tests play.

mod agent;
mod console;
mod control;
mod guest;
#[cfg(target_os = "macos")]
mod hvf;
#[cfg(target_os = "macos")]
mod vz;

use std::{cell::RefCell, collections::BTreeMap, io, rc::Rc, sync::Arc, time::Duration};

use async_trait::async_trait;
use berth_agent_proto::ApiKey;
use berth_backend_fake::{FakeFacts, FakeLower, FakeOut, FakePlan, FakeTranslate, FakeVmm, Mood};
use berth_host::{
    HostEffects,
    ctl::{CtlClient, CtlEvent, CtlEvents},
};
use berth_hostfx::{Paths, StartRecord, prepare_runtime, write_exit, write_start};
use berth_lower::{ControlPlan, Lower, LowerInput, props};
use berth_privd_proto::{ExitRecord, HostMode, HostRequest, HostResult, SocketFile};
use berth_translate::{ChannelId, Happening, Vmm, campaign::Simulation};
use berth_types::{Arch, Generation, Incarnation, Millis, UnixMillis, VmId};
use berth_vmm_proto::{
    ClientRole, CloseReason, GuestBudget, GuestPolicy, Observed, RunState, VmmEvent,
    model::{FaultClass, GuestAction},
};
use proptest::{
    strategy::{Strategy, ValueTree},
    test_runner::TestRunner,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream, unix::OwnedWriteHalf},
    sync::{mpsc, oneshot, watch},
    task::{JoinHandle, LocalSet, spawn_local},
    time::{Instant, sleep, timeout},
};

use crate::{hub::Site, serve_backend, serve_runs};

/// Other builds may have the machine at the same time.
const SOON: Duration = Duration::from_secs(60);
const COMMAND: Millis = Millis(10_000);
const CONTROL: ControlPlan = ControlPlan::Qmp {
    control: SocketFile::Qmp,
    events: SocketFile::Events,
};

/// Reaches the proxy's real socket, and nothing else.
struct Host(Paths);

#[async_trait]
impl HostEffects for Host {
    async fn call(&self, request: HostRequest) -> HostResult {
        panic!("{request:?}")
    }

    async fn connect_ctl(&self, vm: VmId) -> io::Result<UnixStream> {
        UnixStream::connect(self.0.control_socket(&vm)).await
    }

    fn paths(&self) -> &Paths {
        &self.0
    }
}

struct Rig {
    _root: TempDir,
    host: Arc<Host>,
    vm: VmId,
    plan: FakePlan,
    vmm: Option<TestVmm>,
    /// Once it was greeted.
    agent: Option<(agent::Guest, ApiKey)>,
    runs: u8,
}

/// A proxy that runs until it is dropped, which is what a crash looks like to everyone else.
struct Proxy {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Proxy {
    async fn stop(mut self) {
        self.stop.send_replace(true);
        within(&mut self.task).await.unwrap();
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Rig {
    fn new() -> Self {
        // The path of a socket must be short.
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let env = BTreeMap::from([
            ("HOME".to_owned(), "/home/me".to_owned()),
            ("XDG_RUNTIME_DIR".to_owned(), "/run".to_owned()),
        ]);
        let paths = Paths::new(HostMode::User, None, &env)
            .unwrap()
            .under(root.path());
        let vm = VmId::new(UnixMillis(1), [1; 10]);
        let uid = paths.uid_file(&vm);
        std::fs::create_dir_all(uid.parent().unwrap()).unwrap();
        std::fs::write(uid, rustix::process::geteuid().as_raw().to_string()).unwrap();
        prepare_runtime(&paths, &vm).unwrap();
        Self {
            _root: root,
            host: Arc::new(Host(paths)),
            vm,
            plan: plan(),
            vmm: None,
            agent: None,
            runs: 0,
        }
    }

    /// With a VMM that waits for `Bringup`, and a proxy.
    async fn started() -> (Self, Proxy) {
        let mut rig = Self::new();
        rig.start_vmm();
        let proxy = rig.start_proxy().await;
        (rig, proxy)
    }

    fn paths(&self) -> &Paths {
        &self.host.0
    }

    fn incarnation(&self) -> Incarnation {
        Incarnation::new(UnixMillis(1), [self.runs; 10])
    }

    fn start_vmm(&mut self) {
        self.launch();
        self.vmm = Some(TestVmm::start(self));
    }

    /// What the launcher does first. The sockets of the new run do not exist yet, and those of the
    /// run before may still be there.
    fn launch(&mut self) {
        self.vmm = None;
        self.runs += 1;
        let record = StartRecord {
            incarnation: self.incarnation(),
            generation: Generation(1),
        };
        write_start(self.paths(), &self.vm, &record).unwrap();
    }

    /// What berth-vmctl does after a VMM that ended by itself.
    fn crash(&self) {
        let record = ExitRecord {
            incarnation: self.incarnation(),
            code: None,
            signal: Some(11),
            oom: false,
            at: UnixMillis(1),
            stop: None,
        };
        write_exit(self.paths(), &self.vm, &record).unwrap();
    }

    fn vmm(&mut self) -> &mut TestVmm {
        self.vmm.as_mut().unwrap()
    }

    /// Returns once clients can connect.
    async fn start_proxy(&self) -> Proxy {
        self.start_proxy_with(async |_| Ok(())).await
    }

    /// `check` says whether a run can be served.
    async fn start_proxy_with(
        &self,
        check: impl AsyncFn(StartRecord) -> anyhow::Result<()> + 'static,
    ) -> Proxy {
        let (stop, stopped) = watch::channel(false);
        let (ready, started) = oneshot::channel();
        let ready = || ready.send(()).unwrap();
        let (paths, vm, plan) = (self.paths().clone(), self.vm, self.plan.clone());
        let task = spawn_local(async move {
            let run = async |site: &Site, start, waiting| {
                check(start).await?;
                serve_backend::<FakeTranslate>(site, &plan, CONTROL, start, waiting).await
            };
            serve_runs(paths, vm, stopped, ready, run).await.unwrap();
        });
        within(started).await.unwrap();
        Proxy { stop, task }
    }

    async fn connect_as(&self, role: ClientRole) -> (CtlClient, CtlEvents) {
        let host = self.host.clone();
        CtlClient::connect(host, self.vm, role).await.unwrap()
    }

    async fn connect(&self) -> (CtlClient, CtlEvents) {
        self.connect_as(ClientRole::Controller).await
    }

    fn policy(&self) -> GuestPolicy {
        GuestPolicy {
            incarnation: self.incarnation(),
            self_enabled: true,
            budget: GuestBudget::default(),
        }
    }
}

fn plan() -> FakePlan {
    let spec = props::spec(Arch::X86_64);
    let spec = spec.new_tree(&mut TestRunner::deterministic()).unwrap();
    let facts = props::facts::<FakeLower>(Arch::X86_64, FakeFacts::default());
    let input = LowerInput {
        spec: &spec.current(),
        facts: &facts,
    };
    let plan = FakeLower::lower(&input).unwrap().native;
    plan.with_mood(Mood::Nominal)
}

async fn within<T>(future: impl Future<Output = T>) -> T {
    timeout(SOON, future).await.expect("it takes too long")
}

/// Waits for an event that `pick` accepts, and forgets the others.
async fn event<T>(events: &mut CtlEvents, pick: impl Fn(CtlEvent) -> Option<T>) -> T {
    within(async {
        loop {
            let event = events.next().await.expect("the client is gone");
            if let Some(picked) = pick(event) {
                return picked;
            }
        }
    })
    .await
}

async fn observed(events: &mut CtlEvents) -> Observed {
    event(events, |event| match event {
        CtlEvent::Event(VmmEvent::Observed(observed)) => Some(observed),
        _ => None,
    })
    .await
}

async fn state(events: &mut CtlEvents, wanted: &RunState) {
    event(events, |event| match event {
        CtlEvent::Event(VmmEvent::State(run)) if run == *wanted => Some(()),
        CtlEvent::Event(VmmEvent::Observed(observed)) if observed.run == *wanted => Some(()),
        _ => None,
    })
    .await;
}

/// Writes until the other side has read nothing for a while. Returns how much that was.
async fn fill(stream: &mut (impl AsyncWriteExt + Unpin), piece: &[u8]) -> usize {
    let mut total = 0;
    while let Ok(written) = timeout(Duration::from_millis(300), stream.write(piece)).await {
        total += written.unwrap();
    }
    total
}

async fn stream_closed(events: &mut CtlEvents) -> CloseReason {
    event(events, |event| match event {
        CtlEvent::Event(VmmEvent::StreamClosed { reason, .. }) => Some(reason),
        _ => None,
    })
    .await
}

async fn local<F: Future>(test: F) -> F::Output {
    LocalSet::new().run_until(test).await
}

/// The sockets that a VMM and its sidecar have, and what is behind them.
struct TestVmm {
    vmm: Rc<RefCell<FakeVmm>>,
    clock: Instant,
    changed: Rc<tokio::sync::Notify>,
    /// Connections to the serial port, as the guest sees them.
    serial: UnixListener,
    /// Requests of the host for a port of the guest, before they are answered.
    sidecar: Option<Sidecar>,
    /// Connections that the proxy made to the control socket so far.
    dials: watch::Receiver<u32>,
    _task: Abort,
}

struct Abort(JoinHandle<()>);

impl Drop for Abort {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn listen(rig: &Rig, socket: SocketFile) -> UnixListener {
    let path = rig.paths().vm_socket(&rig.vm, socket);
    let _ = std::fs::remove_file(&path);
    UnixListener::bind(path).unwrap()
}

impl TestVmm {
    fn start(rig: &Rig) -> Self {
        let vmm = Rc::new(RefCell::new(FakeVmm::new(&rig.plan)));
        let changed = Rc::new(tokio::sync::Notify::new());
        let clock = Instant::now();
        let (dialled, dials) = watch::channel(0);
        let run = VmmTask {
            vmm: vmm.clone(),
            changed: changed.clone(),
            clock,
            control: listen(rig, SocketFile::Qmp),
            events: listen(rig, SocketFile::Events),
            dialled,
            paths: rig.paths().clone(),
            vm: rig.vm,
            incarnation: rig.incarnation(),
        };
        Self {
            vmm,
            clock,
            changed,
            serial: listen(rig, SocketFile::Serial),
            sidecar: Some(Sidecar(listen(rig, SocketFile::VsockBase))),
            dials,
            _task: Abort(spawn_local(run.serve())),
        }
    }

    async fn serial(&self) -> UnixStream {
        within(self.serial.accept()).await.unwrap().0
    }

    fn act(&self, act: impl FnOnce(&mut FakeVmm, Millis)) {
        let now = Millis(self.clock.elapsed().as_millis() as u64);
        act(&mut self.vmm.borrow_mut(), now);
        self.changed.notify_one();
    }

    fn guest(&self, action: GuestAction) {
        self.act(|vmm, now| vmm.guest(now, action));
    }

    fn kill(&self) {
        self.act(|vmm, now| vmm.fault(now, FaultClass::KillVmm));
    }
}

struct Sidecar(UnixListener);

impl Sidecar {
    /// The next time that the host asks for a port. Agrees to it.
    async fn accept(&self) -> (u32, UnixStream) {
        loop {
            let (mut stream, _) = within(self.0.accept()).await.unwrap();
            let mut line = Vec::new();
            while line.last() != Some(&b'\n') {
                line.push(stream.read_u8().await.unwrap());
            }
            let line = String::from_utf8(line).unwrap();
            let port = line.trim_end().strip_prefix("CONNECT ").unwrap();
            let port = port.parse().unwrap();
            // Fails for one that waited here for longer than the host does.
            if stream.write_all(b"OK 1024\n").await.is_ok() {
                return (port, stream);
            }
        }
    }
}

struct VmmTask {
    vmm: Rc<RefCell<FakeVmm>>,
    changed: Rc<tokio::sync::Notify>,
    clock: Instant,
    control: UnixListener,
    events: UnixListener,
    dialled: watch::Sender<u32>,
    paths: Paths,
    vm: VmId,
    incarnation: Incarnation,
}

impl VmmTask {
    async fn serve(self) {
        let mut writers = BTreeMap::<ChannelId, OwnedWriteHalf>::new();
        // Until the VMM has said goodbye to the connection before.
        let mut coming = BTreeMap::new();
        let (sender, mut messages) = mpsc::unbounded_channel::<(ChannelId, FakeOut)>();
        let now = || Millis(self.clock.elapsed().as_millis() as u64);
        let read = |channel, stream: UnixStream| {
            let (reader, writer) = stream.into_split();
            let sender = sender.clone();
            spawn_local(async move {
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let _ = sender.send((channel, serde_json::from_str(&line).unwrap()));
                }
            });
            writer
        };
        loop {
            loop {
                let happening = self.vmm.borrow_mut().next(now());
                match happening {
                    None => break,
                    Some(Happening::Connected(channel)) => {
                        writers.extend(coming.remove_entry(&channel));
                    }
                    Some(Happening::Message(channel, message)) => {
                        let mut line = serde_json::to_vec(&message).unwrap();
                        line.push(b'\n');
                        if let Some(writer) = writers.get_mut(&channel) {
                            let _ = writer.write_all(&line).await;
                        }
                    }
                    Some(Happening::Closed(channel, _)) => drop(writers.remove(&channel)),
                    Some(Happening::Exited(exit)) => {
                        writers.clear();
                        let record = ExitRecord {
                            incarnation: self.incarnation,
                            code: exit.code,
                            signal: exit.signal,
                            oom: exit.oom,
                            at: UnixMillis(1),
                            stop: None,
                        };
                        write_exit(&self.paths, &self.vm, &record).unwrap();
                        return;
                    }
                }
            }
            let next = self.vmm.borrow().poll_timeout();
            let next = next.map_or(SOON, |at| {
                Duration::from_millis(at.0.saturating_sub(now().0).max(1))
            });
            let (channel, stream) = tokio::select! {
                Ok((stream, _)) = self.control.accept() => (ChannelId::Control, stream),
                Ok((stream, _)) = self.events.accept() => (ChannelId::Events, stream),
                Some((channel, message)) = messages.recv() => {
                    self.vmm.borrow_mut().receive(now(), channel, message);
                    continue;
                }
                () = self.changed.notified() => continue,
                () = sleep(next) => continue,
            };
            coming.insert(channel, read(channel, stream));
            if channel == ChannelId::Control {
                self.dialled.send_modify(|dials| *dials += 1);
            }
            self.vmm.borrow_mut().dial(now(), channel);
        }
    }
}
