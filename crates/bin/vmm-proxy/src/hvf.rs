use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, Permissions},
    os::{
        fd::{AsRawFd, OwnedFd, RawFd},
        unix::{
            fs::{MetadataExt, PermissionsExt},
            net::UnixListener,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, bail, ensure};
use berth_backend_qemu::{QemuArgv, QemuHvfLower, QemuTranslate};
use berth_host::{HostEffects, UserEffects, ctl::CtlClient};
use berth_hostfx::{
    Paths, Purpose, StartRecord, check_not_held_down, current_launch, find_volume, finish_run,
    lock_for_start, prepare_runtime, read_launch, read_start, read_stop_request, runtime,
    write_start,
};
use berth_lower::{
    Arg, BundleProgram, LaunchResourceKind, Lower, NativePlan, RenderedLaunch, SlotName,
    SocketFile, native_plan,
};
use berth_privd_proto::{ExitRecord, HostMode, StopStep, VolumeFormat};
use berth_types::{Incarnation, Millis, UnixMillis, VmId, VolumeId};
use berth_vmm_proto::{ClientRole, StopMode, VmmCommand};
use rustix::{
    fs::{Mode, OFlags, open},
    io::{FdFlags, fcntl_setfd},
    process::{Resource, Rlimit, geteuid, getrlimit, setrlimit},
};
use serde_json::{Value, json};
use tokio::{
    process::{Child, Command},
    signal::unix::{SignalKind, signal},
    sync::watch,
    time::timeout,
};

use crate::{PRIVATE_MODE, clock::Clock, hub::Site, serve_backend, vz::remove_socket};

fn now() -> anyhow::Result<UnixMillis> {
    Ok(UnixMillis(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_millis()
            .try_into()?,
    ))
}

pub async fn run(paths: Paths, vm: VmId) -> anyhow::Result<()> {
    let mut terminate = signal(SignalKind::terminate())?;
    run_until(paths, vm, async move {
        terminate.recv().await;
    })
    .await
}

pub(crate) async fn run_until(
    paths: Paths,
    vm: VmId,
    terminate: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    ensure!(
        paths.mode() == HostMode::User,
        "HVF requires a user instance"
    );
    let lock = lock_for_start(&paths, &vm)?;
    check_not_held_down(&paths, &vm)?;
    let launch = current_launch(&paths, &vm)?.context("no applied launch")?;
    ensure!(vm == launch.vm, "launch belongs to another VM");
    let state = paths.vm_state(&vm);
    let owner = File::from(open(
        &state,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    ensure!(
        owner.metadata()?.uid() == geteuid().as_raw(),
        "wrong owner of VM state"
    );
    owner.try_lock().context("this VM already has a runner")?;
    let _vz = lock_vz_identity(&state)?;
    prepare_runtime(&paths, &vm)?;
    let start = StartRecord {
        incarnation: Incarnation::new(now()?, rand::random()),
        generation: launch.generation,
    };
    write_start(&paths, &vm, &start)?;
    let result = launch_guest(&paths, &launch, start, lock, &owner, terminate).await;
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
    result
}

// The old VZ helper can briefly outlive its runner during a backend switch.
pub(crate) fn lock_vz_identity(state: &Path) -> anyhow::Result<Option<File>> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOFOLLOW;
    let file = match open(state.join("vz-machine-id"), flags, Mode::empty()) {
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        opened => File::from(opened?),
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == geteuid().as_raw() && meta.nlink() == 1,
        "invalid VZ machine identifier"
    );
    file.try_lock().context("VZ still owns this VM")?;
    Ok(Some(file))
}

#[derive(Default)]
struct Sockets(Vec<PathBuf>);

impl Sockets {
    fn bind(&mut self, path: PathBuf) -> anyhow::Result<UnixListener> {
        remove_socket(&path)?;
        let listener = UnixListener::bind(&path)
            .with_context(|| format!("listening on {}", path.display()))?;
        self.0.push(path.clone());
        fs::set_permissions(&path, Permissions::from_mode(PRIVATE_MODE))?;
        Ok(listener)
    }
}

impl Drop for Sockets {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = remove_socket(path);
        }
    }
}

fn volume(
    paths: &Paths,
    vm: VmId,
    id: VolumeId,
    purpose: Purpose,
    writable: bool,
) -> anyhow::Result<File> {
    let Some((path, Some(record))) = find_volume(paths, &id)? else {
        bail!("missing volume {id}");
    };
    ensure!(
        record.vm == Some(vm) && record.purpose == purpose && record.format == VolumeFormat::Raw,
        "volume {id} is not a raw {purpose:?} volume of VM {vm}"
    );
    let access = if writable {
        OFlags::RDWR
    } else {
        OFlags::RDONLY
    };
    let file = File::from(open(
        &path,
        access | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == geteuid().as_raw() && meta.nlink() == 1,
        "invalid HVF volume {}",
        path.display()
    );
    Ok(file)
}

// Readback covers guest hardware. Host connections and file access must also agree with the resource table.
pub(crate) fn validate_bindings(launch: &RenderedLaunch) -> anyhow::Result<()> {
    let mut missing: BTreeSet<_> = launch.resources.iter().map(|r| &r.slot).collect();
    let mut blocks = BTreeSet::new();
    let mut drives = BTreeMap::new();
    let mut listeners = BTreeSet::from(["qmp", "events", "serial"]);
    let mut switches = BTreeSet::from(["-S", "-nodefaults", "-no-user-config"]);
    let mut args = launch.vmm.argv.iter();
    while let Some(flag) = args.next() {
        let Arg::Lit(flag) = flag else {
            bail!("HVF expects literal options")
        };
        if switches.remove(flag.as_str()) {
            continue;
        }
        let value = args.next().context("missing HVF argument")?;
        match (flag.as_str(), value) {
            ("-chardev", Arg::Joined(parts)) => {
                let [Arg::Lit(options), Arg::Fd(slot)] = parts.as_slice() else {
                    bail!("HVF needs an inherited character device");
                };
                ensure!(
                    listeners.remove(slot.as_str())
                        && missing.remove(slot)
                        && options == &format!("socket,id={slot},server=on,wait=off,fd="),
                    "invalid HVF character device {slot}"
                );
            }
            ("-add-fd", Arg::Joined(parts)) => {
                let [Arg::Lit(fd), Arg::Fd(slot), Arg::Lit(set), Arg::FdSet(id)] = parts.as_slice()
                else {
                    bail!("invalid HVF descriptor");
                };
                ensure!(
                    fd == "fd=" && set == ",set=" && slot == id && missing.remove(slot),
                    "invalid HVF descriptor for {slot}"
                );
                blocks.insert(slot);
            }
            ("-blockdev", Arg::Joined(parts)) => {
                let [Arg::Lit(before), Arg::FdSet(slot), Arg::Lit(after)] = parts.as_slice() else {
                    bail!("HVF needs a block device opened by descriptor");
                };
                ensure!(blocks.remove(slot), "undeclared HVF block device {slot}");
                let resource = launch
                    .resources
                    .iter()
                    .find(|r| &r.slot == slot)
                    .context("missing HVF resource")?;
                let readonly = match &resource.kind {
                    LaunchResourceKind::FirmwareCode => true,
                    LaunchResourceKind::Nvram { .. } => false,
                    LaunchResourceKind::Seed { .. } => {
                        drives.insert("seed".to_owned(), "seed".to_owned());
                        true
                    }
                    LaunchResourceKind::Volume {
                        disk,
                        writable,
                        format: VolumeFormat::Raw,
                        ..
                    } => {
                        drives.insert(slot.to_string(), disk.to_string());
                        !writable
                    }
                    _ => bail!("unsupported HVF block device {slot}"),
                };
                let mut expected = json!({
                    "driver":"raw", "node-name":slot.as_str(), "discard":"unmap","read-only":readonly,
                    "file":{"driver":"file","discard":"unmap","filename":"/dev/fdset/@","read-only":readonly}
                });
                if matches!(
                    resource.kind,
                    LaunchResourceKind::FirmwareCode | LaunchResourceKind::Nvram { .. }
                ) {
                    expected["size"] = json!(64 << 20);
                }
                ensure!(
                    format!("{before}@{after}") == serde_json::to_string(&expected)?,
                    "invalid HVF block device {slot}"
                );
            }
            ("-device", Arg::Lit(value)) => {
                let device: Value = serde_json::from_str(value)?;
                if device["driver"] == "virtio-blk-pci" {
                    let drive = device["drive"].as_str().context("missing drive")?;
                    let id = drives.remove(drive).context("missing disk")?;
                    ensure!(device["id"] == id, "wrong disk for {drive}");
                }
            }
            ("-display", Arg::Lit(value)) if value == "none" => {}
            ("-name", Arg::Lit(value))
                if value == &format!("guest={},debug-threads=on", launch.vm) => {}
            (
                "-object" | "-accel" | "-machine" | "-cpu" | "-smp" | "-m" | "-action",
                Arg::Lit(_),
            ) => {}
            _ => bail!("unsupported HVF argument {flag}"),
        }
    }
    ensure!(
        missing.is_empty()
            && blocks.is_empty()
            && drives.is_empty()
            && listeners.is_empty()
            && switches.is_empty(),
        "incomplete HVF launch"
    );
    Ok(())
}

fn arguments(
    launch: &RenderedLaunch,
    descriptors: &BTreeMap<SlotName, RawFd>,
) -> anyhow::Result<Vec<String>> {
    // Tokio already owns low descriptors. QEMU's fdset numbers are independent of inherited descriptors.
    fn place(arg: &mut Arg, descriptors: &BTreeMap<SlotName, RawFd>) -> anyhow::Result<()> {
        match arg {
            Arg::Fd(slot) => {
                let fd = descriptors
                    .get(slot)
                    .with_context(|| format!("missing descriptor {slot}"))?;
                *arg = Arg::Lit(fd.to_string());
            }
            Arg::Joined(parts) => {
                for part in parts {
                    place(part, descriptors)?;
                }
            }
            Arg::RuntimePath(_) => bail!("HVF requires inherited descriptors"),
            Arg::Lit(_) | Arg::FdSet(_) => {}
        }
        Ok(())
    }
    let mut process = launch.vmm.clone();
    for arg in &mut process.argv {
        place(arg, descriptors)?;
    }
    Ok(launch.argv(&process, &|_| unreachable!())?)
}

fn validate(launch: &RenderedLaunch) -> anyhow::Result<QemuArgv> {
    let plan = native_plan::<QemuHvfLower>(launch)?;
    QemuHvfLower::readback(&plan)?;
    validate_bindings(launch)?;
    ensure!(
        launch.vmm.program == BundleProgram::Qemu
            && launch.sidecars.is_empty()
            && launch.net.is_none(),
        "HVF requires a networkless QEMU launch without sidecars"
    );
    Ok(plan)
}

// A core would contain guest memory. Both limits must survive exec without affecting the runner.
fn forbid_core() -> anyhow::Result<()> {
    let zero = Rlimit {
        current: Some(0),
        maximum: Some(0),
    };
    setrlimit(Resource::Core, zero).context("disabling QEMU core dumps")?;
    let limit = getrlimit(Resource::Core);
    ensure!(
        limit.current == Some(0) && limit.maximum == Some(0),
        "QEMU core dump limit was not applied"
    );
    Ok(())
}

pub fn exec(paths: &Paths, vm: VmId, mut args: impl Iterator<Item = String>) -> anyhow::Result<()> {
    ensure!(
        paths.mode() == HostMode::User,
        "HVF requires a user instance"
    );
    let _lock = lock_for_start(paths, &vm)?;
    check_not_held_down(paths, &vm)?;
    let incarnation: Incarnation = args.next().context("missing HVF incarnation")?.parse()?;
    let start = read_start(paths, &vm)?.context("no HVF start record")?;
    ensure!(start.incarnation == incarnation, "stale HVF incarnation");
    let launch = read_launch(paths, &vm, start.generation)?.context("missing HVF launch")?;
    ensure!(
        launch.vm == vm && launch.generation == start.generation,
        "wrong HVF launch"
    );
    validate(&launch)?;
    let bundle = runtime(paths, &launch)?;
    let hvf = bundle.vz()?.hvf()?;
    let mut descriptors = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for resource in &launch.resources {
        let fd: RawFd = args.next().context("missing HVF descriptor")?.parse()?;
        ensure!(fd >= 3 && seen.insert(fd), "invalid HVF descriptor");
        descriptors.insert(resource.slot.clone(), fd);
    }
    ensure!(args.next().is_none(), "unexpected HVF argument");
    let directory = paths.vm_private(&vm);
    let mut command = std::process::Command::new(hvf.qemu);
    command
        .args(arguments(&launch, &descriptors)?)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &directory)
        .env("TMPDIR", &directory)
        .current_dir(directory);
    forbid_core()?;
    Err(command.exec()).context("executing QEMU with HVF")
}

fn spawn(
    paths: &Paths,
    launch: &RenderedLaunch,
    sockets: &mut Sockets,
    proxy: &Path,
    incarnation: Incarnation,
    firmware: &Path,
    owner: &File,
) -> anyhow::Result<Child> {
    let vm = launch.vm;
    let mut descriptors = Vec::new();
    for resource in &launch.resources {
        let slot = &resource.slot;
        let fd: OwnedFd = match resource.kind {
            LaunchResourceKind::FirmwareCode if slot.as_str() == "firmware" => {
                let code = File::open(firmware)?;
                ensure!(
                    code.metadata()?.len() == 64 << 20,
                    "invalid ARM64 EFI firmware"
                );
                code.into()
            }
            LaunchResourceKind::Nvram { volume: id } if slot.as_str() == "nvram" => {
                let vars = volume(paths, vm, id, Purpose::Nvram, true)?;
                ensure!(
                    vars.metadata()?.len() == 64 << 20,
                    "invalid HVF EFI variable store"
                );
                vars.into()
            }
            LaunchResourceKind::Seed { volume: id } if slot.as_str() == "seed" => {
                volume(paths, vm, id, Purpose::Seed, false)?.into()
            }
            LaunchResourceKind::Volume {
                volume: id,
                writable,
                format: VolumeFormat::Raw,
                ..
            } if slot.as_str().starts_with("disk-") => {
                volume(paths, vm, id, Purpose::Disk, writable)?.into()
            }
            LaunchResourceKind::Listener { socket }
                if matches!(
                    (socket, slot.as_str()),
                    (SocketFile::Qmp, "qmp")
                        | (SocketFile::Events, "events")
                        | (SocketFile::Serial, "serial")
                ) =>
            {
                sockets.bind(paths.vm_socket(&vm, socket))?.into()
            }
            _ => bail!("unsupported HVF resource {slot}"),
        };
        descriptors.push(fd);
    }
    let mut command = Command::new(proxy);
    command
        .arg("hvf-exec")
        .arg(vm.to_string())
        .arg(incarnation.to_string())
        .args(descriptors.iter().map(|fd| fd.as_raw_fd().to_string()))
        .env_clear()
        .envs(paths.environment().iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .kill_on_drop(true);
    // A runner crash must not release the VM while QEMU can still write to it.
    let claim = owner.try_clone()?;
    // The runner has one thread. No other child may start before these files are dropped.
    fcntl_setfd(&claim, FdFlags::empty())?;
    for fd in &descriptors {
        fcntl_setfd(fd, FdFlags::empty())?;
    }
    command.spawn().context("starting QEMU with HVF")
}

async fn launch_guest(
    paths: &Paths,
    launch: &RenderedLaunch,
    start: StartRecord,
    lock: File,
    owner: &File,
    terminate: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    let vm = launch.vm;
    let plan = validate(launch)?;
    let bundle = runtime(paths, launch)?;
    let host: Arc<dyn HostEffects> = Arc::new(UserEffects::vz(paths.clone(), bundle.clone())?);
    let hvf = bundle.vz()?.hvf()?;
    let mut sockets = Sockets::default();
    let control = sockets.bind(paths.control_socket(&vm))?;
    control.set_nonblocking(true)?;
    let (stop, stopped) = watch::channel(false);
    let site = Site {
        control: tokio::net::UnixListener::from_std(control)?,
        guest: None,
        paths: paths.clone(),
        vm,
        clock: Clock::start(),
        stop: stopped,
    };
    let mut child = spawn(
        paths,
        launch,
        &mut sockets,
        &bundle.vz()?.vmm_proxy,
        start.incarnation,
        hvf.ovmf_code,
        owner,
    )?;
    drop(lock);
    let serve = Box::pin(serve_backend::<QemuTranslate>(
        &site,
        &plan,
        plan.control(),
        start,
        None,
    ));
    let monitor = async {
        let outcome = Box::pin(supervise(&mut child, host, launch, terminate)).await;
        let (status, step) = match outcome {
            Ok(result) => result,
            Err(error) => {
                let _ = child.kill().await;
                stop.send_replace(true);
                return Err(error);
            }
        };
        let record = ExitRecord {
            incarnation: start.incarnation,
            code: status.code(),
            signal: status.signal(),
            oom: false,
            at: now()?,
            stop: step,
        };
        let result = finish_run(paths, &vm, &record);
        stop.send_replace(true);
        result?;
        ensure!(status.success(), "QEMU exited with {status}");
        Ok(())
    };
    let (result, served) = tokio::join!(monitor, serve);
    served?;
    result
}

async fn supervise(
    child: &mut Child,
    host: Arc<dyn HostEffects>,
    launch: &RenderedLaunch,
    terminate: impl Future<Output = ()>,
) -> anyhow::Result<(ExitStatus, Option<StopStep>)> {
    let vm = launch.vm;
    let bringup = async {
        let (client, _events) = CtlClient::connect(host.clone(), vm, ClientRole::Vmctl).await?;
        client
            .command(VmmCommand::Bringup, launch.bringup_timeout)
            .await
            .context("bringing up the guest")?;
        anyhow::Ok(())
    };
    tokio::pin!(terminate);
    tokio::select! {
        status = child.wait() => bail!("QEMU exited during bringup with {}", status?),
        _ = &mut terminate => return stop_child(child, host, launch).await,
        result = timeout(Duration::from_millis(launch.bringup_timeout.0), bringup) => {
            result.context("HVF guest bringup timed out")??;
        }
    }
    tokio::select! {
        status = child.wait() => Ok((status?, None)),
        _ = &mut terminate => stop_child(child, host, launch).await,
    }
}

async fn stop_child(
    child: &mut Child,
    host: Arc<dyn HostEffects>,
    launch: &RenderedLaunch,
) -> anyhow::Result<(ExitStatus, Option<StopStep>)> {
    let vm = launch.vm;
    let grace = read_stop_request(host.paths(), &vm)?.unwrap_or(launch.stop.graceful);
    let mut step = StopStep::Quit;
    for (mode, budget) in [
        (StopMode::Acpi, grace),
        (StopMode::Quit, launch.stop.quit_grace),
    ] {
        if matches!(mode, StopMode::Acpi) {
            if !launch.stop.acpi || budget == Millis(0) {
                continue;
            }
            step = StopStep::Asked;
        }
        let request = async {
            let (client, _events) = CtlClient::connect(host.clone(), vm, ClientRole::Vmctl).await?;
            client.command(VmmCommand::Stop(mode), budget).await?;
            anyhow::Ok(())
        };
        let wait = async {
            tokio::select! {
                status = child.wait() => status,
                result = request => {
                    if let Err(error) = result {
                        tracing::warn!(%error, "cannot ask QEMU to stop");
                    }
                    child.wait().await
                }
            }
        };
        if let Ok(status) = timeout(Duration::from_millis(budget.0), wait).await {
            return Ok((status?, Some(step)));
        }
        step = StopStep::GaveUp;
    }
    child.start_kill()?;
    Ok((child.wait().await?, Some(StopStep::Kill)))
}
