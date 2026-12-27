#![cfg(target_os = "macos")]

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

use berth_age::{Key, Recipients};
use berth_backup_core::{
    piece_size,
    wire::{self, Content, FromArchive, Secret, ToArchive},
};
use berth_hostfx::{
    Bundle, Executor, MemoryUnits, Paths, check_not_held_down, lock_vm, prepare_user,
};
use berth_privd_proto::{
    ArchiveJob, ArchiveKind, CoreRequest, HostMode, PoolId, StorageRequest, VolumeOp,
};
use berth_types::{GiB, Name, UnixMillis, VmId, VolumeId};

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
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_berth-archive"));
        cmd.env_clear()
            .envs(self.paths.environment().iter().cloned())
            .env("BERTH_BUNDLE", self.bundle.source())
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
    use rustix::process::{Resource, getrlimit};
    let parent_limit = getrlimit(Resource::Core);
    let guest = Guest::new();
    let disk = File::options()
        .read(true)
        .write(true)
        .open(&guest.path)
        .unwrap();
    disk.write_all_at(b"saved", 0).unwrap();
    let key = Key::generate();
    let (mut reader, mut stream) = guest.connect(ArchiveKind::Read);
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
    assert!(reader.wait().unwrap().success());
    check_not_held_down(&guest.paths, &guest.vm).unwrap();
    disk.write_all_at(b"other", 0).unwrap();
    let (mut writer, mut stream) = guest.connect(ArchiveKind::Write);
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
    assert!(writer.wait().unwrap().success());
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
