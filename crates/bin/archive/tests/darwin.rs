#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used)]

use std::{
    collections::BTreeMap,
    fs::{self, File},
    os::unix::{
        fs::{FileExt, MetadataExt, PermissionsExt, symlink},
        net::UnixStream,
    },
    path::PathBuf,
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

use roost_age::{Key, Recipients};
use roost_backup_core::{
    piece_size,
    wire::{self, Content, FromArchive, Secret, ToArchive},
};
use roost_hostfx::{
    Bundle, Executor, MemoryUnits, Paths, check_not_held_down, lock_vm, prepare_user,
};
use roost_privd_proto::{
    ArchiveJob, ArchiveKind, CoreRequest, HostMode, PoolId, StorageRequest, VolumeOp,
};
use roost_types::{GiB, Name, UnixMillis, VmId, VolumeId};

struct Guest {
    _root: tempfile::TempDir,
    paths: Paths,
    bundle: Bundle,
    vm: VmId,
    disk: VolumeId,
    path: PathBuf,
}

impl Guest {
    fn new() -> Self {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let base = root.path();
        let env = BTreeMap::from([
            (
                "XDG_RUNTIME_DIR".into(),
                base.join("r").display().to_string(),
            ),
            (
                "XDG_STATE_HOME".into(),
                base.join("s").display().to_string(),
            ),
        ]);
        let paths = Paths::new(HostMode::User, None, &env).unwrap();
        prepare_user(&paths).unwrap();
        let manifest = base.join("bundle.toml");
        fs::write(&manifest, "vz='/usr/bin/true'\nvmm-proxy='/usr/bin/true'\n").unwrap();
        let bundle = Bundle::load(&manifest).unwrap();
        let host = Executor::new(paths.clone(), bundle.clone(), MemoryUnits::default());
        let vm = VmId::new(UnixMillis(1), [1; 10]);
        let disk = VolumeId::new(UnixMillis(2), [2; 10]);
        let pool = PoolId(Name::default_storage());
        let path = paths.volume(&pool, &disk);
        host.handle(CoreRequest::AllocateUid { vm }.into()).unwrap();
        host.handle(
            StorageRequest::PutPool {
                pool: pool.clone(),
                path: None,
            }
            .into(),
        )
        .unwrap();
        host.handle(
            VolumeOp::CreateBlank {
                id: disk,
                vm: Some(vm),
                pool,
                size: GiB(1),
            }
            .into(),
        )
        .unwrap();
        Self {
            _root: root,
            paths,
            bundle,
            vm,
            disk,
            path,
        }
    }

    fn prepare(&self, kind: ArchiveKind, volumes: Vec<VolumeId>) {
        let host = Executor::new(
            self.paths.clone(),
            self.bundle.clone(),
            MemoryUnits::default(),
        );
        let job = ArchiveJob { kind, volumes };
        host.handle(CoreRequest::Archive { vm: self.vm, job }.into())
            .unwrap();
    }

    fn command(&self, action: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_roost-archive"));
        cmd.env_clear()
            .envs(self.paths.environment().iter().cloned())
            .env("ROOST_BUNDLE", self.bundle.source())
            .arg(action)
            .arg(self.vm.to_string());
        cmd
    }

    fn connect(&self, kind: ArchiveKind) -> (Child, UnixStream) {
        self.prepare(kind, vec![self.disk]);
        let _start = lock_vm(&self.paths, &self.vm).unwrap();
        let action = match kind {
            ArchiveKind::Read => "darwin-read",
            ArchiveKind::Write => "darwin-write",
        };
        let mut process = self.command(action).spawn().unwrap();
        let socket = self.paths.archive_socket(&self.vm);
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            if socket.metadata().is_ok_and(|m| m.mode() & 0o777 == 0o600)
                && let Ok(stream) = UnixStream::connect(&socket)
            {
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                return (process, stream);
            }
            assert!(process.try_wait().unwrap().is_none());
            thread::sleep(Duration::from_millis(10));
        }
        let _ = process.kill();
        let _ = process.wait();
        panic!("no listener at {}", socket.display());
    }

    fn denied(&self, action: &str, reason: &str) {
        let result = self.command(action).output().unwrap();
        let detail = String::from_utf8_lossy(&result.stderr);
        assert!(
            !result.status.success() && detail.contains(reason),
            "{detail}"
        );
    }
}

#[test]
fn archive_process_keeps_the_vm_down_and_restores_encrypted_raw_bytes() {
    let guest = Guest::new();
    encrypted_round_trip(
        &guest,
        |kind| guest.connect(kind),
        |mut child| assert!(child.wait().unwrap().success()),
    );
}

#[test]
#[ignore = "starts disposable launchd archive jobs, requires ROOST_BUNDLE with a sibling roost-archive; shows backup.archive on any"]
fn launchd_archives_restore_encrypted_raw_bytes() {
    use roost_hostfx::{Launchd, UnitKind, UnitManager};
    use roost_privd_proto::RefusalKind;
    use roost_types::OperationId;
    let mut guest = Guest::new();
    let source = PathBuf::from(std::env::var_os("ROOST_BUNDLE").unwrap());
    guest.bundle = Bundle::load(&source).unwrap();
    let host = Executor::new(
        guest.paths.clone(),
        guest.bundle.clone(),
        Launchd::new(guest.paths.clone()).unwrap(),
    );
    let vm = guest.vm;
    let units = host.units();
    struct Cleanup<'a>(&'a Launchd, VmId, &'a Paths);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            for kind in [UnitKind::Backup, UnitKind::Restore] {
                let _ = self.0.stop(&kind.name(self.2, &self.1));
            }
            let until = Instant::now() + Duration::from_secs(5);
            while let Err(error) = self.0.forget(&self.1) {
                if Instant::now() >= until {
                    if !thread::panicking() {
                        panic!("archive job cleanup failed: {error}");
                    }
                    eprintln!("archive job cleanup failed: {error}");
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
    let _cleanup = Cleanup(units, vm, &guest.paths);
    // A daemon can lose the reply before connecting to the worker.
    let pending = ArchiveJob {
        kind: ArchiveKind::Read,
        volumes: vec![guest.disk],
    };
    host.handle(CoreRequest::Archive { vm, job: pending }.into())
        .unwrap();
    assert!(guest.paths.archive_socket(&vm).exists());
    let connect = |kind| {
        let job = ArchiveJob {
            kind,
            volumes: vec![guest.disk],
        };
        host.handle(CoreRequest::Archive { vm, job }.into())
            .unwrap();
        let unit = match kind {
            ArchiveKind::Read => UnitKind::Backup,
            ArchiveKind::Write => UnitKind::Restore,
        }
        .name(&guest.paths, &vm);
        assert!(
            units
                .states(&unit)
                .unwrap()
                .iter()
                .any(|state| !state.active.is_down())
        );
        for runner in [UnitKind::Vmm, UnitKind::Proxy] {
            assert!(
                units
                    .states(&runner.name(&guest.paths, &vm))
                    .unwrap()
                    .iter()
                    .all(|state| state.active.is_down())
            );
        }
        let operation = OperationId::new(UnixMillis(2), [7; 10]);
        assert_eq!(
            host.handle(CoreRequest::BlockMove { vm, operation }.into())
                .unwrap_err()
                .kind,
            RefusalKind::Busy
        );
        let other = ArchiveJob {
            kind: match kind {
                ArchiveKind::Read => ArchiveKind::Write,
                ArchiveKind::Write => ArchiveKind::Read,
            },
            volumes: vec![guest.disk],
        };
        assert_eq!(
            host.handle(CoreRequest::Archive { vm, job: other }.into())
                .unwrap_err()
                .kind,
            RefusalKind::Busy
        );
        let path = guest.paths.archive_socket(&vm);
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
        let stream = UnixStream::connect(path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        (unit, stream)
    };
    let wait = |unit: String| {
        let until = Instant::now() + Duration::from_secs(10);
        while units
            .states(&unit)
            .unwrap()
            .iter()
            .any(|state| !state.active.is_down())
        {
            assert!(Instant::now() < until, "{unit} did not stop");
            thread::sleep(Duration::from_millis(50));
        }
    };
    encrypted_round_trip(&guest, connect, wait);
}

fn encrypted_round_trip<T>(
    guest: &Guest,
    connect: impl Fn(ArchiveKind) -> (T, UnixStream),
    wait: impl Fn(T),
) {
    use rustix::process::{Resource, getrlimit};
    let parent_limit = getrlimit(Resource::Core);
    let disk = File::options()
        .read(true)
        .write(true)
        .open(&guest.path)
        .unwrap();
    disk.write_all_at(b"saved", 0).unwrap();
    let key = Key::generate();
    let (reader, mut stream) = connect(ArchiveKind::Read);
    assert!(check_not_held_down(&guest.paths, &guest.vm).is_err());
    guest.denied("darwin-read", "already owns");
    let job = ToArchive::Read {
        recipient: key.recipient(),
        digest_key: [3; 32],
    };
    wire::send(&mut stream, &job, &[]).unwrap();
    let size = 1 << 30;
    assert_eq!(
        wire::receive::<FromArchive>(&mut stream).unwrap().0,
        FromArchive::Disk { disk: 0, size }
    );
    let (part, bytes) = wire::receive(&mut stream).unwrap();
    assert!(matches!(
        part,
        FromArchive::Piece {
            disk: 0,
            part: 0,
            ..
        }
    ));
    assert_eq!(
        wire::receive::<FromArchive>(&mut stream).unwrap().0,
        FromArchive::End
    );
    wait(reader);
    check_not_held_down(&guest.paths, &guest.vm).unwrap();
    disk.write_all_at(b"other", 0).unwrap();
    let (writer, mut stream) = connect(ArchiveKind::Write);
    let door = Key::generate();
    let recipient = Recipients::parse([door.recipient().as_str()]).unwrap();
    let job = ToArchive::Write {
        door: Secret(door.secret().to_string()),
        series: recipient.seal(key.secret().as_bytes()).unwrap(),
        disks: vec![Content {
            size,
            chunk: piece_size(size),
            same_size: false,
        }],
    };
    wire::send(&mut stream, &job, &[]).unwrap();
    wire::send(&mut stream, &ToArchive::Piece { disk: 0, part: 0 }, &bytes).unwrap();
    wire::send(&mut stream, &ToArchive::End, &[]).unwrap();
    assert_eq!(
        wire::receive::<FromArchive>(&mut stream).unwrap().0,
        FromArchive::End
    );
    wait(writer);
    let mut result = [0; 5];
    disk.read_exact_at(&mut result, 0).unwrap();
    assert_eq!(&result, b"saved");
    assert!(!guest.paths.archive_socket(&guest.vm).exists());
    assert_eq!(getrlimit(Resource::Core), parent_limit);
}

#[test]
fn a_darwin_archive_rejects_stale_or_unsafe_jobs() {
    let guest = Guest::new();
    guest.prepare(ArchiveKind::Write, vec![guest.disk, guest.disk]);
    guest.denied("darwin-write", "duplicate volume");
    guest.prepare(ArchiveKind::Write, vec![guest.disk]);
    guest.denied("darwin-read", "for something else");
    fs::set_permissions(&guest.path, fs::Permissions::from_mode(0o666)).unwrap();
    guest.denied("darwin-write", "single-link");
    fs::set_permissions(&guest.path, fs::Permissions::from_mode(0o600)).unwrap();
    let state = guest.paths.vm_state(&guest.vm);
    let runner = File::open(&state).unwrap();
    runner.lock().unwrap();
    guest.denied("darwin-write", "already owns");
    drop(runner);
    let machine = File::create(state.join("vz-machine-id")).unwrap();
    machine.lock().unwrap();
    guest.denied("darwin-write", "VZ still owns");
    drop(machine);
    let elsewhere = state.join("elsewhere");
    fs::write(&elsewhere, b"untouched").unwrap();
    fs::remove_file(&guest.path).unwrap();
    fs::hard_link(&elsewhere, &guest.path).unwrap();
    guest.denied("darwin-write", "single-link");
    fs::remove_file(&guest.path).unwrap();
    symlink(&elsewhere, &guest.path).unwrap();
    guest.denied("darwin-write", "opening");
    assert_eq!(fs::read(elsewhere).unwrap(), b"untouched");
}
