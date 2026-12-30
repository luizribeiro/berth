#![allow(clippy::unwrap_used)]

//! The launcher as systemd would start it, with a script in the place of every program. It runs as
//! the user: `roost-conformance` starts it as root, to see it change its account.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::LazyLock,
    time::{Duration, Instant},
};

use roost_hostfx::{
    Bundle, Executor, MemoryUnits, Paths, StartRecord, find_volume, hold_down, lock_vm,
    prepare_user, read_start,
};
use roost_privd_proto::{
    ArchiveJob, ArchiveKind, Arg, BundleProgram, CoreRequest, HostForward, HostMode, HostRequest,
    LAUNCH_VERSION, LaunchLimits, LaunchProcess, LaunchResource, LaunchResourceKind, LaunchStop,
    NetProcess, PoolId, ProcessRole, RenderedLaunch, SidecarRole, SlotName, SocketFile,
    StorageRequest, VolumeFormat, VolumeOp,
};
use roost_types::{
    Blake3, Generation, GiB, ImageFormat, Mac, MiB, Millis, Name, OperationId, Protocol, Reach,
    Sha256, UnixMillis, VmId, VolumeId,
};
use rustix::io::{FdFlags, fcntl_setfd};
use tempfile::TempDir;

const REFUSED: Option<i32> = Some(78);
const FAILED: Option<i32> = Some(1);

static VM: LazyLock<VmId> = LazyLock::new(|| VmId::new(UnixMillis(1), [1; 10]));
static NVRAM: LazyLock<VolumeId> = LazyLock::new(|| volume(2));
static DISK: LazyLock<VolumeId> = LazyLock::new(|| volume(3));

fn volume(number: u8) -> VolumeId {
    VolumeId::new(UnixMillis(1), [number; 10])
}

struct Host {
    dir: TempDir,
    executor: Executor<MemoryUnits>,
    launch: RenderedLaunch,
}

fn which(program: &str) -> String {
    let path = std::env::var_os("PATH").unwrap();
    let found = std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|path| path.exists());
    found.unwrap().display().to_string()
}

/// A program that writes down how it was started, in a file called like itself with `.seen`.
fn stub(path: &Path) {
    let (cat, ls) = (which("cat"), which("ls"));
    let script = format!(
        "#!/bin/sh\n\
         exec >{0}.seen\n\
         for arg in \"$@\"; do echo \"arg $arg\"; done\n\
         {cat} /proc/$$/environ | {1} '\\0' '\\n' | {2} 's/^/env /'\n\
         {cat} /proc/$$/status /proc/$$/limits\n\
         {ls} -l /proc/$$/fd\n",
        path.display(),
        which("tr"),
        which("sed"),
    );
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn slot(name: &str) -> SlotName {
    name.parse().unwrap()
}

fn lit(text: &str) -> Arg {
    Arg::Lit(text.into())
}

impl Host {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("roost-test-")
            .tempdir()
            .unwrap();
        let env: BTreeMap<String, String> = [("XDG_STATE_HOME", "s"), ("XDG_RUNTIME_DIR", "r")]
            .map(|(name, sub)| {
                let path = dir.path().join(sub);
                fs::create_dir(&path).unwrap();
                (name.to_owned(), path.display().to_string())
            })
            .into();
        let paths = Paths::new(HostMode::User, Some(&"t".parse().unwrap()), &env).unwrap();
        prepare_user(&paths).unwrap();

        let mut manifest = String::new();
        for name in [
            "qemu",
            "passt",
            "systemctl",
            "vhost-device-vsock",
            "vmm-proxy",
        ] {
            let path = dir.path().join(name);
            stub(&path);
            manifest += &format!("{name} = \"{}\"\n", path.display());
        }
        for name in ["ovmf-code", "ovmf-vars"] {
            let path = dir.path().join(name);
            fs::write(&path, name).unwrap();
            manifest += &format!("{name} = \"{}\"\n", path.display());
        }
        let bundle = dir.path().join("bundle.toml");
        fs::write(&bundle, manifest).unwrap();
        let bundle = Bundle::load(&bundle).unwrap();

        let resource = |name: &str, kind| LaunchResource {
            slot: slot(name),
            kind,
        };
        let launch = RenderedLaunch {
            v: LAUNCH_VERSION,
            vm: *VM,
            generation: Generation(1),
            runtime: bundle.id(),
            vmm: LaunchProcess {
                role: ProcessRole::Vmm,
                program: BundleProgram::Qemu,
                argv: vec![
                    lit("-monitor"),
                    Arg::Joined(vec![lit("fd="), Arg::Fd(slot("qmp"))]),
                    Arg::RuntimePath(SocketFile::Vhost),
                ],
            },
            sidecars: Vec::new(),
            net: None,
            resources: vec![
                resource("firmware", LaunchResourceKind::FirmwareCode),
                resource("nvram", LaunchResourceKind::Nvram { volume: *NVRAM }),
                resource("disk", disk(*DISK)),
                resource(
                    "qmp",
                    LaunchResourceKind::Listener {
                        socket: SocketFile::Qmp,
                    },
                ),
            ],
            limits: LaunchLimits {
                memory_max: MiB(512),
                tasks_max: 64,
                nofile: 1024,
                cpu_weight: 100,
            },
            bringup_timeout: Millis(1000),
            stop: LaunchStop {
                acpi: true,
                agent: true,
                graceful: Millis(1000),
                quit_grace: Millis(1000),
            },
            backend: "test".into(),
            native_digest: Blake3::of(b""),
        };
        let host = Self {
            dir,
            executor: Executor::new(paths, bundle, MemoryUnits::default()),
            launch,
        };
        let pool = PoolId(Name::default_storage());
        host.ask(StorageRequest::PutPool {
            pool: pool.clone(),
            path: None,
        });
        host.ask(CoreRequest::AllocateUid { vm: *VM });
        host.ask(VolumeOp::CreateNvram {
            id: *NVRAM,
            vm: *VM,
            pool,
        });
        host.create_disk(*DISK, *VM);
        host
    }

    fn ask(&self, request: impl Into<HostRequest>) {
        self.executor.handle(request.into()).unwrap();
    }

    fn create_disk(&self, id: VolumeId, vm: VmId) {
        self.ask(VolumeOp::CreateBlank {
            id,
            vm: Some(vm),
            pool: PoolId(Name::default_storage()),
            size: GiB(1),
        });
    }

    fn paths(&self) -> &Paths {
        self.executor.paths()
    }

    fn apply(&self) {
        self.ask(CoreRequest::Apply {
            launch: Box::new(self.launch.clone()),
            autostart: None,
        });
    }

    fn launcher(&self, role: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_roost-launch"));
        command
            .args(["--role", role, &VM.to_string()])
            .env_clear()
            .envs(self.paths().environment().iter().cloned())
            .env("SECRET", "of the service manager");
        command
    }

    fn launch(&self, role: &str) -> Output {
        self.launcher(role).output().unwrap()
    }

    fn succeeds(&self, role: &str) {
        let output = self.launch(role);
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{errors}");
    }

    /// Fails with this exit code, says why, and starts nothing.
    fn fails(&self, role: &str, code: Option<i32>, why: &str) {
        let output = self.launch(role);
        let errors = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), code, "{errors}");
        assert!(errors.contains(why), "{errors}");
        for program in ["qemu", "passt", "vmm-proxy"] {
            assert!(!self.seen_file(program).exists(), "{program} was started");
        }
    }

    fn seen_file(&self, program: &str) -> PathBuf {
        self.dir.path().join(format!("{program}.seen"))
    }

    fn seen(&self, program: &str) -> Seen {
        Seen(fs::read_to_string(self.seen_file(program)).unwrap())
    }
}

fn disk(volume: VolumeId) -> LaunchResourceKind {
    LaunchResourceKind::Volume {
        volume,
        disk: "disk-root".parse().unwrap(),
        writable: true,
        format: VolumeFormat::Raw,
    }
}

struct Seen(String);

impl Seen {
    fn all(&self, prefix: &str) -> Vec<&str> {
        let lines = self.0.lines();
        lines.filter_map(|line| line.strip_prefix(prefix)).collect()
    }

    fn status(&self, field: &str) -> &str {
        self.all(&format!("{field}:"))[0].trim()
    }

    fn descriptors(&self) -> BTreeMap<u32, &str> {
        let links = self.0.lines().filter_map(|line| line.split_once(" -> "));
        links
            .filter_map(|(entry, target)| {
                let number = entry.rsplit(' ').next()?.parse().ok()?;
                Some((number, target))
            })
            .collect()
    }
}

#[test]
fn the_vmm_gets_what_the_launch_file_says_and_nothing_else() {
    let host = Host::new();
    host.apply();
    // Whoever starts the launcher may be careless.
    let leaked = File::open(host.dir.path()).unwrap();
    fcntl_setfd(&leaked, FdFlags::empty()).unwrap();
    host.succeeds("vmm");

    let seen = host.seen("qemu");
    let runtime = host.paths().vm_private(&VM);
    let vhost = runtime.join("vhost.sock").display().to_string();
    assert_eq!(seen.all("arg "), ["-monitor", "fd=6", &vhost]);
    assert_eq!(seen.all("env "), [""; 0]);
    assert_eq!(seen.status("NoNewPrivs"), "1");
    for set in ["CapInh", "CapPrm", "CapEff", "CapAmb"] {
        assert_eq!(seen.status(set), "0000000000000000", "{set}");
    }

    let core = seen.all("Max core file size")[0].split_whitespace();
    assert_eq!(core.collect::<Vec<_>>(), ["0", "0", "bytes"]);

    let descriptors = seen.descriptors();
    let path_of = |id| {
        let (path, _) = find_volume(host.paths(), id).unwrap().unwrap();
        path.canonicalize().unwrap().display().to_string()
    };
    let firmware = host.dir.path().join("ovmf-code").canonicalize().unwrap();
    assert_eq!(descriptors[&0], "/dev/null");
    assert_eq!(descriptors[&3], firmware.display().to_string());
    assert_eq!(descriptors[&4], path_of(&NVRAM));
    assert_eq!(descriptors[&5], path_of(&DISK));
    assert!(descriptors[&6].starts_with("socket:"));
    let shell_script = host.dir.path().join("qemu").display().to_string();
    let others = descriptors
        .range(7..)
        .filter(|(_, target)| **target != shell_script);
    assert_eq!(others.count(), 0, "{descriptors:?}");

    let socket = fs::metadata(runtime.join("qmp.sock")).unwrap();
    assert_eq!(socket.mode() & 0o777, 0o600);
}

#[test]
fn every_start_has_a_name_of_its_own() {
    let host = Host::new();
    host.apply();
    let start = || -> StartRecord {
        host.succeeds("vmm");
        read_start(host.paths(), &VM).unwrap().unwrap()
    };
    let (first, second) = (start(), start());
    assert_eq!(first.generation, Generation(1));
    assert_ne!(first.incarnation, second.incarnation);
}

#[test]
fn a_move_also_blocks_roles_started_outside_the_executor() {
    let host = Host::new();
    host.apply();
    let operation = OperationId::new(UnixMillis(1), [1; 10]);
    host.executor.block_move(&VM, operation).unwrap();
    for role in ["vmm", "proxy", "net"] {
        host.fails(role, REFUSED, &format!("move {operation} blocks VM"));
    }
    assert_eq!(read_start(host.paths(), &VM).unwrap(), None);
    host.executor.release_move(&VM, operation).unwrap();
    host.succeeds("vmm");
}

#[test]
fn a_vm_without_a_launch_file_does_not_start() {
    Host::new().fails("vmm", FAILED, "no applied generation");
}

#[test]
fn the_disk_of_another_vm_is_refused() {
    let mut host = Host::new();
    let other = volume(4);
    let stranger = VmId::new(UnixMillis(1), [9; 10]);
    host.ask(CoreRequest::AllocateUid { vm: stranger });
    host.create_disk(other, stranger);
    host.apply();
    // A launch file that roost would not have written.
    host.launch.resources[2].kind = disk(other);
    host.overwrite();
    let why = format!("volume {other} does not belong to VM {}", *VM);
    host.fails("vmm", REFUSED, &why);
}

#[test]
fn a_disk_that_is_missing_or_cannot_be_read_is_a_failure() {
    let mut host = Host::new();
    host.apply();
    let (path, _) = find_volume(host.paths(), &DISK).unwrap().unwrap();
    let record = path.with_extension("toml");
    fs::remove_file(&record).unwrap();
    fs::create_dir(&record).unwrap();
    host.fails("vmm", FAILED, &format!("{}.toml", *DISK));
    fs::remove_dir(&record).unwrap();

    let missing = volume(5);
    host.launch.resources[2].kind = disk(missing);
    host.overwrite();
    host.fails("vmm", FAILED, &format!("no volume {missing}"));
}

#[test]
fn a_disk_with_a_damaged_record_is_refused() {
    let host = Host::new();
    host.apply();
    let (path, _) = find_volume(host.paths(), &DISK).unwrap().unwrap();
    fs::write(path.with_extension("toml"), "?").unwrap();
    host.fails("vmm", REFUSED, &format!("{}.toml", *DISK));
}

/// Somebody may start the unit by hand just when roost has seen that the VM is down.
#[test]
fn a_disk_that_changes_hands_during_the_start_is_not_opened() {
    let host = Host::new();
    host.apply();
    let lock = lock_vm(host.paths(), &VM).unwrap();
    let launcher = host.launcher("vmm").stderr(Stdio::piped()).spawn().unwrap();
    let held = host.paths().vm_state(&VM).join("lock");
    let held = held.canonicalize().unwrap();
    let files = PathBuf::from(format!("/proc/{}/fd", launcher.id()));
    let waits = || {
        let files = fs::read_dir(&files).into_iter().flatten().flatten();
        files
            .into_iter()
            .any(|file| fs::read_link(file.path()).is_ok_and(|to| to == held))
    };
    let start = Instant::now();
    while !waits() {
        let limit = Duration::from_secs(60);
        assert!(start.elapsed() < limit, "it does not wait for the lock");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(read_start(host.paths(), &VM).unwrap(), None);
    // What the storage half does while it holds the lock.
    let (disk, _) = find_volume(host.paths(), &DISK).unwrap().unwrap();
    let record = disk.with_extension("toml");
    let stranger = VmId::new(UnixMillis(1), [9; 10]);
    let text = fs::read_to_string(&record).unwrap();
    fs::write(
        &record,
        text.replace(&VM.to_string(), &stranger.to_string()),
    )
    .unwrap();
    drop(lock);
    let output = launcher.wait_with_output().unwrap();
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(errors.contains("does not belong to VM"), "{errors}");
    assert!(!host.seen_file("qemu").exists());
}

#[test]
fn a_volume_that_was_made_for_something_else_is_refused() {
    let mut host = Host::new();
    host.apply();
    host.launch.resources[2].kind = disk(*NVRAM);
    host.launch.resources.remove(1);
    host.overwrite();
    host.fails("vmm", REFUSED, "made for something else");
}

#[test]
fn a_disk_with_another_format_is_refused() {
    let mut host = Host::new();
    host.apply();
    let base = Sha256::of(b"image");
    let resources = &mut host.launch.resources;
    let LaunchResourceKind::Volume { format, .. } = &mut resources[2].kind else {
        panic!("no disk");
    };
    *format = VolumeFormat::Overlay { base, size: GiB(1) };
    // No launch is valid that lacks the image of an overlay.
    resources.push(LaunchResource {
        slot: slot("base"),
        kind: LaunchResourceKind::Image {
            digest: base,
            format: ImageFormat::Qcow2,
        },
    });
    host.overwrite();
    let why = format!("volume {} has another format", *DISK);
    host.fails("vmm", REFUSED, &why);
}

#[test]
fn an_unknown_version_is_refused() {
    let mut host = Host::new();
    host.apply();
    host.launch.v = LAUNCH_VERSION + 1;
    host.overwrite();
    host.fails("vmm", REFUSED, "version");
}

#[test]
fn a_damaged_launch_file_is_refused() {
    let host = Host::new();
    host.apply();
    fs::write(host.launch_file(), b"\xff\xff\xff\xff\xff").unwrap();
    host.fails("vmm", REFUSED, "");
}

/// Even where it is damaged, for the damage could be aimed at whoever reads it.
#[test]
fn a_launch_file_that_others_may_write_is_not_read() {
    let host = Host::new();
    host.apply();
    fs::write(host.launch_file(), b"\xff\xff\xff\xff\xff").unwrap();
    fs::set_permissions(host.launch_file(), fs::Permissions::from_mode(0o666)).unwrap();
    host.fails("vmm", REFUSED, "written by somebody else");
}

#[test]
fn a_link_in_place_of_a_disk_is_not_followed() {
    let host = Host::new();
    host.apply();
    let (path, _) = find_volume(host.paths(), &DISK).unwrap().unwrap();
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("/etc/hostname", &path).unwrap();
    let output = host.launch("vmm");
    assert!(!output.status.success());
    assert!(!host.seen_file("qemu").exists());
}

#[test]
fn a_sidecar_that_ends_early_stops_the_start() {
    let mut host = Host::new();
    host.launch.sidecars.push(LaunchProcess {
        role: ProcessRole::Sidecar(SidecarRole::Vsock),
        program: BundleProgram::VhostDeviceVsock,
        argv: vec![lit("--vm")],
    });
    host.apply();
    host.fails("vmm", FAILED, "ended before it was ready");
    let seen = host.seen("vhost-device-vsock");
    assert_eq!(seen.all("arg "), ["--vm"]);
    assert_eq!(seen.all("env "), [""; 0]);
}

#[test]
fn a_vm_without_a_nic_needs_no_network() {
    let host = Host::new();
    host.apply();
    host.succeeds("net");
    assert!(!host.seen_file("passt").exists());
}

#[test]
fn the_network_serves_the_forwards_of_the_launch_file() {
    let mut host = Host::new();
    host.launch.net = Some(NetProcess {
        mac: Mac::new([2, 0, 0, 0, 0, 1]),
        reach: Reach::Lan,
        forwards: vec![HostForward {
            protocol: Protocol::Tcp,
            host: "127.0.0.1:2222".parse().unwrap(),
            guest_port: 22,
        }],
    });
    host.apply();
    // It has no reason to run without passt, and to end before the VM is a failure.
    let output = host.launch("net");
    let errors = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), FAILED, "{errors}");
    assert!(errors.contains("passt ended"), "{errors}");
    // The proxy of the VM reads from it that somebody watches the ports.
    let port_use = fs::metadata(host.paths().vm_port_use(&VM)).unwrap();
    assert_eq!(port_use.mode() & 0o777, 0o600);
    let seen = host.seen("passt");
    let args = seen.all("arg ");
    // The guest cannot go past the launcher, which has the socket that the VMM knows.
    assert!(!args.contains(&"--socket"), "{args:?}");
    assert!(args.contains(&"127.0.0.1/2222:22"), "{args:?}");
    assert!(args.contains(&"--no-map-gw"), "{args:?}");
    assert_eq!(seen.all("env "), [""; 0]);
    assert_eq!(seen.status("CapEff"), "0000000000000000");
}

#[test]
fn the_proxy_learns_the_vm_and_where_roost_is() {
    let host = Host::new();
    host.apply();
    host.succeeds("proxy");
    let seen = host.seen("vmm-proxy");
    assert_eq!(seen.all("arg "), [VM.to_string()]);
    let mut expected: Vec<_> = host.paths().environment().iter().collect();
    expected.sort();
    let mut env = seen.all("env ");
    env.sort_unstable();
    let expected: Vec<_> = expected
        .iter()
        .map(|(name, value)| format!("{}={}", name, value))
        .collect();
    assert_eq!(env, expected);
}

/// Runs in a directory of its own, because the launcher takes the program that is beside it.
fn archive(host: &Host, role: &str) -> Output {
    let launcher = host.dir.path().join("roost-launch");
    if !launcher.exists() {
        fs::copy(env!("CARGO_BIN_EXE_roost-launch"), &launcher).unwrap();
        stub(&host.dir.path().join("roost-archive"));
    }
    let mut command = Command::new(launcher);
    command
        .args(["--role", role, &VM.to_string()])
        .env_clear()
        .envs(host.paths().environment().iter().cloned())
        .env("NOTIFY_SOCKET", "/run/notify")
        .env("SECRET", "of the service manager");
    command.output().unwrap()
}

fn job(kind: ArchiveKind, volumes: &[VolumeId]) -> CoreRequest {
    CoreRequest::Archive {
        vm: *VM,
        job: ArchiveJob {
            kind,
            volumes: volumes.to_vec(),
        },
    }
}

#[test]
fn a_backup_gets_the_disks_and_nothing_else() {
    let host = Host::new();
    host.ask(job(ArchiveKind::Read, &[*DISK, *NVRAM]));
    let output = archive(&host, "backup");
    assert!(output.status.success(), "{output:?}");
    let seen = host.seen("roost-archive");
    let private = host.paths().vm_private(&VM).display().to_string();
    let qemu = host.dir.path().join("qemu").display().to_string();
    assert_eq!(seen.all("arg "), ["read", &private, &qemu, "raw", "raw"]);
    assert_eq!(seen.all("env "), ["NOTIFY_SOCKET=/run/notify"]);
    assert_eq!(seen.status("NoNewPrivs"), "1");
    let descriptors = seen.descriptors();
    let volume = |id| find_volume(host.paths(), id).unwrap().unwrap().0;
    assert!(descriptors[&3].starts_with("socket:"));
    assert_eq!(Path::new(descriptors[&4]), volume(&DISK));
    assert_eq!(Path::new(descriptors[&5]), volume(&NVRAM));
    let hold = host.paths().archive_file(&VM);
    assert_eq!(Path::new(descriptors[&6]), hold);
    let socket = host.paths().archive_socket(&VM).metadata().unwrap();
    assert_eq!(socket.mode() & 0o777, 0o660);

    // What was allowed to be read may not be written for that reason.
    let output = archive(&host, "restore");
    assert_eq!(output.status.code(), REFUSED, "{output:?}");
}

/// A disk may have changed hands since roostd asked, and the launcher runs as root.
#[test]
fn a_backup_never_reads_the_disk_of_another_vm() {
    let host = Host::new();
    host.ask(job(ArchiveKind::Read, &[*DISK]));
    let (disk, _) = find_volume(host.paths(), &DISK).unwrap().unwrap();
    let record = disk.with_extension("toml");
    let text = fs::read_to_string(&record).unwrap();
    let stranger = VmId::new(UnixMillis(1), [9; 10]).to_string();
    fs::write(&record, text.replace(&VM.to_string(), &stranger)).unwrap();
    let output = archive(&host, "backup");
    assert_eq!(output.status.code(), REFUSED, "{output:?}");
    assert!(!host.seen_file("roost-archive").exists());
}

#[test]
fn a_vm_does_not_start_while_its_disks_are_read() {
    let host = Host::new();
    host.apply();
    host.ask(job(ArchiveKind::Read, &[*DISK]));
    let hold = hold_down(host.paths(), &VM).unwrap();
    host.fails("vmm", FAILED, "in use");
    drop(hold);
    host.succeeds("vmm");
}

impl Host {
    fn launch_file(&self) -> PathBuf {
        self.paths().current(&VM).join("launch.bin")
    }

    fn overwrite(&self) {
        fs::write(
            self.launch_file(),
            postcard::to_stdvec(&self.launch).unwrap(),
        )
        .unwrap();
    }
}
