//! launchd supervises one proxy per VM. Its child alone needs the virtualization entitlement.

use std::{
    fs::File,
    io::ErrorKind,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{
            fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            net::UnixStream as Socket,
            process::ExitStatusExt,
        },
    },
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, bail, ensure};
use berth_agent_proto::GUEST_API_PORT;
use berth_backend_vz::{VzLower, VzPlan};
use berth_caps::Cap;
use berth_hostfx::{
    Paths, Purpose, Ring, StartRecord, check_not_held_down, current_launch, find_volume,
    finish_run, lock_for_start, prepare_runtime, read_stop_request, runtime, stop_of_run,
    write_start,
};
use berth_lower::{
    Arg, ControlPlan, Lower, NativePlan, RenderedLaunch, RuntimeView, SocketFile, native_plan,
};
use berth_privd_proto::{ExitRecord, HostMode, LaunchResourceKind, StopStep, VolumeFormat};
use berth_translate::{ChannelId, Codec, CodecError, In, NativeIn, Out, StreamRecipe, Translate};
use berth_types::{Incarnation, Millis, UnixMillis, VmId};
use berth_vmm_proto::{
    Ack, BackendError, CmdId, Observed, RunState, StopMode, StreamKind, VmmCommand, VmmEvent,
};
use rustix::process::{Pid, Signal, kill_process};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    process::{Child, Command},
    signal::unix::{Signal as Notification, SignalKind, signal},
    sync::{Mutex, watch},
    time::timeout,
};

use crate::{
    PRIVATE_MODE, bind,
    clock::Clock,
    console::Console,
    epoch,
    hub::{Direct, Hub, Site},
    tasks::Task,
};

fn now() -> anyhow::Result<UnixMillis> {
    Ok(UnixMillis(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_millis()
            .try_into()?,
    ))
}

pub async fn run(paths: Paths, vm: VmId) -> anyhow::Result<()> {
    ensure!(
        paths.mode() == HostMode::User,
        "VZ requires a user instance"
    );
    let terminate = signal(SignalKind::terminate())?;
    let lock = lock_for_start(&paths, &vm)?;
    check_not_held_down(&paths, &vm)?;
    let launch = current_launch(&paths, &vm)?.context("no applied launch")?;
    ensure!(vm == launch.vm, "launch belongs to another VM");
    prepare_runtime(&paths, &vm)?;
    // A second invocation must never share a writable disk, even outside launchd.
    let owner = File::open(paths.vm_state(&vm))?;
    owner.try_lock().context("this VM already has a runner")?;
    let start = StartRecord {
        incarnation: Incarnation::new(now()?, rand::random()),
        generation: launch.generation,
    };
    write_start(&paths, &vm, &start)?;
    let result = launch_guest(&paths, &launch, start, lock, terminate).await;
    if result.is_err() {
        finish_run(
            &paths,
            &vm,
            &ExitRecord {
                incarnation: start.incarnation,
                code: Some(1),
                signal: None,
                oom: false,
                at: now()?,
                stop: None,
            },
        )?;
    }
    let _ = std::fs::remove_file(paths.control_socket(&vm));
    result
}

fn volume_path(paths: &Paths, vm: VmId, resource: &LaunchResourceKind) -> anyhow::Result<PathBuf> {
    let (volume, purpose, label) = match resource {
        LaunchResourceKind::Volume {
            volume,
            format: VolumeFormat::Raw,
            ..
        } => (volume, Purpose::Disk, "disk"),
        LaunchResourceKind::Nvram { volume } => (volume, Purpose::Nvram, "EFI variable store"),
        LaunchResourceKind::Seed { volume } => (volume, Purpose::Seed, "cloud-init seed"),
        _ => bail!("VZ requires a raw disk, EFI variable store or cloud-init seed"),
    };
    let Some((path, Some(record))) = find_volume(paths, volume)? else {
        bail!("missing {label} volume {volume}");
    };
    ensure!(
        record.vm == Some(vm) && record.purpose == purpose && record.format == VolumeFormat::Raw,
        "volume {volume} is not a raw {label} volume of VM {vm}"
    );
    check_file(&path).with_context(|| format!("invalid {label} at {}", path.display()))?;
    Ok(path)
}

fn check_file(path: &Path) -> anyhow::Result<()> {
    let meta = path
        .symlink_metadata()
        .with_context(|| format!("opening {}", path.display()))?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.uid() == rustix::process::geteuid().as_raw(),
        "{} must be a regular file owned by this user with no other links",
        path.display()
    );
    Ok(())
}

fn identity(command: &mut Command, state: &Path, require_flag: bool) -> anyhow::Result<()> {
    let machine = state.join("vz-machine-id");
    command.arg("--machine-id").arg(&machine);
    let marker = state.join("vz-initialized");
    match marker.symlink_metadata() {
        Ok(_) => check_file(&marker)?,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if !machine.try_exists()? {
                return Ok(());
            }
        }
        Err(error) => return Err(error.into()),
    }
    check_file(&machine).context("the VM has lost its VZ machine identifier")?;
    // Pinned direct-boot helpers can predate this flag.
    if require_flag {
        command.arg("--require-machine-id");
    }
    Ok(())
}

fn remember_identity(state: &Path) -> anyhow::Result<()> {
    // A missing identifier must not look like a new VM after runtime cleanup.
    check_file(&state.join("vz-machine-id"))?;
    let marker = state.join("vz-initialized");
    match File::options()
        .write(true)
        .create_new(true)
        .mode(PRIVATE_MODE)
        .open(&marker)
    {
        Ok(file) => {
            file.sync_all()?;
            rustix::fs::fsync(File::open(state)?)?;
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => check_file(&marker)?,
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn command(paths: &Paths, launch: &RenderedLaunch, plan: &VzPlan) -> anyhow::Result<Command> {
    plan.validate_resources(&launch.resources)?;
    let bundle = runtime(paths, launch)?;
    let vz = bundle.vz()?;
    let mut command = Command::new(&vz.vz);
    command
        .args(["run", "--parent-pid"])
        .arg(std::process::id().to_string());
    let caps = plan.caps();
    identity(
        &mut command,
        &paths.vm_state(&launch.vm),
        plan.is_efi()
            || caps.contains(&Cap::VsockChannel)
            || caps.contains(&Cap::CloudInit)
            || caps.contains(&Cap::Pause),
    )?;
    if !plan.is_efi() {
        let (kernel, initrd) = vz.direct_boot()?;
        command
            .arg("--kernel")
            .arg(kernel)
            .arg("--initrd")
            .arg(initrd);
    }
    for arg in plan.args() {
        match arg {
            Arg::Lit(text) => {
                command.arg(text);
            }
            Arg::RuntimePath(SocketFile::VsockBase) => {
                command.arg(paths.vm_socket(&launch.vm, SocketFile::VsockBase));
            }
            Arg::Fd(slot) => {
                let resource = launch
                    .resources
                    .iter()
                    .find(|res| res.slot == slot)
                    .with_context(|| format!("no volume for {slot}"))?;
                command.arg(volume_path(paths, launch.vm, &resource.kind)?);
            }
            _ => bail!("invalid argument for VZ"),
        }
    }
    Ok(command)
}

struct VsockPaths {
    base: PathBuf,
    api: PathBuf,
}

pub(crate) fn remove_socket(path: &Path) -> anyhow::Result<()> {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        meta.file_type().is_socket()
            && meta.nlink() == 1
            && meta.uid() == rustix::process::geteuid().as_raw(),
        "expected an owned socket with one link at {}",
        path.display()
    );
    std::fs::remove_file(path)?;
    Ok(())
}

impl VsockPaths {
    fn prepare(base: PathBuf) -> anyhow::Result<Self> {
        let api = PathBuf::from(format!("{}_{GUEST_API_PORT}", base.display()));
        remove_socket(&base)?;
        remove_socket(&api)?;
        Ok(Self { base, api })
    }

    fn listen(&self) -> anyhow::Result<tokio::net::UnixListener> {
        let listener = tokio::net::UnixListener::bind(&self.api)?;
        std::fs::set_permissions(&self.api, std::fs::Permissions::from_mode(PRIVATE_MODE))?;
        Ok(listener)
    }
}

impl Drop for VsockPaths {
    fn drop(&mut self) {
        for path in [&self.base, &self.api] {
            if let Err(error) = remove_socket(path) {
                tracing::warn!(%error, path = %path.display(), "could not remove VZ socket");
            }
        }
    }
}

async fn launch_guest(
    paths: &Paths,
    launch: &RenderedLaunch,
    start: StartRecord,
    lock: File,
    mut terminate: Notification,
) -> anyhow::Result<()> {
    let vm = launch.vm;
    let plan = native_plan::<VzLower>(launch)?;
    let vsock = plan
        .caps()
        .contains(&Cap::VsockChannel)
        .then(|| VsockPaths::prepare(paths.vm_socket(&vm, SocketFile::VsockBase)))
        .transpose()?;
    let api = vsock.as_ref().map(VsockPaths::listen).transpose()?;
    let (serial, guest) = Socket::pair()?;
    serial.set_nonblocking(true)?;
    let ring = Ring::open(&paths.vm_private(&vm), start.incarnation)?;
    let (console, carry) = Console::direct(UnixStream::from_std(serial)?, ring);
    let _serial = Task::adopt(&tokio::spawn(carry));
    let mut command = command(paths, launch, &plan)?;
    let (control, inherited) = if plan.caps().contains(&Cap::Pause) {
        let (control, inherited) = Socket::pair()?;
        control.set_nonblocking(true)?;
        command
            .arg("--control-fd")
            .arg(inherited.as_raw_fd().to_string());
        let socket = Arc::new(Mutex::new(UnixStream::from_std(control)?));
        // Only this helper may inherit the channel. The runner has a single thread.
        rustix::io::fcntl_setfd(&inherited, rustix::io::FdFlags::empty())?;
        (Some(socket), Some(inherited))
    } else {
        (None, None)
    };
    let mut child = command
        .stdin(OwnedFd::from(guest.try_clone()?))
        .stdout(OwnedFd::from(guest))
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("starting berth-vz")?;
    drop(inherited);
    drop(command);
    let pid = Pid::from_raw(child.id().context("missing VZ pid")?.try_into()?)
        .context("invalid VZ pid")?;
    let stderr = child.stderr.take().context("missing VZ status pipe")?;
    let mut lines = BufReader::new(stderr).lines();
    let ready = async {
        let mut failure = None;
        while let Some(line) = lines.next_line().await? {
            if line == "ready" {
                return Ok(());
            }
            tracing::warn!("{line}");
            if line.starts_with("berth-vz: ") {
                failure = Some(line);
            }
        }
        bail!(
            "{}",
            failure.as_deref().unwrap_or("berth-vz exited before ready")
        );
    };
    tokio::select! {
        result = timeout(Duration::from_millis(launch.bringup_timeout.0), ready) => {
            result.context("timed out starting berth-vz")??;
        }
        _ = terminate.recv() => bail!("stopped while starting berth-vz"),
    }
    remember_identity(&paths.vm_state(&vm))?;
    drop(lock);
    let _diagnostics = Task::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            tracing::warn!("{line}");
        }
    });

    let runtime = RuntimeView {
        vm,
        generation: start.generation,
        incarnation: start.incarnation,
        epoch: epoch()?,
    };
    let (stop, stopped) = watch::channel(false);
    let site = Site {
        control: bind(&paths.control_socket(&vm), PRIVATE_MODE)?,
        guest: api,
        paths: paths.clone(),
        vm,
        clock: Clock::start(),
        stop: stopped.clone(),
    };
    let direct = Direct::<Vz> {
        console,
        dispatch: Box::new(move |(id, command)| {
            let control = control.clone();
            let stopped = stopped.clone();
            Box::pin(async move {
                // Both tasks run on the same thread. A pid can be reused as soon as wait returns.
                let result = if *stopped.borrow() {
                    Err(BackendError::control_lost())
                } else {
                    match command {
                        VmmCommand::Stop(mode) => {
                            request(pid, mode).map_err(|_| BackendError::control_lost())
                        }
                        VmmCommand::Pause => transition(control, b'P').await,
                        VmmCommand::Resume => transition(control, b'R').await,
                        _ => Err(BackendError::refused("unsupported VZ command")),
                    }
                };
                (id, command, result)
            })
        }),
    };
    let serve = Hub::<Vz>::run(
        &site,
        &plan,
        ControlPlan::InProcess,
        runtime,
        start,
        None,
        Some(direct),
    );
    let monitor = async {
        let result = wait(&mut child, pid, paths, vm, &mut terminate).await;
        stop.send_replace(true);
        let (status, step) = result?;
        finish_run(
            paths,
            &vm,
            &ExitRecord {
                incarnation: start.incarnation,
                code: status.code(),
                signal: status.signal(),
                oom: false,
                at: now()?,
                stop: step,
            },
        )?;
        ensure!(status.success(), "berth-vz exited with {status}");
        Ok(())
    };
    let (result, _) = tokio::join!(monitor, serve);
    result
}

async fn transition(control: Option<Arc<Mutex<UnixStream>>>, op: u8) -> Result<(), BackendError> {
    let control = control.ok_or_else(|| BackendError::unsupported(Cap::Pause))?;
    let mut socket = control
        .try_lock()
        .map_err(|_| BackendError::refused("VZ is already changing state"))?;
    socket
        .write_u8(op)
        .await
        .map_err(|_| BackendError::control_lost())?;
    match socket.read_u8().await {
        Ok(reply) if reply == op => Ok(()),
        Ok(b'!') => Err(BackendError::refused(
            "VZ cannot complete this state change",
        )),
        _ => Err(BackendError::indeterminate(
            "VZ did not confirm the state change",
        )),
    }
}

fn request(pid: Pid, mode: StopMode) -> anyhow::Result<()> {
    let signal = match mode {
        StopMode::Acpi => Signal::USR1,
        StopMode::Quit => Signal::TERM,
        _ => bail!("unknown VZ stop mode"),
    };
    Ok(kill_process(pid, signal)?)
}

async fn wait(
    child: &mut Child,
    pid: Pid,
    paths: &Paths,
    vm: VmId,
    terminate: &mut Notification,
) -> anyhow::Result<(ExitStatus, Option<StopStep>)> {
    tokio::select! {
        status = child.wait() => return Ok((status?, None)),
        _ = terminate.recv() => {}
    }
    let stop = stop_of_run(paths, &vm);
    let grace = read_stop_request(paths, &vm)?.unwrap_or(stop.graceful);
    let (status, step) = stop_child(child, pid, grace, stop.quit_grace).await?;
    Ok((status, Some(step)))
}

async fn stop_child(
    child: &mut Child,
    pid: Pid,
    grace: Millis,
    quit: Millis,
) -> anyhow::Result<(ExitStatus, StopStep)> {
    let mut step = StopStep::Quit;
    if grace.0 > 0 {
        request(pid, StopMode::Acpi)?;
        if let Ok(status) = timeout(Duration::from_millis(grace.0), child.wait()).await {
            return Ok((status?, StopStep::Asked));
        }
        step = StopStep::GaveUp;
    }
    request(pid, StopMode::Quit)?;
    if let Ok(status) = timeout(Duration::from_millis(quit.0), child.wait()).await {
        return Ok((status?, step));
    }
    child.start_kill()?;
    Ok((child.wait().await?, StopStep::Kill))
}

struct Vz(Observed);

#[derive(Default)]
struct DirectCodec;

type Sent = (CmdId, VmmCommand);
type Delivered = (CmdId, VmmCommand, Result<(), BackendError>);

impl Codec for DirectCodec {
    type In = Delivered;
    type Out = Sent;

    fn decode(&mut self, _: &[u8], _: &mut Vec<Delivered>) -> Result<(), CodecError> {
        Err(CodecError::Malformed("VZ uses direct dispatch".into()))
    }

    fn encode(&mut self, _: &Sent, _: &mut Vec<u8>) {}
}

impl Translate for Vz {
    type L = VzLower;
    type Codec = DirectCodec;

    fn attach(plan: &VzPlan, runtime: &RuntimeView) -> Self {
        let mut observed = Observed::new(RunState::Running, runtime.incarnation);
        if let Ok(abi) = VzLower::readback(plan) {
            observed.machine = Some(abi.machine);
            observed.devices = abi
                .disk_serials
                .into_keys()
                .chain(abi.macs.into_keys())
                .collect();
        }
        Self(observed)
    }

    fn handle(&mut self, _: Millis, input: In<'_, Delivered>, out: &mut Vec<Out<Sent>>) {
        let observed = || Out::Event(VmmEvent::Observed(self.0.clone()));
        match input {
            In::Native(_, NativeIn::Connected) => out.push(observed()),
            In::Cmd(id, VmmCommand::Probe) => {
                out.push(observed());
                out.push(Out::Ack(id, Ok(Ack::Done)));
            }
            In::Cmd(
                id,
                command @ (VmmCommand::Stop(_) | VmmCommand::Pause | VmmCommand::Resume),
            ) => {
                out.push(Out::Native {
                    channel: ChannelId::Control,
                    msg: (id, command.clone()),
                });
            }
            In::Native(_, NativeIn::Msg((id, command, result))) => {
                if let Err(error) = result {
                    out.push(Out::Ack(*id, Err(error.clone())));
                } else if matches!(
                    self.0.run,
                    RunState::Stopping {
                        mode: StopMode::Quit
                    }
                ) || (matches!(self.0.run, RunState::Stopping { .. })
                    && !matches!(command, VmmCommand::Stop(_)))
                {
                    out.push(Out::Ack(*id, Err(BackendError::refused("VZ is stopping"))));
                } else if let Some(next) = self.0.run.after(command) {
                    self.0.run = next;
                    out.push(Out::Event(VmmEvent::State(self.0.run.clone())));
                    if !matches!(command, VmmCommand::Stop(StopMode::Quit)) {
                        out.push(Out::Ack(*id, Ok(Ack::Done)));
                    }
                }
            }
            In::Cmd(id, _) => out.push(Out::Ack(
                id,
                Err(BackendError::refused("unsupported VZ command")),
            )),
            _ => {}
        }
    }

    fn stream(&self, kind: &StreamKind) -> Result<StreamRecipe, BackendError> {
        match kind {
            StreamKind::Serial { port: 0, .. } => Ok(StreamRecipe::Connect {
                socket: SocketFile::Serial,
            }),
            StreamKind::Vsock { port } => Ok(StreamRecipe::HybridVsock {
                socket: SocketFile::VsockBase,
                port: *port,
            }),
            _ => Err(BackendError::refused("unsupported VZ stream")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, fs};

    use berth_hostfx::Bundle;
    use berth_lower::{LowerInput, props};
    use berth_privd_proto::PoolId;
    use berth_types::{Arch, ImageFormat, Name};

    use super::*;

    #[tokio::test]
    async fn pause_requires_a_matching_confirmation_and_excludes_other_changes() {
        use berth_vmm_proto::ErrorKind as Kind;
        let (runner, mut helper) = UnixStream::pair().unwrap();
        let control = Some(Arc::new(Mutex::new(runner)));
        let first = transition(control.clone(), b'P');
        let peer = async {
            assert_eq!(helper.read_u8().await.unwrap(), b'P');
            let busy = transition(control.clone(), b'R').await.unwrap_err();
            assert_eq!(busy.kind, Kind::Refused);
            helper.write_u8(b'!').await.unwrap();
        };
        let (result, ()) = tokio::join!(first, peer);
        assert_eq!(result.unwrap_err().kind, Kind::Refused);
        helper.write_u8(b'R').await.unwrap();
        let wrong = transition(control, b'P').await.unwrap_err();
        assert_eq!(wrong.kind, Kind::Indeterminate);
        assert_eq!(
            transition(None, b'R').await.unwrap_err().kind,
            Kind::Unsupported(Cap::Pause)
        );
    }

    #[test]
    fn late_pause_completion_does_not_undo_a_quit() {
        let incarnation = Incarnation::new(UnixMillis(1), [1; 10]);
        let mut vz = Vz(Observed::new(RunState::Running, incarnation));
        let mut out = Vec::new();
        let id = CmdId(1);
        vz.handle(Millis(1), In::Cmd(id, &VmmCommand::Pause), &mut out);
        assert_eq!(vz.0.run, RunState::Running);
        assert!(matches!(out.as_slice(), [Out::Native { .. }]));
        let quit = (CmdId(2), VmmCommand::Stop(StopMode::Quit), Ok(()));
        vz.handle(
            Millis(2),
            In::Native(ChannelId::Control, NativeIn::Msg(&quit)),
            &mut out,
        );
        out.clear();
        let late = (id, VmmCommand::Pause, Ok(()));
        vz.handle(
            Millis(3),
            In::Native(ChannelId::Control, NativeIn::Msg(&late)),
            &mut out,
        );
        assert!(matches!(out.as_slice(), [Out::Ack(CmdId(1), Err(_))]));
        assert_eq!(
            vz.0.run,
            RunState::Stopping {
                mode: StopMode::Quit
            }
        );
    }

    #[test]
    fn vsock_only_replaces_its_own_sockets() {
        use std::os::unix::net::UnixListener;

        let root = tempfile::tempdir_in("/tmp").unwrap();
        let base = root.path().join("vsock");
        let api = root.path().join("vsock_1083");
        fs::write(&base, b"keep").unwrap();
        assert!(VsockPaths::prepare(base.clone()).is_err());
        assert_eq!(fs::read(&base).unwrap(), b"keep");
        fs::remove_file(&base).unwrap();
        drop(UnixListener::bind(&base).unwrap());
        std::os::unix::fs::symlink(&base, &api).unwrap();
        assert!(VsockPaths::prepare(base.clone()).is_err());
        assert!(api.is_symlink());
        fs::remove_file(&api).unwrap();
        drop(UnixListener::bind(&api).unwrap());
        {
            let _paths = VsockPaths::prepare(base.clone()).unwrap();
            drop(UnixListener::bind(&base).unwrap());
            drop(UnixListener::bind(&api).unwrap());
        }
        assert!(!base.exists() && !api.exists());
    }

    #[test]
    fn losing_the_machine_id_never_creates_a_new_guest() {
        let state = tempfile::tempdir().unwrap();
        let command = |efi| {
            let mut command = Command::new("/usr/bin/false");
            identity(&mut command, state.path(), efi)?;
            Ok::<_, anyhow::Error>(
                command
                    .as_std()
                    .get_args()
                    .any(|arg| arg == "--require-machine-id"),
            )
        };
        assert!(!command(true).unwrap());
        assert!(!command(false).unwrap());
        let machine = state.path().join("vz-machine-id");
        fs::write(&machine, b"test").unwrap();
        assert!(command(true).unwrap());
        remember_identity(state.path()).unwrap();
        remember_identity(state.path()).unwrap();
        assert!(command(true).unwrap());
        assert!(!command(false).unwrap());
        fs::remove_file(machine).unwrap();
        for efi in [true, false] {
            assert!(command(efi).unwrap_err().to_string().contains("lost"));
        }
    }

    #[test]
    fn efi_reuses_only_the_pinned_store_and_exposes_disks_before_the_seed() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let env = BTreeMap::from([
            ("HOME".to_owned(), "/home/me".to_owned()),
            ("XDG_RUNTIME_DIR".to_owned(), "/run".to_owned()),
        ]);
        let paths = Paths::new(HostMode::User, None, &env)
            .unwrap()
            .under(root.path());
        let bundle_file = root.path().join("bundle.toml");
        fs::write(
            &bundle_file,
            "vz = '/usr/bin/false'\nvmm-proxy = '/usr/bin/false'\n\
             kernel = '/usr/bin/false'\ninitrd = '/usr/bin/false'\n",
        )
        .unwrap();
        let bundle = Bundle::load(&bundle_file).unwrap();
        fs::create_dir_all(paths.runtimes()).unwrap();
        fs::write(paths.runtime_file(&bundle.id()), bundle.text()).unwrap();
        let mut spec = props::example(Arch::Aarch64);
        let seed = spec.seed.unwrap();
        spec.has.clear();
        spec.nics.clear();
        for disk in &mut spec.disks {
            disk.base = None;
            disk.format = ImageFormat::Raw;
        }
        spec.disks[0].read_only = true;
        spec.disks.swap(0, 1);
        let legacy = VzLower::interpret(
            &props::host(Arch::Aarch64),
            br#"{"minMemoryMiB":4,"maxVcpus":8,"maxMemoryMiB":8192,"minVcpus":1,"efi":true}"#,
        )
        .unwrap();
        assert!(
            !VzLower::declared(&legacy)
                .effective()
                .contains(&Cap::CloudInit)
        );
        assert!(
            VzLower::lower(&LowerInput {
                spec: &spec,
                facts: &legacy
            })
            .is_err()
        );
        let facts = VzLower::interpret(
            &props::host(Arch::Aarch64),
            br#"{"minMemoryMiB":4,"maxVcpus":8,"maxMemoryMiB":8192,"minVcpus":1,"efi":true,"seed":true}"#,
        )
        .unwrap();
        let plan = VzLower::lower(&LowerInput {
            spec: &spec,
            facts: &facts,
        })
        .unwrap();
        let mut context = props::context(&spec);
        context.runtime = bundle.id();
        let mut launch = plan.render(&context).unwrap();
        let pool = PoolId(Name::default_storage());
        fs::create_dir_all(paths.volumes(&pool)).unwrap();
        let volume = |id, purpose, vm| {
            let path = paths.volume(&pool, &id);
            let record = format!("v=1\nvm='{vm}'\npurpose='{purpose}'\nformat='raw'\n");
            fs::write(path.with_extension("toml"), record).unwrap();
            fs::write(&path, b"disk").unwrap();
            path
        };
        let first = volume(spec.disks[1].volume, "disk", spec.vm);
        let second = volume(spec.disks[0].volume, "disk", spec.vm);
        let build = |launch: &RenderedLaunch| command(&paths, launch, &plan.native);
        assert!(build(&launch).is_err());
        volume(spec.nvram, "disk", spec.vm);
        assert!(build(&launch).is_err());
        volume(spec.nvram, "nvram", VmId::new(UnixMillis(1), [3; 10]));
        assert!(build(&launch).is_err());
        let store = volume(spec.nvram, "nvram", spec.vm);
        assert!(build(&launch).is_err());
        volume(seed, "disk", spec.vm);
        assert!(build(&launch).is_err());
        volume(seed, "seed", VmId::new(UnixMillis(1), [3; 10]));
        assert!(build(&launch).is_err());
        let seed = volume(seed, "seed", spec.vm);
        let command = build(&launch).unwrap();
        let args: Vec<_> = command
            .as_std()
            .get_args()
            .map(|s| s.to_str().unwrap())
            .collect();
        assert!(!args.contains(&"--kernel") && !args.contains(&"--initrd"));
        assert!(
            args.windows(2)
                .any(|a| a == ["--efi-variable-store", store.to_str().unwrap()])
        );
        assert!(args.ends_with(&[
            "--disk",
            "ONE",
            "ro",
            first.to_str().unwrap(),
            "--disk",
            "TWO",
            "rw",
            second.to_str().unwrap(),
            "--disk",
            "berth-seed",
            "ro",
            seed.to_str().unwrap()
        ]));
        launch.resources.swap(1, 2);
        assert!(build(&launch).is_err());
        launch.resources.swap(1, 2);
        fs::remove_file(&store).unwrap();
        assert!(build(&launch).is_err());
        fs::hard_link(&first, &store).unwrap();
        assert!(build(&launch).is_err());
        fs::remove_file(&store).unwrap();
        std::os::unix::fs::symlink(first, &store).unwrap();
        assert!(build(&launch).is_err());
    }

    #[tokio::test]
    async fn a_stop_records_the_step_that_ended_the_child() {
        for (guest, helper, grace, expected) in [
            ("exit 0", "exit 2", 1000, StopStep::Asked),
            ("exit 2", "exit 0", 0, StopStep::Quit),
            ("", "exit 0", 50, StopStep::GaveUp),
            ("", "", 0, StopStep::Kill),
        ] {
            let mut child = Command::new("/bin/sh")
                .args([
                    "-c",
                    r#"trap "$1" USR1; trap "$2" TERM; echo ready; read line"#,
                    "test",
                    guest,
                    helper,
                ])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            // Child::wait closes stdin, which would end the read before a signal arrives.
            let _input = child.stdin.take();
            let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
            assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("ready"));
            let pid = Pid::from_raw(child.id().unwrap() as i32).unwrap();
            let (status, step) = stop_child(&mut child, pid, Millis(grace), Millis(1000))
                .await
                .unwrap();
            assert_eq!(step, expected);
            if expected == StopStep::Kill {
                assert_eq!(status.signal(), Some(Signal::KILL.as_raw()));
            } else {
                assert!(status.success(), "{status}");
            }
        }
    }
}
