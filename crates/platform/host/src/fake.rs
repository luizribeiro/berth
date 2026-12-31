use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::SystemTime,
};

use async_trait::async_trait;
use roost_hostfx::{
    Bundle, Executor, HostError, MemoryUnits, Paths, StartRecord, UnitKind, current_launch,
    prepare_runtime, prepare_user, read_start, write_exit, write_start,
};
use roost_privd_proto::{
    ActiveState, ArchiveKind, CoreRequest, ExitRecord, HostRefusal, HostReply, HostRequest,
    HostResult, StopStep, UnitVerb,
};
use roost_types::{Arch, Incarnation, MiB, Millis, UnixMillis, VmId};
use tokio::{net::UnixStream, sync::mpsc};
use zeroize::Zeroizing;

use crate::{HostEffects, local::Local};

/// The CPUs and memory of every pretended host, so that they do not depend on the machine under it.
/// There are enough for the tests that make many VMs.
const CPU_THREADS: u16 = 128;
const MEMORY: MiB = MiB(64 * 1024);

/// Real files and pretended units: everything but the VMs themselves behaves as in user mode. For
/// tests and `--backend fake`.
pub struct FakeEffects {
    arch: Option<Arch>,
    local: Local<MemoryUnits>,
    state: Mutex<State>,
    proxies: mpsc::UnboundedSender<(VmId, UnixStream)>,
    accepted: tokio::sync::Mutex<mpsc::UnboundedReceiver<(VmId, UnixStream)>>,
    clock: Box<dyn Fn() -> UnixMillis + Send + Sync>,
}

#[derive(Default)]
struct State {
    requests: Vec<HostRequest>,
    refusals: Vec<(Matcher, HostRefusal)>,
    starts: BTreeMap<VmId, u64>,
    deaf: BTreeSet<VmId>,
    archiver: Option<Arc<dyn Archiver>>,
    archives: BTreeMap<VmId, ArchiveKind>,
    archive_tasks: BTreeMap<VmId, Arc<tokio::sync::Mutex<()>>>,
}

/// Plays roost-archive.
pub trait Archiver: Send + Sync {
    /// Reads or writes the disks of a VM, on a thread of its own.
    fn serve(
        &self,
        paths: &Paths,
        vm: VmId,
        kind: ArchiveKind,
        stream: std::os::unix::net::UnixStream,
    );
    fn encrypt(&self, args: &[&str], input: &[u8]) -> io::Result<Zeroizing<Vec<u8>>>;
}

type Matcher = Box<dyn Fn(&HostRequest) -> bool + Send>;

impl FakeEffects {
    pub fn new(paths: Paths) -> Result<Self, HostError> {
        prepare_user(&paths)?;
        let bundle = Bundle::placeholder(&paths.daemon())?;
        let (proxies, accepted) = mpsc::unbounded_channel();
        Ok(Self {
            arch: None,
            local: Local::new(Executor::new(paths, bundle, MemoryUnits::default())),
            state: Mutex::default(),
            proxies,
            accepted: tokio::sync::Mutex::new(accepted),
            clock: Box::new(now),
        })
    }

    /// The host notes when a VM starts and ends by this clock, for a test that moves its own.
    #[must_use]
    pub fn with_clock(mut self, clock: impl Fn() -> UnixMillis + Send + Sync + 'static) -> Self {
        self.clock = Box::new(clock);
        self
    }

    #[must_use]
    pub fn with_arch(mut self, arch: Arch) -> Self {
        self.arch = Some(arch);
        self
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn executor(&self) -> &Executor<MemoryUnits> {
        self.local.executor()
    }

    /// Everything that was asked for, in order.
    pub fn requests(&self) -> Vec<HostRequest> {
        self.state().requests.clone()
    }

    /// Refuses the next request that matches, once, without any effect.
    pub fn refuse_next(
        &self,
        matches: impl Fn(&HostRequest) -> bool + Send + 'static,
        refusal: HostRefusal,
    ) {
        self.state().refusals.push((Box::new(matches), refusal));
    }

    /// The other end of each [`HostEffects::connect_ctl`], for whoever plays the VM's proxy.
    pub async fn accept_ctl(&self) -> Option<(VmId, UnixStream)> {
        self.accepted.lock().await.recv().await
    }

    /// Who reads and writes disks. Without somebody there are no backups.
    pub fn play_archive(&self, archiver: impl Archiver + 'static) {
        self.state().archiver = Some(Arc::new(archiver));
    }

    /// The guest of this VM does not shut down when it is asked to.
    pub fn ignore_the_power_button(&self, vm: VmId) {
        self.state().deaf.insert(vm);
    }

    /// The VMM ends by itself. Any other status than 0 is a failure.
    pub fn exit(&self, vm: &VmId, status: i32) -> Result<(), HostError> {
        let active = if status == 0 {
            ActiveState::Inactive
        } else {
            ActiveState::Failed
        };
        let unit = UnitKind::Vmm.name(self.paths(), vm);
        self.executor().units().set(&unit, active);
        self.record_exit(vm, Some(status), None, None)
    }

    fn record_exit(
        &self,
        vm: &VmId,
        code: Option<i32>,
        signal: Option<i32>,
        stop: Option<StopStep>,
    ) -> Result<(), HostError> {
        let Some(StartRecord { incarnation, .. }) = read_start(self.paths(), vm)? else {
            return Ok(());
        };
        let record = ExitRecord {
            incarnation,
            code,
            signal,
            oom: false,
            at: (self.clock)(),
            stop,
        };
        write_exit(self.paths(), vm, &record)
    }

    /// What roost-launch and roost-vmctl do in the units.
    fn play_units(&self, vm: &VmId, verb: UnitVerb, was_running: bool) -> Result<(), HostError> {
        match verb {
            UnitVerb::Start if !was_running => {
                let Some(launch) = current_launch(self.paths(), vm)? else {
                    return Ok(());
                };
                let start = {
                    let mut state = self.state();
                    let starts = state.starts.entry(*vm).or_default();
                    *starts += 1;
                    *starts
                };
                let mut unique = [0; 10];
                unique[..8].copy_from_slice(&start.to_be_bytes());
                prepare_runtime(self.paths(), vm)?;
                let record = StartRecord {
                    incarnation: Incarnation::new((self.clock)(), unique),
                    generation: launch.generation,
                };
                write_start(self.paths(), vm, &record)
            }
            UnitVerb::Stop { graceful } if was_running => {
                let step = match graceful {
                    Millis(0) => StopStep::Quit,
                    _ if self.state().deaf.contains(vm) => StopStep::GaveUp,
                    _ => StopStep::Asked,
                };
                self.record_exit(vm, Some(0), None, Some(step))
            }
            UnitVerb::Kill if was_running => {
                self.record_exit(vm, None, Some(9), Some(StopStep::Kill))
            }
            _ => Ok(()),
        }
    }

    fn is_running(&self, vm: &VmId) -> Result<bool, HostError> {
        use roost_hostfx::UnitManager;
        let unit = UnitKind::Vmm.name(self.paths(), vm);
        let units = self.executor().units().states(&unit)?;
        Ok(units.iter().any(|unit| !unit.active.is_down()))
    }
}

fn now() -> UnixMillis {
    UnixMillis::from_system_time(SystemTime::now())
}

#[async_trait]
impl HostEffects for FakeEffects {
    async fn call(&self, request: HostRequest) -> HostResult {
        {
            let mut state = self.state();
            state.requests.push(request.clone());
            let refused = state
                .refusals
                .iter()
                .position(|(matches, _)| matches(&request));
            if let Some(index) = refused {
                return Err(state.refusals.remove(index).1);
            }
        }
        if matches!(
            request,
            HostRequest::Core(CoreRequest::SetMemoryLimit { .. })
        ) {
            return Ok(HostReply::Done);
        }
        if let HostRequest::Core(CoreRequest::Archive { vm, job }) = &request {
            // Systemd waits for the previous helper to stop. The fake helper can still
            // have buffered writes after the sender closed an interrupted transfer.
            let task = self.state().archive_tasks.entry(*vm).or_default().clone();
            let _idle = task.lock().await;
            self.state().archives.insert(*vm, job.kind);
            return self.local.call(request).await;
        }
        let HostRequest::Core(CoreRequest::Unit { vm, verb }) = request else {
            let mut reply = self.local.call(request).await?;
            if let HostReply::Facts(facts) = &mut reply {
                facts.arch = self.arch.unwrap_or(facts.arch);
                facts.cpu_threads = CPU_THREADS;
                facts.memory = MEMORY;
            }
            return Ok(reply);
        };
        let was_running = self.is_running(&vm)?;
        // As with systemd, whoever finds a unit down can read how it ended.
        if verb != UnitVerb::Start {
            self.play_units(&vm, verb, was_running)?;
        }
        let reply = self.local.call(request).await?;
        if verb == UnitVerb::Start {
            self.play_units(&vm, verb, was_running)?;
        }
        Ok(reply)
    }

    async fn connect_ctl(&self, vm: VmId) -> io::Result<UnixStream> {
        if !self.is_running(&vm).map_err(io::Error::other)? {
            return Err(io::ErrorKind::ConnectionRefused.into());
        }
        let (client, server) = UnixStream::pair()?;
        self.proxies
            .send((vm, server))
            .map_err(|_| io::Error::from(io::ErrorKind::ConnectionRefused))?;
        Ok(client)
    }

    async fn connect_archive(&self, vm: VmId) -> io::Result<UnixStream> {
        let (archiver, kind, task) = {
            let state = self.state();
            let kind = state.archives.get(&vm).copied();
            let task = state.archive_tasks.get(&vm).cloned();
            (state.archiver.clone(), kind, task)
        };
        let (Some(archiver), Some(kind), Some(task)) = (archiver, kind, task) else {
            return Err(io::ErrorKind::ConnectionRefused.into());
        };
        let (client, server) = std::os::unix::net::UnixStream::pair()?;
        client.set_nonblocking(true)?;
        let (paths, units) = (self.paths().clone(), self.executor().units().clone());
        let guard = task.lock_owned().await;
        std::thread::spawn(move || {
            let _running = guard;
            archiver.serve(&paths, vm, kind, server);
            let unit = match kind {
                ArchiveKind::Read => UnitKind::Backup,
                ArchiveKind::Write => UnitKind::Restore,
            };
            units.set(&unit.name(&paths, &vm), ActiveState::Inactive);
        });
        UnixStream::from_std(client)
    }

    async fn encrypt(&self, args: &[&str], input: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
        let archiver = self.state().archiver.clone();
        let archiver = archiver.ok_or(io::ErrorKind::Unsupported)?;
        archiver.encrypt(args, input)
    }

    fn paths(&self) -> &Paths {
        self.executor().paths()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use roost_hostfx::read_exit;
    use roost_privd_proto::{HostMode, RefusalKind, UnitState};
    use roost_types::{Generation, OperationId};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    fn fake(root: &Path) -> FakeEffects {
        let env = BTreeMap::from([
            ("HOME".to_owned(), "/home/me".to_owned()),
            ("XDG_RUNTIME_DIR".to_owned(), "/run/user/1000".to_owned()),
        ]);
        let paths = Paths::new(HostMode::User, None, &env).unwrap().under(root);
        FakeEffects::new(paths).unwrap()
    }

    async fn state(host: &FakeEffects) -> Option<UnitState> {
        match host.call(CoreRequest::UnitStates.into()).await.unwrap() {
            HostReply::Units(mut units) => units.pop(),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_move_blocks_starts_until_the_matching_release_after_restart() {
        let root = tempfile::tempdir().unwrap();
        let host = fake(root.path());
        let vm = VmId::new(UnixMillis(1), [1; 10]);
        let operation = OperationId::new(UnixMillis(2), [2; 10]);
        let other = OperationId::new(UnixMillis(3), [3; 10]);
        let block = CoreRequest::BlockMove { vm, operation };
        let release = |operation| HostRequest::from(CoreRequest::ReleaseMove { vm, operation });
        let start = || {
            HostRequest::from(CoreRequest::Unit {
                vm,
                verb: UnitVerb::Start,
            })
        };
        host.call(CoreRequest::AllocateUid { vm }.into())
            .await
            .unwrap();
        let launch = Box::new(crate::test_launch(vm, host.executor().bundle().id()));
        host.call(
            CoreRequest::Apply {
                launch,
                autostart: None,
            }
            .into(),
        )
        .await
        .unwrap();
        assert_eq!(host.call(block.clone().into()).await, Ok(HostReply::Done));
        drop(host);

        let host = fake(root.path());
        assert_eq!(
            host.call(release(other)).await.unwrap_err().kind,
            RefusalKind::Busy
        );
        assert_eq!(
            host.call(start()).await.unwrap_err().kind,
            RefusalKind::Busy
        );
        assert!(host.connect_ctl(vm).await.is_err());
        assert_eq!(host.call(release(operation)).await, Ok(HostReply::Done));
        host.call(start()).await.unwrap();
        assert_eq!(state(&host).await.unwrap().vmm, ActiveState::Active);
        assert_eq!(
            host.call(block.into()).await.unwrap_err().kind,
            RefusalKind::Busy
        );
    }

    #[tokio::test]
    async fn a_vm_starts_exits_and_starts_again() {
        let root = tempfile::tempdir().unwrap();
        let host = fake(root.path());
        let vm = VmId::new(UnixMillis(1), [1; 10]);
        let unit = |verb| HostRequest::from(CoreRequest::Unit { vm, verb });
        host.connect_ctl(vm).await.unwrap_err();
        assert_eq!(
            host.call(unit(UnitVerb::Start)).await.unwrap_err().kind,
            RefusalKind::Missing
        );

        host.call(CoreRequest::AllocateUid { vm }.into())
            .await
            .unwrap();
        let launch = Box::new(crate::test_launch(vm, host.executor().bundle().id()));
        let apply = CoreRequest::Apply {
            launch,
            autostart: None,
        };
        host.call(apply.into()).await.unwrap();
        host.call(unit(UnitVerb::Start)).await.unwrap();
        let first = state(&host).await.unwrap();
        assert_eq!(first.vmm, ActiveState::Active);
        assert_eq!(first.generation, Generation(1));

        let mut client = host.connect_ctl(vm).await.unwrap();
        let (peer, mut proxy) = host.accept_ctl().await.unwrap();
        assert_eq!(peer, vm);
        client.write_all(b"hello").await.unwrap();
        let mut hello = [0; 5];
        proxy.read_exact(&mut hello).await.unwrap();
        assert_eq!(&hello, b"hello");

        host.exit(&vm, 1).unwrap();
        assert_eq!(state(&host).await.unwrap().vmm, ActiveState::Failed);
        let exit = host
            .call(CoreRequest::ExitRecord { vm }.into())
            .await
            .unwrap();
        let HostReply::Exit(Some(exit)) = exit else {
            panic!("{exit:?}");
        };
        assert_eq!(
            (exit.code, Some(exit.incarnation)),
            (Some(1), first.incarnation)
        );

        host.call(unit(UnitVerb::ResetFailed)).await.unwrap();
        host.call(unit(UnitVerb::Start)).await.unwrap();
        let second = state(&host).await.unwrap();
        assert_ne!(second.incarnation, first.incarnation);
        let graceful = Millis(5);
        host.call(unit(UnitVerb::Stop { graceful })).await.unwrap();
        assert_eq!(state(&host).await, None);
    }

    #[tokio::test]
    async fn whoever_finds_a_vm_down_can_read_how_it_ended() {
        let root = tempfile::tempdir().unwrap();
        let host = fake(root.path());
        let vm = VmId::new(UnixMillis(1), [1; 10]);
        let unit = |verb| HostRequest::from(CoreRequest::Unit { vm, verb });
        host.call(CoreRequest::AllocateUid { vm }.into())
            .await
            .unwrap();
        let launch = Box::new(crate::test_launch(vm, host.executor().bundle().id()));
        let apply = CoreRequest::Apply {
            launch,
            autostart: None,
        };
        host.call(apply.into()).await.unwrap();
        let graceful = Millis(5);
        for verb in [UnitVerb::Stop { graceful }, UnitVerb::Kill] {
            host.call(unit(UnitVerb::Start)).await.unwrap();
            let run = state(&host).await.unwrap().incarnation;
            let looks = async {
                // The call has only this thread to go on when the unit is down.
                while host.is_running(&vm).unwrap() {
                    std::thread::yield_now();
                }
                read_exit(host.paths(), &vm).unwrap()
            };
            let (ended, exit) = tokio::join!(host.call(unit(verb)), looks);
            ended.unwrap();
            assert_eq!(exit.map(|exit| exit.incarnation), run, "{verb:?}");
        }
    }

    #[tokio::test]
    async fn an_injected_refusal_hits_once_and_changes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let host = fake(root.path());
        let vm = VmId::new(UnixMillis(1), [1; 10]);
        let request = HostRequest::from(CoreRequest::AllocateUid { vm });
        host.refuse_next(
            |request| matches!(request, HostRequest::Core(CoreRequest::AllocateUid { .. })),
            HostRefusal::new(RefusalKind::NoSpace, "full"),
        );
        assert_eq!(
            host.call(request.clone()).await.unwrap_err().kind,
            RefusalKind::NoSpace
        );
        assert!(!host.paths().uid_file(&vm).exists());
        host.call(request.clone()).await.unwrap();
        assert!(host.paths().uid_file(&vm).exists());
        assert_eq!(host.requests(), [request.clone(), request]);
    }
}
