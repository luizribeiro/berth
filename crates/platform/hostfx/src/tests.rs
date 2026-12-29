//! The executor against a real directory tree, with units that are only remembered. System mode
//! runs under another root directory and only pretends to change owners.

use std::{
    collections::BTreeMap,
    fs::{File, Metadata},
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use roost_privd_proto::{
    ActiveState, AdmitImage, ArchiveJob, ArchiveKind, Arg, BundleProgram, ConsoleLog, CoreRequest,
    ExitRecord, HostMode, HostReply, HostRequest, HostResult, LAUNCH_VERSION, LaunchLimits,
    LaunchProcess, LaunchResource, LaunchResourceKind, LaunchStop, PROTO, PoolId, ProcessRole,
    RefusalKind, RenderedLaunch, StorageRequest, UnitState, UnitVerb, VolumeFormat, VolumeOp,
    VolumeReply,
};
use roost_types::{
    Autostart, Blake3, DeviceSlot, Generation, GiB, ImageFormat, Incarnation, MiB, Millis, Name,
    OperationId, RuntimeId, Sha256, UnixMillis, VmId, VolumeId,
};
use tempfile::TempDir;

use crate::{
    Bundle, Executor, MemoryUnits, Paths, Programs, Ring, StartRecord, UnitKind, UnitManager,
    accounts,
    accounts::{Chown, Owner, Ownership},
    finish_run, limit_stops, memory, read_launch, read_stop_request, render_tmpfiles, render_units,
    runtime, stop_of_run, storage_roots, write_exit, write_start,
};

const IMAGE: &[u8] = b"pretend this is a disk image";

/// Remembers owners by inode, because only root can change them.
#[derive(Default)]
struct Owners(Mutex<BTreeMap<u64, Owner>>);

impl Chown for Owners {
    fn set(&self, file: &File, owner: Owner) -> std::io::Result<()> {
        self.0.lock().unwrap().insert(file.metadata()?.ino(), owner);
        Ok(())
    }

    fn get(&self, metadata: &Metadata) -> Owner {
        let owners = self.0.lock().unwrap();
        owners.get(&metadata.ino()).copied().unwrap_or(Owner {
            uid: metadata.uid(),
            gid: metadata.gid(),
        })
    }
}

struct Host {
    root: TempDir,
    executor: Executor<MemoryUnits>,
}

fn paths(mode: HostMode, root: &Path) -> Paths {
    let env = BTreeMap::from([
        ("HOME".to_owned(), "/home/me".to_owned()),
        ("XDG_RUNTIME_DIR".to_owned(), "/run/user/1000".to_owned()),
    ]);
    Paths::new(mode, None, &env).unwrap().under(root)
}

fn executor(mode: HostMode, root: &Path, bundle: Bundle) -> Executor<MemoryUnits> {
    let mut executor = Executor::new(paths(mode, root), bundle, MemoryUnits::default())
        .with_storage_roots(vec![root.join("srv")]);
    executor.ownership = Ownership::pretend(mode, Arc::new(Owners::default()));
    executor.ownership.top = root.canonicalize().unwrap();
    executor
}

fn id(n: u8) -> VolumeId {
    VolumeId::new(UnixMillis(1), [n; 10])
}

fn vm(n: u8) -> VmId {
    VmId::new(UnixMillis(1), [n; 10])
}

fn pool() -> PoolId {
    PoolId("default".parse().unwrap())
}

fn base() -> Sha256 {
    Sha256::of(IMAGE)
}

fn admit(staged: &str) -> StorageRequest {
    StorageRequest::AdmitImage(AdmitImage {
        pool: pool(),
        staged: staged.parse().unwrap(),
        sha256: base(),
        format: ImageFormat::Qcow2,
        virtual_size: 1 << 30,
    })
}

fn overlay(volume: u8, owner: u8) -> VolumeOp {
    VolumeOp::CreateOverlay {
        id: id(volume),
        vm: vm(owner),
        pool: pool(),
        base: base(),
        size: GiB(2),
    }
}

fn make_fifo(path: &Path) {
    let (kind, mode) = (rustix::fs::FileType::Fifo, 0o600.into());
    rustix::fs::mknodat(rustix::fs::CWD, path, kind, mode, 0).unwrap();
}

impl Host {
    /// With the default pool, and an image in it.
    fn new(mode: HostMode) -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("bundle")).unwrap();
        let bundle = Bundle::placeholder(&root.path().join("bundle")).unwrap();
        let paths = paths(mode, root.path());
        std::fs::create_dir_all(paths.daemon()).unwrap();
        let host = Self {
            executor: executor(mode, root.path(), bundle),
            root,
        };
        host.ok(StorageRequest::PutPool {
            pool: pool(),
            path: None,
        });
        host.stage("image");
        host.ok(admit("image"));
        host
    }

    fn paths(&self) -> &Paths {
        self.executor.paths()
    }

    fn stage(&self, name: &str) -> PathBuf {
        let path = self.paths().staging(&pool()).join(name);
        std::fs::write(&path, IMAGE).unwrap();
        path
    }

    fn call(&self, request: impl Into<HostRequest>) -> HostResult {
        self.executor.handle(request.into())
    }

    /// Repeats the request too, because a crash may have hidden the first answer.
    #[track_caller]
    fn ok(&self, request: impl Into<HostRequest>) -> HostReply {
        let request = request.into();
        let reply = self.call(request.clone()).unwrap();
        assert_eq!(self.call(request).unwrap(), reply);
        reply
    }

    #[track_caller]
    fn refused(&self, request: impl Into<HostRequest>) -> RefusalKind {
        self.call(request).unwrap_err().kind
    }

    /// Holds the lock of a VM like the other half of roost-privd, and does `meanwhile` once the
    /// request waits for it.
    fn call_while_locked(
        &self,
        n: u8,
        request: impl Into<HostRequest>,
        meanwhile: impl FnOnce(),
    ) -> HostResult {
        let request = request.into();
        let path = self.paths().vm_lock(&vm(n)).canonicalize().unwrap();
        #[cfg(target_os = "macos")]
        let opened = || {
            use std::os::unix::fs::MetadataExt;
            let ino = path.metadata().unwrap().ino();
            std::fs::read_dir("/dev/fd")
                .unwrap()
                .flatten()
                .filter(|file| file.path().metadata().is_ok_and(|m| m.ino() == ino))
                .count()
        };
        #[cfg(not(target_os = "macos"))]
        let opened = || {
            let files = std::fs::read_dir("/proc/self/fd").unwrap().flatten();
            files
                .filter(|file| file.path().read_link().is_ok_and(|to| to == path))
                .count()
        };
        let lock = accounts::lock_vm(self.paths(), &vm(n)).unwrap();
        std::thread::scope(|scope| {
            let calling = scope.spawn(|| self.executor.handle(request));
            while opened() < 2 {
                assert!(!calling.is_finished(), "it did not wait");
                std::thread::yield_now();
            }
            meanwhile();
            drop(lock);
            calling.join().unwrap()
        })
    }

    /// An account and the volumes that [`Host::launch`] refers to.
    fn define(&self, n: u8) {
        self.ok(CoreRequest::AllocateUid { vm: vm(n) });
        self.ok(overlay(n, n));
        self.ok(VolumeOp::CreateNvram {
            id: id(100 + n),
            vm: vm(n),
            pool: pool(),
        });
        self.ok(VolumeOp::WriteSeed {
            id: id(200 + n),
            vm: vm(n),
            pool: pool(),
            iso: vec![n; 100],
        });
    }

    fn launch(&self, n: u8, generation: u64) -> Box<RenderedLaunch> {
        let kinds = [
            ("kvm", LaunchResourceKind::Kvm),
            (
                "root",
                LaunchResourceKind::Volume {
                    volume: id(n),
                    disk: DeviceSlot::disk(&Name::root_disk()),
                    writable: true,
                    format: VolumeFormat::Overlay {
                        base: base(),
                        size: GiB(2),
                    },
                },
            ),
            (
                "base",
                LaunchResourceKind::Image {
                    digest: base(),
                    format: ImageFormat::Qcow2,
                },
            ),
            (
                "nvram",
                LaunchResourceKind::Nvram {
                    volume: id(100 + n),
                },
            ),
            (
                "seed",
                LaunchResourceKind::Seed {
                    volume: id(200 + n),
                },
            ),
        ];
        Box::new(RenderedLaunch {
            v: LAUNCH_VERSION,
            vm: vm(n),
            generation: Generation(generation),
            runtime: self.executor.bundle().id(),
            vmm: LaunchProcess {
                role: ProcessRole::Vmm,
                program: BundleProgram::Qemu,
                argv: vec![Arg::Lit("-S".into())],
            },
            sidecars: Vec::new(),
            net: None,
            resources: kinds
                .into_iter()
                .map(|(slot, kind)| LaunchResource {
                    slot: slot.parse().unwrap(),
                    kind,
                })
                .collect(),
            limits: LaunchLimits {
                memory_max: MiB(2560),
                tasks_max: 256,
                nofile: 1024,
                cpu_weight: 100,
            },
            bringup_timeout: Millis(30_000),
            stop: LaunchStop {
                acpi: true,
                agent: true,
                graceful: Millis(90_000),
                quit_grace: Millis(5_000),
            },
            backend: "qemu".into(),
            native_digest: Blake3::of(b"argv"),
        })
    }

    fn apply(&self, launch: Box<RenderedLaunch>) -> CoreRequest {
        CoreRequest::Apply {
            launch,
            autostart: None,
        }
    }

    fn unit(&self, n: u8, verb: UnitVerb) -> CoreRequest {
        CoreRequest::Unit { vm: vm(n), verb }
    }

    fn states(&self) -> Vec<UnitState> {
        match self.call(CoreRequest::UnitStates).unwrap() {
            HostReply::Units(states) => states,
            other => panic!("{other:?}"),
        }
    }

    /// What the launcher does first.
    fn mark_started(&self, n: u8, generation: u64) -> StartRecord {
        let record = StartRecord {
            incarnation: Incarnation::new(UnixMillis(5), [n; 10]),
            generation: Generation(generation),
        };
        accounts::prepare_with(self.paths(), &self.executor.ownership, &vm(n)).unwrap();
        write_start(self.paths(), &vm(n), &record).unwrap();
        record
    }

    fn files(&self) -> Vec<String> {
        fn walk(path: &Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(path).into_iter().flatten() {
                let path = entry.unwrap().path();
                found.push(path.display().to_string());
                if path.symlink_metadata().unwrap().is_dir() {
                    walk(&path, found);
                }
            }
        }
        let mut found = Vec::new();
        for top in [
            self.paths().state(),
            self.paths().runtime(),
            self.paths().units(),
        ] {
            walk(top, &mut found);
        }
        found.sort();
        found
    }
}

#[test]
fn a_vm_leaves_nothing_behind_in_either_mode() {
    for mode in [HostMode::User, HostMode::System] {
        let host = Host::new(mode);
        host.define(1);
        host.ok(host.apply(host.launch(1, 1)));
        assert_eq!(
            read_launch(host.paths(), &vm(1), Generation(1)).unwrap(),
            Some(*host.launch(1, 1))
        );
        host.ok(host.unit(1, UnitVerb::Start));
        let start = host.mark_started(1, 1);
        let states = host.states();
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].vmm, ActiveState::Active);
        assert_eq!(states[0].generation, Generation(1));
        assert_eq!(states[0].incarnation, Some(start.incarnation));

        assert_eq!(
            host.refused(CoreRequest::Forget { vm: vm(1) }),
            RefusalKind::Busy
        );
        host.ok(host.unit(
            1,
            UnitVerb::Stop {
                graceful: Millis(5),
            },
        ));
        assert_eq!(
            host.refused(CoreRequest::Forget { vm: vm(1) }),
            RefusalKind::Busy
        );
        for volume in [1, 101, 201] {
            host.call(VolumeOp::Remove { id: id(volume) }).unwrap();
        }
        host.ok(CoreRequest::Forget { vm: vm(1) });

        let vm = vm(1).to_string();
        let left: Vec<_> = host
            .files()
            .into_iter()
            .filter(|file| {
                file.contains(&vm) || file.contains("/runtimes/") || file.contains(".new")
            })
            .collect();
        assert_eq!(left, Vec::<String>::new(), "{mode:?}");
    }
}

#[test]
fn generations_only_move_forward() {
    let host = Host::new(HostMode::System);
    assert_eq!(
        host.refused(host.apply(host.launch(1, 1))),
        RefusalKind::Missing,
        "without an account"
    );
    host.define(1);
    assert_eq!(
        host.refused(host.unit(1, UnitVerb::Start)),
        RefusalKind::Missing
    );
    host.ok(host.apply(host.launch(1, 1)));

    let mut other = host.launch(1, 1);
    other.limits.tasks_max = 1;
    assert_eq!(host.refused(host.apply(other)), RefusalKind::Exists);

    // A crash after the file and before the link.
    let next = host.paths().generation(&vm(1), Generation(2));
    std::fs::create_dir(&next).unwrap();
    std::fs::write(next.join("launch.bin"), b"half").unwrap();
    host.ok(host.apply(host.launch(1, 2)));
    assert!(!host.paths().generation(&vm(1), Generation(1)).exists());
    assert_eq!(
        host.refused(host.apply(host.launch(1, 1))),
        RefusalKind::Invalid
    );
    // The ones between never got here.
    host.ok(host.apply(host.launch(1, 9)));
    assert_eq!(
        host.refused(host.apply(host.launch(1, 8))),
        RefusalKind::Invalid
    );
}

#[test]
fn a_vm_with_a_damaged_launch_file_can_be_stopped_and_gets_another_one() {
    let host = Host::new(HostMode::System);
    let applied = |generation: Option<u64>| {
        let asked = host.ok(CoreRequest::Applied { vm: vm(1) });
        assert_eq!(asked, HostReply::Applied(generation.map(Generation)));
    };
    host.define(1);
    applied(None);
    host.ok(host.apply(host.launch(1, 1)));
    applied(Some(1));

    let file = |generation| host.paths().launch_file(&vm(1), Generation(generation));
    let runtime = host.paths().runtime_file(&host.executor.bundle().id());
    let damages: [&dyn Fn(u64); 3] = [
        &|now| std::fs::write(file(now), "?").unwrap(),
        &|now| std::fs::remove_file(file(now)).unwrap(),
        &|_| std::fs::remove_file(&runtime).unwrap(),
    ];
    for (damage, now) in damages.into_iter().zip(1..) {
        damage(now);
        applied(None);
        host.ok(host.apply(host.launch(1, now + 1)));
        applied(Some(now + 1));
        host.ok(host.unit(1, UnitVerb::Start));
        host.ok(host.unit(1, UnitVerb::Kill));
    }

    host.ok(host.unit(1, UnitVerb::Start));
    host.mark_started(1, 4);
    std::fs::write(file(4), "?").unwrap();
    for old in [3, 4] {
        host.refused(host.apply(host.launch(1, old)));
    }
    assert_eq!(stop_of_run(host.paths(), &vm(1)).graceful, Millis(90_000));
    let graceful = Millis(7);
    host.ok(host.unit(1, UnitVerb::Stop { graceful }));
    assert_eq!(
        read_stop_request(host.paths(), &vm(1)).unwrap(),
        Some(graceful)
    );
    host.ok(host.apply(host.launch(1, 5)));
}

#[test]
fn a_changed_stop_time_counts_for_a_vmm_that_runs() {
    let host = Host::new(HostMode::User);
    host.define(1);
    let mut started = host.launch(1, 1);
    started.stop.graceful = Millis(45_000);
    host.ok(host.apply(started.clone()));
    host.mark_started(1, 1);
    assert_eq!(stop_of_run(host.paths(), &vm(1)), started.stop);
    let mut next = host.launch(1, 2);
    next.stop = LaunchStop {
        acpi: false,
        agent: false,
        graceful: Millis(600_000),
        quit_grace: Millis(1_000),
    };
    host.ok(host.apply(next));
    let mixed = LaunchStop {
        agent: false,
        graceful: Millis(600_000),
        ..started.stop
    };
    assert_eq!(stop_of_run(host.paths(), &vm(1)), mixed);

    let current = host.paths().launch_file(&vm(1), Generation(2));
    std::fs::write(current, "?").unwrap();
    assert_eq!(stop_of_run(host.paths(), &vm(1)), started.stop);
}

#[test]
fn a_launch_cannot_borrow_what_belongs_to_another_vm() {
    let host = Host::new(HostMode::System);
    host.define(1);
    host.define(2);
    let refusal = |change: &dyn Fn(&mut RenderedLaunch)| {
        let mut launch = host.launch(1, 1);
        change(&mut launch);
        host.call(host.apply(launch)).unwrap_err()
    };
    let with = |change: &dyn Fn(&mut RenderedLaunch)| refusal(change).kind;
    let invalid = |change: &dyn Fn(&mut RenderedLaunch), why: &str| {
        let refusal = refusal(change);
        assert_eq!(refusal.kind, RefusalKind::Invalid, "{refusal}");
        assert!(refusal.message.contains(why), "{refusal}");
    };
    let nvram = |volume| LaunchResourceKind::Nvram { volume };
    let disk = |format| LaunchResourceKind::Volume {
        volume: id(1),
        disk: DeviceSlot::disk(&Name::root_disk()),
        writable: true,
        format,
    };
    assert_eq!(
        with(&|l| l.resources[3].kind = nvram(id(102))),
        RefusalKind::NotOwned
    );
    assert_eq!(
        with(&|l| l.resources[3].kind = nvram(id(9))),
        RefusalKind::Missing
    );
    invalid(
        &|l| {
            l.resources.pop();
            l.resources[3].kind = nvram(id(201));
        },
        "made for something else",
    );
    // A guest could then write the header itself.
    invalid(
        &|l| l.resources[1].kind = disk(VolumeFormat::Raw),
        "has another format",
    );
    for (base, size) in [(base(), 3), (Sha256::of(b"another image"), 2)] {
        invalid(
            &|l| {
                l.resources[1].kind = disk(VolumeFormat::Overlay {
                    base,
                    size: GiB(size),
                });
                // No launch is valid that lacks the image of an overlay.
                l.resources[2].kind = LaunchResourceKind::Image {
                    digest: base,
                    format: ImageFormat::Qcow2,
                };
            },
            &format!("volume {} has another format", id(1)),
        );
    }
    assert_eq!(
        with(&|l| {
            l.resources[2].kind = LaunchResourceKind::Image {
                digest: base(),
                format: ImageFormat::Raw,
            };
        }),
        RefusalKind::Invalid
    );
    assert_eq!(
        with(&|l| l.runtime = RuntimeId(Blake3::of(b"elsewhere"))),
        RefusalKind::Invalid
    );
    assert_eq!(
        with(&|l| l.vmm.program = BundleProgram::CloudHypervisor),
        RefusalKind::Unsupported
    );
    assert_eq!(
        with(&|l| l.vmm.argv.push(Arg::Lit("/etc/shadow".into()))),
        RefusalKind::Invalid
    );
}

#[test]
fn volumes_change_hands_only_while_nobody_uses_them() {
    let host = Host::new(HostMode::System);
    host.define(1);
    host.define(2);
    host.ok(host.apply(host.launch(1, 1)));
    host.ok(host.unit(1, UnitVerb::Start));
    let copy = |from| VolumeOp::Copy {
        from: id(from),
        id: id(50),
        vm: vm(2),
        pool: pool(),
    };
    let unit = UnitKind::Vmm.name(host.paths(), &vm(1));
    for state in [ActiveState::Activating, ActiveState::Active] {
        host.executor.units().set(&unit, state);
        for op in [
            VolumeOp::Remove { id: id(1) },
            VolumeOp::Detach {
                id: id(1),
                vm: vm(1),
            },
            copy(1),
        ] {
            assert_eq!(host.refused(op), RefusalKind::Busy);
        }
    }
    let attach = VolumeOp::Attach {
        id: id(1),
        vm: vm(2),
    };
    assert_eq!(host.refused(attach.clone()), RefusalKind::NotOwned);
    host.ok(host.unit(1, UnitVerb::Kill));
    host.ok(VolumeOp::Detach {
        id: id(1),
        vm: vm(2),
    });
    assert_eq!(host.refused(attach.clone()), RefusalKind::NotOwned);
    host.ok(VolumeOp::Detach {
        id: id(1),
        vm: vm(1),
    });
    host.ok(attach);
    host.ok(copy(1));
    // A copy that is done stays done for whoever did not hear of it.
    host.define(3);
    let copy = |from| VolumeOp::Copy {
        from: id(from),
        id: id(51),
        vm: vm(3),
        pool: pool(),
    };
    host.ok(copy(1));
    host.call(VolumeOp::Remove { id: id(1) }).unwrap();
    host.ok(copy(1));
    assert_eq!(
        host.refused(VolumeOp::Remove { id: id(99) }),
        RefusalKind::Missing
    );
}

/// They have the account of the VM, so its VMM could have passed them what it had open.
#[test]
fn a_volume_stays_while_the_helpers_of_its_vm_run() {
    let host = Host::new(HostMode::System);
    host.define(1);
    host.ok(host.apply(host.launch(1, 1)));
    let detach = VolumeOp::Detach {
        id: id(1),
        vm: vm(1),
    };
    let units = host.executor.units();
    for kind in [UnitKind::Proxy, UnitKind::Net] {
        let unit = kind.name(host.paths(), &vm(1));
        for op in [detach.clone(), VolumeOp::Remove { id: id(1) }] {
            crate::UnitManager::start(units, &unit).unwrap();
            // One that cannot start would never end by itself.
            units.set(&unit, ActiveState::Activating);
            assert_eq!(host.refused(op), RefusalKind::Busy, "{unit}");
            let last = units.calls().pop();
            assert_eq!(last, Some(format!("stop {unit}")));
        }
    }
    host.ok(detach);
}

#[test]
fn a_vm_does_not_start_while_its_volumes_change_hands() {
    let host = Host::new(HostMode::System);
    host.define(1);
    host.ok(host.apply(host.launch(1, 1)));
    let unit = UnitKind::Vmm.name(host.paths(), &vm(1));
    let start = format!("start {unit}");
    let started = || host.executor.units().calls().contains(&start);
    let result = host.call_while_locked(1, host.unit(1, UnitVerb::Start), || assert!(!started()));
    result.unwrap();
    assert!(started());

    let detach = VolumeOp::Detach {
        id: id(1),
        vm: vm(1),
    };
    for op in [detach, VolumeOp::Remove { id: id(1) }] {
        host.executor.units().set(&unit, ActiveState::Inactive);
        let result = host.call_while_locked(1, op, || {
            host.executor.units().set(&unit, ActiveState::Activating);
        });
        assert_eq!(result.unwrap_err().kind, RefusalKind::Busy);
    }
}

#[test]
fn a_copy_of_a_volume_that_was_used_meanwhile_is_not_kept() {
    let host = Host::new(HostMode::System);
    host.define(1);
    host.define(2);
    let first = host.mark_started(1, 1).incarnation;
    let second = Incarnation::new(UnixMillis(6), [1; 10]);
    // Whoever opens it waits until something is written.
    let record = host.paths().vm_record(&vm(1)).join("incarnation");
    std::fs::remove_file(&record).unwrap();
    make_fifo(&record);
    let write = |run: Incarnation| std::fs::write(&record, format!("{run}\n")).unwrap();
    for (copy, after) in [(95, second), (96, first)] {
        let path = host.paths().volume(&pool(), &id(copy));
        let hidden = path.with_file_name(format!(".{}.new", id(copy)));
        let result = std::thread::scope(|scope| {
            let copying = scope.spawn(|| {
                host.call(VolumeOp::Copy {
                    from: id(1),
                    id: id(copy),
                    vm: vm(2),
                    pool: pool(),
                })
            });
            write(first);
            while !hidden.exists() {
                std::thread::yield_now();
            }
            write(after);
            copying.join().unwrap()
        });
        if after == first {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().kind, RefusalKind::Busy);
        }
        assert_eq!(path.exists(), after == first);
        assert!(!hidden.exists());
    }
}

/// The account of a VM can write anything into its volumes, so roost must neither believe nor
/// follow what is in there.
#[test]
fn a_hostile_volume_header_changes_nothing() {
    let host = Host::new(HostMode::System);
    host.define(1);
    host.define(2);
    let victim = host.root.path().join("victim");
    std::fs::write(&victim, b"precious").unwrap();
    let hostile = format!("QFI\u{fb}\0\0\0\u{3}data_file={}", victim.display());
    let volume = host.paths().volume(&pool(), &id(1));
    std::fs::write(&volume, &hostile).unwrap();

    host.ok(VolumeOp::Copy {
        from: id(1),
        id: id(60),
        vm: vm(2),
        pool: pool(),
    });
    let copy = std::fs::read(host.paths().volume(&pool(), &id(60))).unwrap();
    assert_eq!(copy, hostile.as_bytes());
    host.ok(VolumeOp::Detach {
        id: id(1),
        vm: vm(1),
    });
    host.ok(VolumeOp::Attach {
        id: id(1),
        vm: vm(1),
    });
    let usage = host.call(VolumeOp::Usage { pool: pool() }).unwrap();
    let HostReply::Volume(VolumeReply::Usage { total, used, free }) = usage else {
        panic!("{usage:?}");
    };
    assert!(free > 0 && used + free <= total);
    host.ok(host.apply(host.launch(1, 1)));

    std::fs::remove_file(&volume).unwrap();
    symlink(&victim, &volume).unwrap();
    let copy = VolumeOp::Copy {
        from: id(1),
        id: id(61),
        vm: vm(2),
        pool: pool(),
    };
    assert_eq!(host.refused(copy), RefusalKind::Io);
    host.call(VolumeOp::Remove { id: id(1) }).unwrap();
    assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
}

fn grow(volume: u8, size: u64) -> VolumeOp {
    VolumeOp::Grow {
        id: id(volume),
        size: GiB(size),
    }
}

#[test]
fn a_blank_disk_grows_while_its_vm_runs_and_nothing_makes_it_smaller() {
    let host = Host::new(HostMode::System);
    host.define(1);
    host.ok(VolumeOp::CreateBlank {
        id: id(70),
        vm: Some(vm(1)),
        pool: pool(),
        size: GiB(1),
    });
    let unit = UnitKind::Vmm.name(host.paths(), &vm(1));
    host.executor.units().set(&unit, ActiveState::Active);
    let path = host.paths().volume(&pool(), &id(70));
    let length = || path.metadata().unwrap().len() >> 30;
    // Everybody looks at the length before changing it.
    std::thread::scope(|scope| {
        for size in 2..=9 {
            let host = &host;
            scope.spawn(move || host.ok(grow(70, size)));
        }
    });
    assert_eq!(length(), 9);
    host.ok(grow(70, 3));
    assert_eq!(length(), 9);

    assert_eq!(host.refused(grow(70, u64::MAX)), RefusalKind::Invalid);
    // No file system has files of 8 EiB less one GiB.
    let most = GiB((i64::MAX as u64) >> 30);
    assert_eq!(host.refused(grow(70, most.0)), RefusalKind::NoSpace);
    let too_large = VolumeOp::CreateBlank {
        id: id(72),
        vm: Some(vm(1)),
        pool: pool(),
        size: most,
    };
    assert_eq!(host.refused(too_large), RefusalKind::NoSpace);
    assert_eq!(length(), 9);
    assert_eq!(host.refused(grow(71, 9)), RefusalKind::Missing);
    let nvram = path.with_file_name(format!("{}", id(101)));
    let before = nvram.metadata().ok().map(|nvram| nvram.len());
    for volume in [101, 201] {
        assert_eq!(host.refused(grow(volume, 9)), RefusalKind::Invalid);
    }
    assert_eq!(nvram.metadata().ok().map(|nvram| nvram.len()), before);
}

/// Such as one that somebody made into an ISO of everybody's.
#[test]
fn a_volume_that_nobody_may_write_can_have_the_size_that_it_has() {
    let host = Host::new(HostMode::User);
    host.ok(VolumeOp::CreateBlank {
        id: id(70),
        vm: None,
        pool: pool(),
        size: GiB(2),
    });
    let path = host.paths().volume(&pool(), &id(70));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
    host.ok(grow(70, 2));
    assert_eq!(path.metadata().unwrap().len(), 2 << 30);
}

/// Its VMM can write anything into it, so only the record says what it may be.
#[test]
fn a_disk_on_an_image_grows_without_anybody_looking_into_it() {
    let host = Host::new(HostMode::System);
    host.define(1);
    let volume = host.paths().volume(&pool(), &id(1));
    // Opening it would wait for ever.
    std::fs::remove_file(&volume).unwrap();
    make_fifo(&volume);
    let sized = |generation, size| {
        let mut launch = host.launch(1, generation);
        launch.resources[1].kind = LaunchResourceKind::Volume {
            volume: id(1),
            disk: DeviceSlot::disk(&Name::root_disk()),
            writable: true,
            format: VolumeFormat::Overlay {
                base: base(),
                size: GiB(size),
            },
        };
        host.apply(launch)
    };
    assert_eq!(host.refused(sized(1, 5)), RefusalKind::Invalid);
    host.ok(grow(1, 5));
    host.ok(grow(1, 3));
    host.ok(sized(1, 5));
    // A change that failed leaves the old launch file, and the disk as it is.
    host.ok(sized(2, 2));
    assert_eq!(host.refused(sized(3, 6)), RefusalKind::Invalid);
    // Whoever repeats what made it does not know that it grew.
    host.ok(overlay(1, 1));
    host.ok(sized(3, 5));
    assert_eq!(host.refused(grow(1, u64::MAX)), RefusalKind::Invalid);
}

/// The file of a volume with data of a guest, and its record.
fn with_data(host: &Host, volume: u8) -> (PathBuf, PathBuf) {
    use std::io::Write;
    let path = host.paths().volume(&pool(), &id(volume));
    let mut file = File::options().append(true).open(&path).unwrap();
    file.write_all(b"precious").unwrap();
    (path.clone(), path.with_extension("toml"))
}

#[test]
fn the_output_of_a_console_can_be_read_after_the_vm_has_ended() {
    for mode in [HostMode::User, HostMode::System] {
        let host = Host::new(mode);
        host.ok(CoreRequest::AllocateUid { vm: vm(1) });
        let read = |before| host.call(CoreRequest::ConsoleLog { vm: vm(1), before });
        assert_eq!(read(false), Ok(HostReply::Console(None)), "never started");

        host.mark_started(1, 1);
        let directory = host.paths().vm_private(&vm(1));
        let run = |n| Incarnation::new(UnixMillis(5), [n; 10]);
        for (n, text) in [(1, "panic"), (2, "login: ")] {
            let mut ring = Ring::open(&directory, run(n)).unwrap();
            ring.append(text.as_bytes()).unwrap();
        }
        let files = ["console.before", "console.ring"].map(|name| directory.join(name));
        if mode == HostMode::System {
            let refused = read(false).unwrap_err().kind;
            assert_eq!(refused, RefusalKind::Invalid, "not the file of the VM");
            let owner = accounts::vm_owner(host.paths(), &vm(1)).unwrap();
            for path in &files {
                let file = File::open(path).unwrap();
                let ownership = &host.executor.ownership;
                ownership.give(&file, owner, path).unwrap();
            }
        }
        let wrote = |n, text: &str| {
            Ok(HostReply::Console(Some(ConsoleLog {
                incarnation: run(n),
                output: text.into(),
            })))
        };
        assert_eq!(read(false), wrote(2, "login: "));
        assert_eq!(read(true), wrote(1, "panic"));

        let secret = host.root.path().join("secret");
        std::fs::write(&secret, "x".repeat(100)).unwrap();
        let replace: [&dyn Fn(&Path); 4] = [
            &|path| std::os::unix::fs::symlink(&secret, path).unwrap(),
            &|path| std::fs::create_dir(path).unwrap(),
            &|path| std::fs::write(path, "short").unwrap(),
            &make_fifo,
        ];
        for replace in replace {
            std::fs::rename(&files[1], directory.join("kept")).unwrap();
            replace(&files[1]);
            assert!(read(false).is_err());
            let removed = std::fs::remove_file(&files[1]);
            (removed.or_else(|_| std::fs::remove_dir(&files[1]))).unwrap();
            std::fs::rename(directory.join("kept"), &files[1]).unwrap();
        }
        host.ok(CoreRequest::Forget { vm: vm(1) });
        assert_eq!(read(false), Ok(HostReply::Console(None)));
    }
}

#[test]
fn a_volume_that_lost_its_record_keeps_its_data() {
    for mode in [HostMode::User, HostMode::System] {
        let host = Host::new(mode);
        host.define(1);
        host.ok(CoreRequest::AllocateUid { vm: vm(2) });
        let copy = VolumeOp::Copy {
            from: id(1),
            id: id(2),
            vm: vm(2),
            pool: pool(),
        };
        host.ok(copy.clone());
        for (volume, create) in [(1, overlay(1, 1)), (2, copy)] {
            let (path, record) = with_data(&host, volume);
            let written = std::fs::read_to_string(&record).unwrap();
            std::fs::remove_file(&record).unwrap();
            host.ok(create.clone());
            assert!(std::fs::read(&path).unwrap().ends_with(b"precious"));
            assert_eq!(std::fs::read_to_string(&record).unwrap(), written);

            std::fs::write(&record, "damaged").unwrap();
            assert_eq!(host.refused(create), RefusalKind::Invalid);
            assert!(std::fs::read(&path).unwrap().ends_with(b"precious"));
            std::fs::write(&record, written).unwrap();
        }
    }
}

#[test]
fn one_damaged_file_stops_nothing_else() {
    for mode in [HostMode::User, HostMode::System] {
        let host = Host::new(mode);
        for n in [1, 2] {
            host.define(n);
            host.ok(host.apply(host.launch(n, 1)));
            host.ok(host.unit(n, UnitVerb::Start));
            host.mark_started(n, 1);
        }
        let incarnation = host.paths().vm_record(&vm(1)).join("incarnation");
        std::fs::write(&incarnation, "?").unwrap();
        let HostReply::Units(units) = host.ok(CoreRequest::UnitStates) else {
            panic!("no units");
        };
        let of = |n| units.iter().find(|unit| unit.vm == vm(n)).unwrap();
        assert!(of(1).damage.as_ref().unwrap().contains("damaged"));
        assert_eq!((&of(2).damage, of(2).generation), (&None, Generation(1)));

        for n in [1, 2] {
            host.ok(host.unit(n, UnitVerb::Kill));
        }
        let volume = host.paths().volume(&pool(), &id(1));
        std::fs::write(volume.with_extension("toml"), "?").unwrap();
        for volume in [id(2), id(102), id(202)] {
            host.call(VolumeOp::Remove { id: volume }).unwrap();
        }
        host.ok(CoreRequest::Forget { vm: vm(2) });

        // It may need the image.
        let remove = StorageRequest::RemoveImage {
            pool: pool(),
            digest: Sha256::of(IMAGE),
        };
        assert_eq!(host.refused(remove), RefusalKind::Busy);
        for volume in [id(101), id(201)] {
            host.call(VolumeOp::Remove { id: volume }).unwrap();
        }
        if mode == HostMode::System {
            let forget = CoreRequest::Forget { vm: vm(1) };
            assert_eq!(host.refused(forget), RefusalKind::Busy);
        }
        assert!(volume.exists());
    }
}

#[test]
fn vz_variables_never_invoke_the_privileged_helper_or_linux_firmware() {
    let request = VolumeOp::CreateVzNvram {
        id: id(1),
        vm: vm(1),
        pool: pool(),
    };
    assert_eq!(request.creates(), Some(id(1)));
    for mode in [HostMode::System, HostMode::User] {
        let host = Host::new(mode);
        let refusal = host.call(request.clone()).unwrap_err();
        if mode == HostMode::User && cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            assert_eq!(refusal.kind, RefusalKind::Invalid);
            assert!(refusal.message.contains("VZ needs a bundle"));
        } else {
            assert_eq!(refusal.kind, RefusalKind::Unsupported);
            assert!(
                refusal
                    .message
                    .contains("Apple Silicon macOS user instance")
            );
        }
        assert!(!host.paths().volume(&pool(), &id(1)).exists());
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn vz_variables_are_created_once_by_the_bundled_program() {
    let mut host = Host::new(HostMode::User);
    let helper = host.root.path().join("vz");
    let bundle = host.root.path().join("vz.toml");
    std::fs::write(
        &bundle,
        format!("vz={helper:?}\nvmm-proxy={helper:?}\nkernel={helper:?}\ninitrd={helper:?}\n"),
    )
    .unwrap();
    let program = |body: &str| {
        std::fs::write(
            &helper,
            format!("#!/bin/sh\n[ \"$#:$1\" = 1:efi-template ] || exit 12\n{body}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
    };
    program("exit 7");
    host.executor = executor(
        HostMode::User,
        host.root.path(),
        Bundle::load(&bundle).unwrap(),
    );
    host.ok(CoreRequest::AllocateUid { vm: vm(1) });
    let request = VolumeOp::CreateVzNvram {
        id: id(1),
        vm: vm(1),
        pool: pool(),
    };
    let path = host.paths().volume(&pool(), &id(1));
    assert_eq!(host.refused(request.clone()), RefusalKind::Io);
    program("printf short");
    assert_eq!(host.refused(request.clone()), RefusalKind::Invalid);
    assert!(!path.exists());
    program("/bin/dd if=/dev/zero bs=131072 count=1");
    host.ok(request.clone());
    let record = crate::find_volume(host.paths(), &id(1))
        .unwrap()
        .unwrap()
        .1
        .unwrap();
    assert_eq!(record.purpose, crate::Purpose::Nvram);
    assert_eq!(record.vm, Some(vm(1)));
    assert_eq!(path.metadata().unwrap().len(), 128 << 10);
    let mut data = vec![0; 128 << 10];
    data[4096] = 1;
    std::fs::write(&path, &data).unwrap();
    program("exit 8");
    host.ok(request);
    assert_eq!(std::fs::read(path).unwrap(), data);
}

#[test]
fn a_file_that_is_no_volume_is_left_alone() {
    let host = Host::new(HostMode::System);
    host.define(1);
    host.define(2);
    let refused = |volume: u8, create: VolumeOp| {
        let path = host.paths().volume(&pool(), &id(volume));
        let content = std::fs::read(&path).unwrap();
        std::fs::remove_file(path.with_extension("toml")).unwrap();
        assert_eq!(host.refused(create), RefusalKind::Exists);
        assert_eq!(std::fs::read(&path).unwrap(), content);
    };
    let nvram = VolumeOp::CreateNvram {
        id: id(101),
        vm: vm(1),
        pool: pool(),
    };
    with_data(&host, 101);
    refused(101, nvram);
    std::fs::write(host.paths().volume(&pool(), &id(1)), b"short").unwrap();
    refused(1, overlay(1, 1));
    // It belongs to the account of another VM.
    refused(2, overlay(2, 1));
}

#[test]
fn a_copy_stays_when_its_source_is_in_use_or_gone() {
    let host = Host::new(HostMode::User);
    host.define(1);
    host.ok(host.apply(host.launch(1, 1)));
    host.ok(CoreRequest::AllocateUid { vm: vm(2) });
    let copy = VolumeOp::Copy {
        from: id(1),
        id: id(2),
        vm: vm(2),
        pool: pool(),
    };
    host.ok(copy.clone());
    host.ok(host.unit(1, UnitVerb::Start));
    host.ok(copy.clone());
    host.ok(host.unit(1, UnitVerb::Kill));
    host.call(VolumeOp::Remove { id: id(1) }).unwrap();
    host.ok(copy);
}

#[test]
fn an_interrupted_volume_is_made_again() {
    let host = Host::new(HostMode::User);
    host.define(1);
    let volume = host.paths().volume(&pool(), &id(1));
    std::fs::remove_file(volume.with_extension("toml")).unwrap();
    // A crash in the middle leaves this one, and never half a file with the final name.
    let half = volume.with_file_name(format!(".{}.new", id(1)));
    std::fs::rename(&volume, &half).unwrap();
    std::fs::write(&half, b"half").unwrap();
    host.ok(overlay(1, 1));
    assert!(std::fs::read(&volume).unwrap().starts_with(b"QFI\xfb"));
    assert!(!half.exists());

    let blank = |size| VolumeOp::CreateBlank {
        id: id(70),
        vm: None,
        pool: pool(),
        size: GiB(size),
    };
    for (size, bytes) in [(1, 1 << 30), (1, 1 << 30), (2, 2 << 30), (1, 2 << 30)] {
        assert_eq!(
            host.ok(blank(size)),
            HostReply::Volume(VolumeReply::Created { bytes })
        );
    }
    assert_eq!(host.refused(overlay(70, 1)), RefusalKind::Exists);
}

#[test]
fn copies_keep_their_holes() {
    use std::os::unix::fs::FileExt;
    let host = Host::new(HostMode::User);
    host.define(1);
    host.ok(VolumeOp::CreateBlank {
        id: id(71),
        vm: Some(vm(1)),
        pool: pool(),
        size: GiB(3),
    });
    let source = host.paths().volume(&pool(), &id(71));
    let file = std::fs::File::options().write(true).open(&source).unwrap();
    file.write_all_at(b"start", 0).unwrap();
    file.write_all_at(b"end", (3 << 30) - 3).unwrap();
    host.ok(VolumeOp::Copy {
        from: id(71),
        id: id(72),
        vm: vm(1),
        pool: pool(),
    });
    let copy = std::fs::File::open(host.paths().volume(&pool(), &id(72))).unwrap();
    let mut end = [0; 3];
    copy.read_exact_at(&mut end, (3 << 30) - 3).unwrap();
    assert_eq!(&end, b"end");
    let metadata = copy.metadata().unwrap();
    assert_eq!(metadata.len(), 3 << 30);
    assert!(metadata.blocks() * 512 < 1 << 20);
}

#[test]
fn only_plain_staged_files_become_images() {
    let host = Host::new(HostMode::System);
    let staging = host.paths().staging(&pool());
    let elsewhere = host.root.path().join("elsewhere");
    let other = b"some other image";
    std::fs::write(&elsewhere, other).unwrap();
    symlink(&elsewhere, staging.join("link")).unwrap();
    std::fs::hard_link(&elsewhere, staging.join("hard")).unwrap();
    std::fs::create_dir(staging.join("dir")).unwrap();
    make_fifo(&staging.join("fifo"));
    std::fs::write(staging.join("plain"), other).unwrap();
    let admit = |staged: &str, sha256| {
        StorageRequest::AdmitImage(AdmitImage {
            pool: pool(),
            staged: staged.parse().unwrap(),
            sha256,
            format: ImageFormat::Raw,
            virtual_size: 16,
        })
    };
    let digest = Sha256::of(other);
    for (staged, expected) in [
        ("link", RefusalKind::Io),
        ("hard", RefusalKind::Invalid),
        ("dir", RefusalKind::Invalid),
        ("fifo", RefusalKind::Invalid),
        ("absent", RefusalKind::Io),
    ] {
        assert_eq!(host.refused(admit(staged, digest)), expected, "{staged}");
    }
    assert_eq!(
        host.refused(admit("plain", Sha256::of(b"lie"))),
        RefusalKind::DigestMismatch
    );
    host.ok(admit("plain", digest));
    assert!(!staging.join("plain").exists());
    let image = host.paths().image(&pool(), &digest);
    assert_eq!(std::fs::read(&image).unwrap(), other);
    assert_eq!(
        image.metadata().unwrap().permissions().mode() & 0o777,
        0o440
    );

    host.define(1);
    let remove = |digest| StorageRequest::RemoveImage {
        pool: pool(),
        digest,
    };
    assert_eq!(host.refused(remove(base())), RefusalKind::Busy);
    host.call(remove(digest)).unwrap();
    assert_eq!(host.refused(remove(digest)), RefusalKind::Missing);
}

#[test]
fn raw_image_admission_preserves_sparse_bytes_on_a_new_inode() {
    use std::io::Read;

    const MIB: usize = 1 << 20;
    let host = Host::new(HostMode::System);
    let staging = host.paths().staging(&pool());
    let size = 4 * MIB + 512;
    let hole = tempfile::tempfile_in(&staging).unwrap();
    hole.set_len(size as u64).unwrap();
    let supports_sparse = hole.metadata().unwrap().blocks() * 512 < size as u64 / 2;
    let empty = vec![0; size];
    let mut mixed = empty.clone();
    mixed[MIB - 2..MIB + 2].copy_from_slice(b"edge");
    mixed[3 * MIB + 17..3 * MIB + 21].copy_from_slice(b"data");

    for (name, content) in [("zero", empty), ("mixed", mixed)] {
        let path = staging.join(name);
        std::fs::write(&path, &content).unwrap();
        let mut source = File::open(&path).unwrap();
        let source_meta = source.metadata().unwrap();
        let digest = Sha256::of(&content);
        let request = |sha256| {
            StorageRequest::AdmitImage(AdmitImage {
                pool: pool(),
                staged: name.parse().unwrap(),
                sha256,
                format: ImageFormat::Raw,
                virtual_size: size as u64,
            })
        };

        let wrong = Sha256::of(name.as_bytes());
        assert_eq!(host.refused(request(wrong)), RefusalKind::DigestMismatch);
        let wrong_path = host.paths().image(&pool(), &wrong);
        assert!(!wrong_path.exists());
        assert!(!crate::files::temporary(&wrong_path).unwrap().exists());
        assert!(path.exists());

        host.ok(request(digest));
        assert!(!path.exists());
        let (published, record) = crate::find_image(host.paths(), &digest).unwrap().unwrap();
        assert_eq!(record.format, ImageFormat::Raw);
        assert_eq!(record.virtual_size, size as u64);
        let output = std::fs::read(&published).unwrap();
        assert_eq!(output, content);
        assert_eq!(Sha256::of(&output), digest);
        let published_meta = published.metadata().unwrap();
        assert_eq!(published_meta.len(), size as u64);
        assert_ne!(published_meta.ino(), source_meta.ino());
        assert_eq!(published_meta.mode() & 0o777, 0o440);
        let mut unchanged = Vec::new();
        source.read_to_end(&mut unchanged).unwrap();
        assert_eq!(unchanged, content);

        let allocated = published_meta.blocks() * 512;
        if supports_sparse {
            assert!(allocated < size as u64 / 2);
        }
        eprintln!(
            "admitted {name} RAW: {size} logical bytes, {} staged and {allocated} admitted allocated bytes",
            source_meta.blocks() * 512
        );
    }
}

#[test]
fn materialization_makes_a_verified_independent_raw_disk() {
    use std::os::unix::fs::FileExt;

    let host = Host::new(HostMode::System);
    host.define(1);
    let mut content = vec![0; 1 << 20];
    content[..4].copy_from_slice(b"boot");
    content[(1 << 20) - 4..].copy_from_slice(b"data");
    let digest = Sha256::of(&content);
    std::fs::write(host.paths().staging(&pool()).join("boot"), &content).unwrap();
    host.ok(StorageRequest::AdmitImage(AdmitImage {
        pool: pool(),
        staged: "boot".parse().unwrap(),
        sha256: digest,
        format: ImageFormat::Raw,
        virtual_size: content.len() as u64,
    }));
    let make = VolumeOp::Materialize {
        id: id(80),
        vm: vm(1),
        pool: pool(),
        base: digest,
        size: GiB(2),
    };
    assert_eq!(make.creates(), Some(id(80)));
    host.ok(make.clone());
    let path = host.paths().volume(&pool(), &id(80));
    let disk = File::options().read(true).write(true).open(&path).unwrap();
    let meta = disk.metadata().unwrap();
    assert_eq!(meta.len(), 2 << 30);
    assert!(meta.blocks() * 512 < 4 << 20);
    let mut copied = vec![0; content.len()];
    disk.read_exact_at(&mut copied, 0).unwrap();
    assert_eq!(copied, content);
    let mut end = [1; 4];
    disk.read_exact_at(&mut end, (2 << 30) - 4).unwrap();
    assert_eq!(end, [0; 4]);
    disk.write_all_at(b"mine", 0).unwrap();
    assert_eq!(
        std::fs::read(host.paths().image(&pool(), &digest)).unwrap(),
        content
    );
    host.call(StorageRequest::RemoveImage {
        pool: pool(),
        digest,
    })
    .unwrap();
    host.ok(make);
    disk.read_exact_at(&mut end, 0).unwrap();
    assert_eq!(&end, b"mine");
    let (_, record) = crate::find_volume(host.paths(), &id(80)).unwrap().unwrap();
    let record = record.unwrap();
    assert_eq!(record.format, VolumeFormat::Raw);
    assert_eq!(record.vm, Some(vm(1)));
}

#[test]
fn a_bad_image_never_publishes_a_materialized_disk() {
    let host = Host::new(HostMode::User);
    host.define(1);
    let content = vec![9; 512];
    let digest = Sha256::of(&content);
    std::fs::write(host.paths().staging(&pool()).join("source"), &content).unwrap();
    host.ok(StorageRequest::AdmitImage(AdmitImage {
        pool: pool(),
        staged: "source".parse().unwrap(),
        sha256: digest,
        format: ImageFormat::Raw,
        virtual_size: 512,
    }));
    let make = |base| VolumeOp::Materialize {
        id: id(80),
        vm: vm(1),
        pool: pool(),
        base,
        size: GiB(1),
    };
    assert_eq!(host.refused(make(base())), RefusalKind::Invalid);
    assert_eq!(
        host.refused(make(Sha256::of(b"unknown"))),
        RefusalKind::Missing
    );
    let source = host.paths().image(&pool(), &digest);
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600)).unwrap();
    for broken in [vec![1; 512], vec![9; 511], vec![9; 513]] {
        std::fs::write(&source, broken).unwrap();
        assert_eq!(host.refused(make(digest)), RefusalKind::Invalid);
        assert!(crate::find_volume(host.paths(), &id(80)).unwrap().is_none());
    }
    std::fs::write(&source, content).unwrap();
    host.ok(make(digest));
}

#[test]
fn an_overlay_is_never_smaller_than_its_image() {
    let host = Host::new(HostMode::User);
    host.define(1);
    let large = Sha256::of(b"large");
    std::fs::write(host.paths().staging(&pool()).join("large"), b"large").unwrap();
    host.ok(StorageRequest::AdmitImage(AdmitImage {
        pool: pool(),
        staged: "large".parse().unwrap(),
        sha256: large,
        format: ImageFormat::Qcow2,
        virtual_size: (1 << 30) + 1,
    }));
    let overlay = |base, size| VolumeOp::CreateOverlay {
        id: id(80),
        vm: vm(1),
        pool: pool(),
        base,
        size: GiB(size),
    };
    assert_eq!(host.refused(overlay(large, 1)), RefusalKind::Invalid);
    assert!(!host.paths().volume(&pool(), &id(80)).exists());
    assert_eq!(
        host.refused(overlay(Sha256::of(b"unknown"), 2)),
        RefusalKind::Missing
    );
    host.ok(overlay(large, 2));
}

#[test]
fn pools_stay_inside_the_storage_roots() {
    let mut host = Host::new(HostMode::System);
    let srv = host.root.path().join("srv");
    let put = |name: &str, path: &Path| StorageRequest::PutPool {
        pool: PoolId(name.parse().unwrap()),
        path: Some(path.display().to_string()),
    };
    std::fs::create_dir(&srv).unwrap();
    std::fs::set_permissions(&srv, std::fs::Permissions::from_mode(0o755)).unwrap();
    symlink(host.root.path(), srv.join("out")).unwrap();
    for (path, expected) in [
        (host.root.path().join("elsewhere"), RefusalKind::Invalid),
        (srv.clone(), RefusalKind::Invalid),
        (srv.join("../elsewhere"), RefusalKind::Invalid),
        (PathBuf::from("srv/x"), RefusalKind::Invalid),
        (srv.join("out/x"), RefusalKind::Io),
    ] {
        let StorageRequest::PutPool { pool, path: text } = put("big", &path) else {
            unreachable!()
        };
        let check = StorageRequest::CheckPool { pool, path: text };
        if expected == RefusalKind::Invalid {
            assert_eq!(host.refused(check), expected, "{}", path.display());
        } else {
            host.ok(check);
        }
        assert_eq!(
            host.refused(put("big", &path)),
            expected,
            "{}",
            path.display()
        );
    }
    // Whoever can write to one of them could swap the next one for a link, also later.
    let pool = srv.join("x/y/z");
    std::fs::create_dir_all(&pool).unwrap();
    let ours = accounts::me();
    let stranger = Owner { uid: 1234, ..ours };
    // The last one has the storage root in it.
    for open in pool.ancestors().take(5) {
        let allow = |mode| {
            std::fs::set_permissions(open, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let give = |owner| {
            let open = File::open(open).unwrap();
            host.executor.ownership.give(&open, owner, &pool).unwrap();
        };
        for change in [0o777, 0o775] {
            allow(change);
            assert_eq!(host.refused(put("big", &pool)), RefusalKind::NotOwned);
        }
        allow(0o755);
        give(stranger);
        assert_eq!(host.refused(put("big", &pool)), RefusalKind::NotOwned);
        give(ours);
    }
    // The real way counts too, with every link on it.
    let [between, hidden, link, ends] =
        ["between", "hidden", "link", "ends"].map(|name| host.root.path().join(name));
    std::fs::create_dir(&between).unwrap();
    std::fs::create_dir_all(hidden.join("disk")).unwrap();
    symlink("../hidden", between.join("link")).unwrap();
    symlink(between.join("link/disk"), &link).unwrap();
    symlink("../hidden/disk/", between.join("last")).unwrap();
    symlink(between.join("last"), &ends).unwrap();
    host.executor = host
        .executor
        .with_storage_roots(vec![srv.clone(), link.clone(), ends.clone()]);
    let allow = |directory: &Path, mode| {
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    allow(&between, 0o755);
    for directory in [&hidden, &between] {
        allow(directory, 0o777);
        for root in [&link, &ends] {
            let linked = put("linked", &root.join("vms"));
            assert_eq!(host.refused(linked), RefusalKind::NotOwned);
        }
        allow(directory, 0o755);
    }
    host.ok(put("linked", &link.join("vms")));
    assert!(!pool.join("volumes").exists());

    host.ok(put("big", &srv.join("a/b")));
    assert!(srv.join("a/b/volumes").is_dir());
    assert_eq!(
        host.refused(put("big", &srv.join("c"))),
        RefusalKind::Exists
    );
    assert_eq!(
        host.refused(put("two", &srv.join("a/b/c"))),
        RefusalKind::Invalid
    );
    assert_eq!(
        host.refused(put("two", &srv.join("a"))),
        RefusalKind::Invalid
    );

    let big = PoolId("big".parse().unwrap());
    host.ok(VolumeOp::CreateBlank {
        id: id(3),
        vm: None,
        pool: big.clone(),
        size: GiB(1),
    });
    assert!(srv.join("a/b/volumes").join(id(3).to_string()).exists());
    let drop = StorageRequest::DropPool { pool: big };
    assert_eq!(host.refused(drop.clone()), RefusalKind::Busy);
    host.call(VolumeOp::Remove { id: id(3) }).unwrap();
    std::fs::write(srv.join("a/b/images/.half.new"), b"").unwrap();
    host.call(drop.clone()).unwrap();
    assert_eq!(host.refused(drop), RefusalKind::Missing);
    assert_eq!(std::fs::read_dir(srv.join("a/b")).unwrap().count(), 0);
}

/// A pool may go into a directory that exists, such as the top of a disk. What is in there already
/// is not roost's.
#[test]
fn a_pool_takes_only_directories_that_roost_made() {
    let host = Host::new(HostMode::System);
    let mode_of = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o7777;
    let set_mode = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let srv = host.root.path().join("srv");
    let backup = srv.join("backup");
    let big = PoolId("big".parse().unwrap());
    let put = StorageRequest::PutPool {
        pool: big.clone(),
        path: Some(backup.display().to_string()),
    };
    std::fs::create_dir_all(&backup).unwrap();
    set_mode(&srv, 0o755);
    set_mode(&backup, 0o750);
    for name in ["volumes", "images", "staging"] {
        let theirs = backup.join(name);
        std::fs::create_dir(&theirs).unwrap();
        set_mode(&theirs, 0o711);
        assert_eq!(host.refused(put.clone()), RefusalKind::Exists);
        assert_eq!(mode_of(&theirs), 0o711);
        assert_eq!(std::fs::read_dir(&backup).unwrap().count(), 1);
        std::fs::remove_dir(&theirs).unwrap();
    }

    std::fs::create_dir(backup.join("lost+found")).unwrap();
    host.ok(put.clone());
    assert_eq!(mode_of(&backup), 0o750);
    // As if the first attempt had not come to its end.
    std::fs::remove_dir(backup.join("staging")).unwrap();
    std::fs::remove_file(host.paths().pool(&big)).unwrap();
    host.ok(put);

    let drop = StorageRequest::DropPool { pool: big };
    let hidden = backup.join("images/.snapshots");
    std::fs::create_dir(&hidden).unwrap();
    assert_eq!(host.refused(drop.clone()), RefusalKind::Busy);
    std::fs::remove_dir(&hidden).unwrap();
    host.call(drop).unwrap();
    let left = std::fs::read_dir(&backup)
        .unwrap()
        .map(|entry| entry.unwrap().file_name());
    assert_eq!(left.collect::<Vec<_>>(), ["lost+found"]);
}

/// A VM must not count as deleted while its data is only out of reach.
#[test]
fn a_pool_whose_disk_is_not_mounted_is_not_empty() {
    let mut host = Host::new(HostMode::System);
    host.executor.ownership.vm_uids = 900_000..=900_002;
    let srv = host.root.path().join("srv");
    std::fs::create_dir(&srv).unwrap();
    std::fs::set_permissions(&srv, std::fs::Permissions::from_mode(0o755)).unwrap();
    let big = PoolId("big".parse().unwrap());
    let put = StorageRequest::PutPool {
        pool: big.clone(),
        path: Some(srv.join("disk/vms").display().to_string()),
    };
    host.ok(put.clone());
    let drop = StorageRequest::DropPool { pool: big.clone() };
    host.ok(CoreRequest::AllocateUid { vm: vm(1) });
    let blank = |n, pool| VolumeOp::CreateBlank {
        id: id(n),
        vm: Some(vm(1)),
        pool,
        size: GiB(1),
    };
    host.ok(blank(1, big.clone()));

    let (disk, elsewhere) = (srv.join("disk"), srv.join("elsewhere"));
    std::fs::rename(&disk, &elsewhere).unwrap();
    for request in [
        VolumeOp::Remove { id: id(1) }.into(),
        blank(2, big.clone()).into(),
        HostRequest::Storage(StorageRequest::RemoveImage {
            pool: pool(),
            digest: base(),
        }),
        put.clone().into(),
        drop.clone().into(),
    ] {
        assert_eq!(host.refused(request), RefusalKind::Io);
    }
    // Where it is mounted there can be a directory all the same.
    std::fs::create_dir_all(disk.join("vms/volumes")).unwrap();
    assert_eq!(host.refused(blank(2, big.clone())), RefusalKind::Io);
    assert_eq!(host.refused(put), RefusalKind::Io);
    std::fs::remove_dir_all(&disk).unwrap();
    // The other pools can be used, and other VMs can go.
    host.ok(CoreRequest::AllocateUid { vm: vm(2) });
    host.ok(CoreRequest::Forget { vm: vm(2) });
    host.ok(blank(3, pool()));
    host.call(VolumeOp::Remove { id: id(3) }).unwrap();

    // Nobody can say whose accounts the volumes on the disk have.
    host.ok(CoreRequest::AllocateUid { vm: vm(3) });
    let allocate = CoreRequest::AllocateUid { vm: vm(4) };
    assert_eq!(host.refused(allocate.clone()), RefusalKind::Io);
    std::fs::rename(&elsewhere, &disk).unwrap();
    assert_eq!(host.ok(allocate), HostReply::Uid(900_001));
}

/// A disk may also answer with errors, and so may the server of a network file system.
#[test]
fn a_broken_disk_keeps_no_other_pool_from_being_used() {
    // All of it, or only some of its blocks.
    for part in ["", "volumes"] {
        without_a_part_of_two_disks(part);
    }
}

fn without_a_part_of_two_disks(part: &str) {
    let mut host = Host::new(HostMode::System);
    host.executor.ownership.vm_uids = 900_000..=900_003;
    let srv = host.root.path().join("srv");
    std::fs::create_dir(&srv).unwrap();
    std::fs::set_permissions(&srv, std::fs::Permissions::from_mode(0o755)).unwrap();
    // One is searched before the pool "default", and one after it.
    let broken = ["attic", "shed"].map(|name| PoolId(name.parse().unwrap()));
    for pool in &broken {
        host.ok(StorageRequest::PutPool {
            pool: pool.clone(),
            path: Some(srv.join(pool.0.as_str()).display().to_string()),
        });
    }
    host.define(1);
    let blank = |n, owner, pool: &PoolId| VolumeOp::CreateBlank {
        id: id(n),
        vm: Some(vm(owner)),
        pool: pool.clone(),
        size: GiB(1),
    };
    host.ok(blank(40, 1, &broken[0]));

    for pool in &broken {
        let place = srv.join(pool.0.as_str()).join(part);
        let place = place.components().as_path();
        std::fs::remove_dir_all(place).unwrap();
        // Every access fails, as it does with an I/O error.
        symlink(place, place).unwrap();
    }
    host.ok(host.apply(host.launch(1, 1)));
    host.ok(host.unit(1, UnitVerb::Start));
    // What the launcher does at each start.
    assert!(crate::find_volume(host.paths(), &id(1)).unwrap().is_some());
    assert!(crate::find_image(host.paths(), &base()).unwrap().is_some());
    host.ok(CoreRequest::AllocateUid { vm: vm(2) });
    host.ok(blank(41, 2, &pool()));
    host.call(VolumeOp::Remove { id: id(41) }).unwrap();
    host.ok(CoreRequest::Forget { vm: vm(2) });

    // What may be on it is not gone.
    let remove = HostRequest::from(VolumeOp::Remove { id: id(40) });
    assert_eq!(host.refused(remove.clone()), RefusalKind::Io);
    let image = StorageRequest::RemoveImage {
        pool: pool(),
        digest: base(),
    };
    assert_eq!(host.refused(image), RefusalKind::Io);
    for n in 3..5 {
        host.ok(CoreRequest::AllocateUid { vm: vm(n) });
    }
    let used_before = CoreRequest::AllocateUid { vm: vm(5) };
    assert_eq!(host.refused(used_before), RefusalKind::Io);
}

/// It cannot be given another path, so an administrator mounts a disk in its place.
#[test]
fn the_default_pool_does_not_begin_anew_without_its_disk() {
    let host = Host::new(HostMode::System);
    host.define(1);
    let place = host.paths().pool(&pool());
    let disk = host.root.path().join("disk");
    std::fs::rename(&place, &disk).unwrap();
    std::fs::create_dir(&place).unwrap();
    let put = StorageRequest::PutPool {
        pool: pool(),
        path: None,
    };
    let requests: [HostRequest; 2] = [put.clone().into(), VolumeOp::Remove { id: id(1) }.into()];
    for request in requests {
        let refusal = host.call(request).unwrap_err();
        assert_eq!(refusal.kind, RefusalKind::Io);
        let id = host.paths().pool_id(&pool()).display().to_string();
        assert!(refusal.message.contains(&id), "{}", refusal.message);
    }
    assert_eq!(std::fs::read_dir(&place).unwrap().count(), 0);

    std::fs::remove_dir(&place).unwrap();
    std::fs::rename(&disk, &place).unwrap();
    host.ok(put.clone());
    host.call(VolumeOp::Remove { id: id(1) }).unwrap();

    // What the message says for a disk that is lost.
    std::fs::rename(&place, &disk).unwrap();
    std::fs::create_dir(&place).unwrap();
    std::fs::remove_file(host.paths().pool_id(&pool())).unwrap();
    host.ok(put);
    assert_eq!(
        host.refused(VolumeOp::Remove { id: id(101) }),
        RefusalKind::Missing
    );
}

#[test]
fn a_directory_is_only_one_pool() {
    let mut host = Host::new(HostMode::System);
    let (srv, other) = (host.root.path().join("srv"), host.root.path().join("mnt"));
    std::fs::create_dir(&srv).unwrap();
    std::fs::set_permissions(&srv, std::fs::Permissions::from_mode(0o755)).unwrap();
    symlink(&srv, &other).unwrap();
    host.executor = host
        .executor
        .with_storage_roots(vec![srv.clone(), other.clone()]);
    let put = |name: &str, path: PathBuf| StorageRequest::PutPool {
        pool: PoolId(name.parse().unwrap()),
        path: Some(path.display().to_string()),
    };
    host.ok(put("one", srv.join("vms")));
    let two = put("two", other.join("vms"));
    assert_eq!(host.refused(two.clone()), RefusalKind::Invalid);
    let inside = put("two", other.join("vms/inside"));
    assert_eq!(host.refused(inside), RefusalKind::Invalid);
    // The same through a mount, which has no other path that roost could compare.
    let id = |name: &str| host.paths().pool_id(&PoolId(name.parse().unwrap()));
    let marker = srv.join("again/.roost-pool");
    std::fs::create_dir(srv.join("again")).unwrap();
    std::fs::set_permissions(srv.join("again"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::copy(id("one"), marker).unwrap();
    let again = put("two", srv.join("again"));
    assert_eq!(host.refused(again), RefusalKind::Exists);

    let pool = PoolId("one".parse().unwrap());
    host.call(StorageRequest::DropPool { pool }).unwrap();
    host.ok(two);
}

/// Whatever is removed with a VM or by a reboot would take the pool with it.
#[test]
fn a_pool_is_not_among_what_roost_has_itself() {
    let mut host = Host::new(HostMode::System);
    host.define(1);
    let (state, runtime) = (host.paths().state(), host.paths().runtime());
    let inside = [
        state.to_owned(),
        host.paths().vm_state(&vm(1)),
        runtime.join("pool"),
    ];
    let roots = [state, runtime].map(|path| path.parent().unwrap().to_owned());
    for root in &roots {
        std::fs::create_dir_all(root).unwrap();
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    host.executor = host.executor.with_storage_roots(roots.into());
    for path in inside {
        let put = StorageRequest::PutPool {
            pool: PoolId("inside".parse().unwrap()),
            path: Some(path.display().to_string()),
        };
        let refusal = host.call(put).unwrap_err();
        assert_eq!(refusal.kind, RefusalKind::Invalid, "{}", refusal.message);
        assert!(refusal.message.contains("overlaps"), "{}", refusal.message);
    }
}

#[test]
fn every_vm_gets_an_account_of_its_own() {
    let host = Host::new(HostMode::System);
    let uid = |n| match host.ok(CoreRequest::AllocateUid { vm: vm(n) }) {
        HostReply::Uid(uid) => uid,
        other => panic!("{other:?}"),
    };
    assert_eq!([uid(1), uid(2), uid(1)], [900_000, 900_001, 900_000]);
    host.ok(CoreRequest::Forget { vm: vm(2) });
    assert_eq!(uid(3), 900_002);
    let subuid = &host.paths().subordinate_ids()[0];
    std::fs::create_dir_all(subuid.parent().unwrap()).unwrap();
    std::fs::write(
        subuid,
        "damaged\nana:886432:13578\nroot:1000000:1000000000\n",
    )
    .unwrap();
    assert_eq!(uid(4), 900_010);
    let [passwd, group] = host.paths().users_and_groups();
    std::fs::write(
        passwd,
        "root:x:0:0::/:/bin/sh\nana:x:900011:100::/:/bin/sh\n",
    )
    .unwrap();
    std::fs::write(group, "root:x:0:\nana:x:900012:\n").unwrap();
    assert_eq!(uid(5), 900_013);

    let user = Host::new(HostMode::User);
    let own = rustix::process::geteuid().as_raw();
    assert_eq!(
        user.ok(CoreRequest::AllocateUid { vm: vm(1) }),
        HostReply::Uid(own)
    );
}

/// The host can get a user, or lend more ids, long after a VM was made.
#[test]
fn a_vm_does_not_start_when_somebody_else_has_its_account() {
    let host = Host::new(HostMode::System);
    host.define(1);
    host.ok(host.apply(host.launch(1, 1)));
    let [passwd, group] = host.paths().users_and_groups();
    let [subuid, subgid] = host.paths().subordinate_ids();
    std::fs::create_dir_all(passwd.parent().unwrap()).unwrap();
    for (file, text) in [
        (passwd, "ana:x:900000:100::/:/bin/sh\n"),
        (group, "ana:x:900000:\n"),
        (subuid, "ana:886432:65536\n"),
        (subgid, "ana:886432:65536\n"),
    ] {
        std::fs::write(&file, text).unwrap();
        assert_eq!(
            host.refused(host.unit(1, UnitVerb::Start)),
            RefusalKind::NotOwned,
            "{}",
            file.display()
        );
        std::fs::remove_file(file).unwrap();
    }
    host.ok(host.unit(1, UnitVerb::Start));
}

#[test]
fn an_account_is_taken_as_long_as_a_volume_carries_it() {
    let mut host = Host::new(HostMode::System);
    host.executor.ownership.vm_uids = 900_000..=900_002;
    host.define(1);
    for n in [2, 3] {
        host.ok(CoreRequest::AllocateUid { vm: vm(n) });
    }
    let allocate = CoreRequest::AllocateUid { vm: vm(4) };
    assert_eq!(host.refused(allocate.clone()), RefusalKind::NoSpace);
    host.call(CoreRequest::Forget { vm: vm(2) }).unwrap();

    // Without their records nobody knows whose volumes these are.
    let volumes = [1, 101, 201].map(|n| host.paths().volume(&pool(), &id(n)));
    for volume in &volumes {
        std::fs::remove_file(volume.with_extension("toml")).unwrap();
    }
    host.call(CoreRequest::Forget { vm: vm(1) }).unwrap();
    assert_eq!(host.ok(allocate), HostReply::Uid(900_001));
    let allocate = CoreRequest::AllocateUid { vm: vm(5) };
    assert_eq!(host.refused(allocate.clone()), RefusalKind::NoSpace);
    for volume in &volumes {
        std::fs::remove_file(volume).unwrap();
    }
    assert_eq!(host.ok(allocate), HostReply::Uid(900_000));
}

/// The two halves of roost-privd do not wait for each other here.
#[test]
fn volumes_may_go_while_an_account_is_chosen() {
    let host = Host::new(HostMode::System);
    let blank = VolumeOp::CreateBlank {
        id: id(9),
        vm: None,
        pool: pool(),
        size: GiB(1),
    };
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..200 {
                host.call(blank.clone()).unwrap();
                host.call(VolumeOp::Remove { id: id(9) }).unwrap();
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        while !done.load(std::sync::atomic::Ordering::Relaxed) {
            host.call(CoreRequest::AllocateUid { vm: vm(1) }).unwrap();
            host.call(CoreRequest::Forget { vm: vm(1) }).unwrap();
        }
    });
}

#[test]
fn roostd_must_get_to_what_it_stages() {
    let root = Owner { uid: 0, gid: 0 };
    let daemon = Owner { uid: 9, gid: 9 };
    let shared = Owner { uid: 0, gid: 9 };
    for (owner, mode, expected) in [
        (root, 0o755, true),
        (root, 0o750, false),
        (shared, 0o750, true),
        (shared, 0o700, false),
        (daemon, 0o700, true),
    ] {
        let may = accounts::may_enter(daemon, owner, mode);
        assert_eq!(may, expected, "{owner:?} {mode:o}");
    }
}

#[test]
fn a_running_vm_keeps_its_runtime_through_an_upgrade() {
    let host = Host::new(HostMode::System);
    host.define(1);
    host.ok(host.apply(host.launch(1, 1)));
    let old = host.executor.bundle().id();
    host.ok(host.unit(1, UnitVerb::Start));
    host.mark_started(1, 1);

    let bundle = host.root.path().join("bundle/bundle.toml");
    let text = std::fs::read_to_string(&bundle).unwrap();
    std::fs::write(&bundle, format!("{text}# rebuilt\n")).unwrap();
    let upgraded = Host {
        executor: executor(
            HostMode::System,
            host.root.path(),
            Bundle::load(&bundle).unwrap(),
        ),
        root: host.root,
    };
    let new = upgraded.executor.bundle().id();
    let keep = {
        let mut launch = upgraded.launch(1, 2);
        launch.runtime = old;
        launch
    };
    upgraded.ok(upgraded.apply(keep.clone()));
    assert_eq!(runtime(upgraded.paths(), &keep).unwrap().id(), old);

    let next = upgraded.launch(1, 3);
    upgraded.ok(upgraded.apply(next));
    let pinned = |host: &Host, id| host.paths().runtime_file(id).exists();
    assert!(pinned(&upgraded, &old), "generation 1 still runs");
    assert!(pinned(&upgraded, &new));
    assert!(upgraded.paths().generation(&vm(1), Generation(1)).exists());

    upgraded.mark_started(1, 3);
    let next = upgraded.launch(1, 4);
    upgraded.ok(upgraded.apply(next));
    assert!(!pinned(&upgraded, &old));
    assert!(pinned(&upgraded, &new));
}

/// The account of a VM is free again once the VM is forgotten, so a copy that ends later must not
/// be given to it.
#[test]
fn a_slow_copy_is_not_given_to_the_next_owner_of_an_account() {
    let host = Host::new(HostMode::System);
    host.define(1);
    host.define(2);
    let path = host.paths().volume(&pool(), &id(90));
    let blank = |vm| VolumeOp::CreateBlank {
        id: id(90),
        vm: Some(vm),
        pool: pool(),
        size: GiB(1),
    };
    let lock = accounts::lock_vm(host.paths(), &vm(1)).unwrap();
    std::thread::scope(|scope| {
        let creating = scope.spawn(|| host.call(blank(vm(1))));
        let hidden = path.with_file_name(format!(".{}.new", id(90)));
        while !hidden.exists() {
            std::thread::yield_now();
        }
        std::fs::write(host.paths().uid_file(&vm(1)), "900077\n").unwrap();
        drop(lock);
        let refusal = creating.join().unwrap().unwrap_err();
        assert_eq!(refusal.kind, RefusalKind::Missing);
        assert!(!hidden.exists() && !path.exists());
    });
}

#[test]
fn a_volume_is_not_given_to_a_vm_that_was_just_forgotten() {
    let host = Host::new(HostMode::System);
    host.define(1);
    host.ok(VolumeOp::CreateBlank {
        id: id(91),
        vm: None,
        pool: pool(),
        size: GiB(1),
    });
    let attach = VolumeOp::Attach {
        id: id(91),
        vm: vm(1),
    };
    let result = host.call_while_locked(1, attach, || {
        std::fs::remove_dir_all(host.paths().vm_state(&vm(1))).unwrap();
    });
    assert_eq!(result.unwrap_err().kind, RefusalKind::Missing);
    let (_, record) = crate::find_volume(host.paths(), &id(91)).unwrap().unwrap();
    assert_eq!(record.unwrap().vm, None);
}

#[test]
fn a_move_needs_every_unit_down_and_only_its_owner_can_release_it() {
    let host = Host::new(HostMode::User);
    let vm = vm(1);
    let operation = OperationId::new(UnixMillis(1), [1; 10]);
    let other = OperationId::new(UnixMillis(2), [2; 10]);
    let block = |id| host.executor.block_move(&vm, id);
    let release = |id| host.executor.release_move(&vm, id);
    assert_eq!(block(operation).unwrap_err().kind, RefusalKind::Missing);
    host.ok(CoreRequest::AllocateUid { vm });
    for kind in UnitKind::ALL {
        let unit = kind.name(host.paths(), &vm);
        host.executor.units().start(&unit).unwrap();
        for state in [
            ActiveState::Activating,
            ActiveState::Active,
            ActiveState::Deactivating,
        ] {
            host.executor.units().set(&unit, state);
            assert_eq!(block(operation).unwrap_err().kind, RefusalKind::Busy);
            assert!(!host.paths().move_block(&vm).exists());
        }
        host.executor.units().set(&unit, ActiveState::Failed);
    }
    block(operation).unwrap();
    block(operation).unwrap();
    assert_eq!(block(other).unwrap_err().kind, RefusalKind::Busy);
    assert_eq!(host.refused(CoreRequest::Forget { vm }), RefusalKind::Busy);
    assert_eq!(release(other).unwrap_err().kind, RefusalKind::Busy);
    assert!(crate::lock_for_start(host.paths(), &vm).is_err());
    release(operation).unwrap();
    release(operation).unwrap();
    block(other).unwrap();
    assert_eq!(release(operation).unwrap_err().kind, RefusalKind::Busy);
    assert!(crate::lock_for_start(host.paths(), &vm).is_err());
    release(other).unwrap();
    host.ok(CoreRequest::Forget { vm });
}

#[test]
fn a_move_survives_a_reboot_and_replaying_the_launch_file() {
    let host = Host::new(HostMode::System);
    let apply = |n| CoreRequest::Apply {
        launch: host.launch(n, 1),
        autostart: Some(Autostart { order: n.into() }),
    };
    for n in [1, 2] {
        host.define(n);
        host.ok(apply(n));
    }
    let operation = OperationId::new(UnixMillis(1), [1; 10]);
    host.executor.block_move(&vm(1), operation).unwrap();
    host.ok(apply(1));
    host.ok(CoreRequest::SetAutostart {
        vm: vm(1),
        autostart: Some(Autostart { order: 0 }),
    });
    let rebooted = executor(
        HostMode::System,
        host.root.path(),
        host.executor.bundle().clone(),
    );
    let mut boot = Vec::new();
    rebooted
        .autostart(|id, result| {
            result.unwrap();
            boot.push(*id);
        })
        .unwrap();
    assert_eq!(boot, [vm(2)]);
    let start = || rebooted.handle(host.unit(1, UnitVerb::Start).into());
    assert_eq!(start().unwrap_err().kind, RefusalKind::Busy);
    assert!(rebooted.is_down(&vm(1)).unwrap());
    rebooted.release_move(&vm(1), operation).unwrap();
    start().unwrap();
    assert!(!rebooted.is_down(&vm(1)).unwrap());
}

#[test]
fn a_return_cannot_boot_the_departed_copy() {
    let host = Host::new(HostMode::System);
    host.define(1);
    host.ok(CoreRequest::Apply {
        launch: host.launch(1, 1),
        autostart: Some(Autostart { order: 1 }),
    });
    let vm = vm(1);
    let operation = OperationId::new(UnixMillis(1), [1; 10]);
    let retire = |operation| CoreRequest::RetireMove { vm, operation };
    assert_eq!(host.refused(retire(operation)), RefusalKind::Busy);
    host.ok(CoreRequest::BlockMove { vm, operation });
    let other = OperationId::new(UnixMillis(2), [2; 10]);
    assert_eq!(host.refused(retire(other)), RefusalKind::Busy);
    assert!(host.paths().current(&vm).exists());
    host.ok(retire(operation));
    host.ok(retire(operation));
    assert!(!host.paths().autostart_file(&vm).exists());
    assert!(host.paths().current(&vm).symlink_metadata().is_err());
    assert!(crate::lock_for_start(host.paths(), &vm).is_err());
    host.ok(CoreRequest::ReleaseMove { vm, operation });
    assert!(host.paths().current(&vm).symlink_metadata().is_err());
}

#[test]
fn a_waiting_start_checks_the_move_after_taking_the_lock() {
    let host = Host::new(HostMode::System);
    host.define(1);
    host.ok(host.apply(host.launch(1, 1)));
    host.ok(host.unit(
        1,
        UnitVerb::Stop {
            graceful: Millis(1),
        },
    ));
    let operation = OperationId::new(UnixMillis(1), [1; 10]);
    let result = host.call_while_locked(1, host.unit(1, UnitVerb::Start), || {
        let path = host.paths().move_block(&vm(1));
        std::fs::write(path, format!("{operation}\n")).unwrap();
    });
    assert_eq!(result.unwrap_err().kind, RefusalKind::Busy);
    assert!(host.paths().stopped_file(&vm(1)).exists());
    assert!(host.executor.is_down(&vm(1)).unwrap());
}

#[test]
fn a_damaged_move_block_keeps_the_vm_down() {
    let host = Host::new(HostMode::User);
    let vm = vm(1);
    host.ok(CoreRequest::AllocateUid { vm });
    let operation = OperationId::new(UnixMillis(1), [1; 10]);
    let blocked = || {
        assert!(crate::lock_for_start(host.paths(), &vm).is_err());
        assert!(host.executor.block_move(&vm, operation).is_err());
        assert!(host.executor.release_move(&vm, operation).is_err());
        assert_eq!(
            host.refused(CoreRequest::Forget { vm }),
            RefusalKind::Invalid
        );
    };
    let path = host.paths().move_block(&vm);
    std::fs::write(&path, b"damaged").unwrap();
    blocked();
    std::fs::remove_file(&path).unwrap();
    symlink("missing", &path).unwrap();
    blocked();
}

#[test]
fn autostart_needs_units_that_survive_a_reboot() {
    let autostart = |host: &Host, n, order| CoreRequest::Apply {
        launch: host.launch(n, 1),
        autostart: Some(Autostart { order }),
    };
    let user = Host::new(HostMode::User);
    user.define(1);
    assert_eq!(
        user.refused(autostart(&user, 1, 0)),
        RefusalKind::Unsupported
    );

    let host = Host::new(HostMode::System);
    for (n, order) in [(1, 20), (2, 10), (3, 20), (4, 0), (5, 0), (6, 0)] {
        host.define(n);
        host.ok(autostart(&host, n, order));
    }
    let boot = || {
        let mut started = Vec::new();
        let report = |vm: &VmId, result: Result<_, _>| started.push((*vm, result.is_ok()));
        host.executor.autostart(report).unwrap();
        started
    };
    let stop = host.unit(
        2,
        UnitVerb::Stop {
            graceful: Millis(1),
        },
    );
    host.ok(stop);
    assert!(boot().iter().all(|(id, _)| *id != vm(2)));
    host.ok(host.unit(2, UnitVerb::Start));

    let set = |n, order: Option<u16>| CoreRequest::SetAutostart {
        vm: vm(n),
        autostart: order.map(|order| Autostart { order }),
    };
    host.ok(set(1, None));
    assert!(boot().iter().all(|(id, _)| *id != vm(1)));
    host.ok(set(1, Some(20)));
    assert!(boot().iter().any(|(id, _)| *id == vm(1)));
    assert_eq!(host.refused(set(9, None)), RefusalKind::Missing);
    assert_eq!(user.refused(set(1, Some(0))), RefusalKind::Unsupported);
    user.ok(set(1, None));

    let limits = host.paths().units().join(format!(
        "{}.d/roost.conf",
        UnitKind::Vmm.name(host.paths(), &vm(1))
    ));
    let before = std::fs::read_to_string(&limits).unwrap();
    std::fs::remove_dir_all(host.paths().units()).unwrap();
    std::fs::write(host.paths().current(&vm(3)).join("launch.bin"), b"damaged").unwrap();
    std::fs::write(host.paths().autostart_file(&vm(4)), b"soon").unwrap();
    std::fs::remove_file(host.paths().autostart_file(&vm(5))).unwrap();
    std::fs::create_dir(host.paths().autostart_file(&vm(5))).unwrap();
    // A file is where the directory for its limits should be.
    std::fs::create_dir_all(host.paths().units()).unwrap();
    let unit = UnitKind::Vmm.name(host.paths(), &vm(6));
    std::fs::write(host.paths().units().join(format!("{unit}.d")), b"").unwrap();
    let calls = host.executor.units().calls().len();
    let mut started = boot();
    started[..2].sort_unstable();
    let expected = [
        (4, false),
        (5, false),
        (6, false),
        (2, true),
        (1, true),
        (3, false),
    ];
    assert_eq!(started, expected.map(|(n, up)| (vm(n), up)));
    let start = |n| format!("start {}", UnitKind::Vmm.name(host.paths(), &vm(n)));
    assert_eq!(
        host.executor.units().calls()[calls..],
        ["reload".to_owned(), start(2), start(1)]
    );
    assert_eq!(std::fs::read_to_string(&limits).unwrap(), before);
    insta::assert_snapshot!(before);
}

#[test]
fn units_are_reloaded_only_when_a_limit_changes() {
    let host = Host::new(HostMode::User);
    host.define(1);
    host.ok(host.apply(host.launch(1, 1)));
    host.ok(host.unit(1, UnitVerb::Start));
    host.ok(host.apply(host.launch(1, 2)));
    let mut bigger = host.launch(1, 3);
    bigger.limits.memory_max = MiB(4096);
    host.ok(host.apply(bigger));
    let unit = UnitKind::Vmm.name(host.paths(), &vm(1));
    let start = format!("start {unit}");
    assert_eq!(
        host.executor.units().calls(),
        ["reload", &start, &start, "reload"]
    );
}

#[test]
fn disks_are_read_only_while_nothing_else_uses_them() {
    let host = Host::new(HostMode::User);
    host.define(1);
    host.ok(host.apply(host.launch(1, 1)));
    let archive = |kind, volumes: &[u8]| CoreRequest::Archive {
        vm: vm(1),
        job: ArchiveJob {
            kind,
            volumes: volumes.iter().map(|n| id(*n)).collect(),
        },
    };
    let read = archive(ArchiveKind::Read, &[1, 101]);
    let write = archive(ArchiveKind::Write, &[101]);
    host.ok(host.unit(1, UnitVerb::Start));
    assert_eq!(host.refused(read.clone()), RefusalKind::Busy);
    host.ok(host.unit(1, UnitVerb::Kill));
    // Twice, as if roostd had ended in the middle.
    host.ok(read.clone());
    assert_eq!(host.refused(write.clone()), RefusalKind::Busy);
    let start = host.unit(1, UnitVerb::Start);
    assert_eq!(host.refused(start.clone()), RefusalKind::Busy);
    let remove = VolumeOp::Remove { id: id(1) };
    assert_eq!(host.refused(remove), RefusalKind::Busy);
    // It says nothing about whether the VM runs.
    assert!(host.states().iter().all(|state| state.vmm.is_down()));
    let unit = UnitKind::Backup.name(host.paths(), &vm(1));
    host.executor.units().set(&unit, ActiveState::Inactive);

    host.define(2);
    let refused = [
        archive(ArchiveKind::Read, &[1, 2]),
        // What is not a disk, and what is not raw.
        archive(ArchiveKind::Read, &[201]),
        archive(ArchiveKind::Write, &[1]),
    ];
    for request in refused {
        assert_eq!(host.refused(request), RefusalKind::Invalid);
    }
    let missing = archive(ArchiveKind::Read, &[77]);
    assert_eq!(host.refused(missing), RefusalKind::Missing);
    host.ok(write);
    let unit = UnitKind::Restore.name(host.paths(), &vm(1));
    host.executor.units().set(&unit, ActiveState::Failed);
    host.ok(start);
}

/// A reload gives a unit its new limits at once, and the guest that runs has all of its memory.
#[test]
fn a_new_generation_takes_nothing_from_the_vm_that_runs() {
    let host = Host::new(HostMode::System);
    host.define(1);
    let launch = |generation, memory, graceful| {
        let mut launch = host.launch(1, generation);
        launch.limits.memory_max = MiB(memory);
        // With less of the CPUs it only gets slower.
        launch.limits.cpu_weight = u16::try_from(memory).unwrap();
        launch.stop.graceful = Millis(graceful);
        host.apply(launch)
    };
    let unit = UnitKind::Vmm.name(host.paths(), &vm(1));
    let is_limited = |memory: &str, stop: &str, weight: &str| {
        let has = |kind: UnitKind, line: String| {
            let unit = kind.name(host.paths(), &vm(1));
            let limits = host.paths().units().join(format!("{unit}.d/roost.conf"));
            let text = std::fs::read_to_string(limits).unwrap();
            text.lines().any(|found| found == line)
        };
        has(UnitKind::Vmm, format!("MemoryMax={memory}"))
            && has(UnitKind::Vmm, format!("TimeoutStopSec={stop}"))
            && [UnitKind::Vmm, UnitKind::Proxy, UnitKind::Net]
                .into_iter()
                .all(|kind| has(kind, format!("CPUWeight={weight}")))
    };
    host.ok(launch(1, 4096, 5_000));
    host.ok(host.unit(1, UnitVerb::Start));
    host.ok(launch(2, 512, 90_000));
    assert!(is_limited("4096M", "125", "512"));
    host.executor.units().set(&unit, ActiveState::Deactivating);
    host.ok(launch(3, 256, 5_000));
    assert!(is_limited("4096M", "125", "256"));

    host.executor.units().set(&unit, ActiveState::Inactive);
    host.ok(host.unit(1, UnitVerb::Start));
    assert!(is_limited("256M", "40", "256"));
}

#[test]
fn limits_that_systemd_did_not_read_before_a_crash_are_read_later() {
    let host = Host::new(HostMode::User);
    host.define(1);
    host.ok(host.apply(host.launch(1, 1)));
    let unit = UnitKind::Vmm.name(host.paths(), &vm(1));
    let unread = host.paths().units().join(format!("{unit}.d/unread"));
    std::fs::write(unread, b"").unwrap();
    host.ok(host.apply(host.launch(1, 1)));
    assert_eq!(host.executor.units().calls(), ["reload", "reload"]);
}

/// How long systemd waits for a stop of the VM, in seconds.
fn stop_limit(host: &Host, n: u8) -> u64 {
    let unit = UnitKind::Vmm.name(host.paths(), &vm(n));
    let file = host.paths().units().join(format!("{unit}.d/roost.conf"));
    let text = std::fs::read_to_string(file).unwrap();
    let limit = text
        .lines()
        .find_map(|line| line.strip_prefix("TimeoutStopSec="));
    limit.unwrap().parse().unwrap()
}

#[test]
fn a_stop_takes_as_long_as_somebody_asks() {
    let host = Host::new(HostMode::User);
    host.define(1);
    host.ok(host.apply(host.launch(1, 1)));
    host.mark_started(1, 1);
    let stop = |graceful| host.unit(1, UnitVerb::Stop { graceful });
    let calls = || host.executor.units().calls();
    // The VM's own limit is 90 seconds, and it has 5 more to quit.
    for (asked, limit) in [(5_000, 125), (900_000, 935), (3_600_000, 3_635)] {
        host.ok(host.unit(1, UnitVerb::Start));
        assert_eq!(stop_limit(&host, 1), 125);
        assert_eq!(read_stop_request(host.paths(), &vm(1)).unwrap(), None);
        let before = calls().len();
        host.ok(stop(Millis(asked)));
        assert_eq!(
            read_stop_request(host.paths(), &vm(1)).unwrap(),
            Some(Millis(asked))
        );
        assert_eq!(stop_limit(&host, 1), limit);
        let unit = UnitKind::Vmm.name(host.paths(), &vm(1));
        let stop = format!("stop {unit}");
        // The host is asked twice for everything here.
        let raised = ["reload", &stop, &stop];
        let expected = if limit == 125 { &raised[1..] } else { &raised };
        assert_eq!(calls()[before..], *expected, "systemd has to know first");
    }
    assert_eq!(host.refused(stop(Millis(3_600_001))), RefusalKind::Invalid);
}

/// systemd counts from the beginning of the stop, so a new limit could be over already.
#[test]
fn the_limit_of_a_stop_stays_until_it_is_over() {
    let host = Host::new(HostMode::User);
    host.define(1);
    host.ok(host.apply(host.launch(1, 1)));
    host.mark_started(1, 1);
    let unit = UnitKind::Vmm.name(host.paths(), &vm(1));
    let stop = |graceful, state| {
        let units = host.executor.units();
        units.start(&unit).unwrap();
        units.set(&unit, state);
        let stop = UnitVerb::Stop { graceful };
        host.call(host.unit(1, stop)).unwrap();
    };
    stop(Millis(3_600_000), ActiveState::Active);
    stop(Millis(600_000), ActiveState::Deactivating);
    assert_eq!(stop_limit(&host, 1), 3_635);
    assert_eq!(
        read_stop_request(host.paths(), &vm(1)).unwrap(),
        Some(Millis(600_000))
    );
}

/// A machine that goes down asks nobody how long its VMs may take.
#[test]
fn no_vm_holds_up_its_host_for_longer_than_the_host_allows() {
    let host = Host::new(HostMode::System);
    for n in 1..=6 {
        host.define(n);
        host.ok(host.apply(host.launch(n, 1)));
        host.mark_started(n, 1);
    }
    let stop = |n, graceful| host.ok(host.unit(n, UnitVerb::Stop { graceful }));
    stop(2, Millis(3_600_000));
    stop(3, Millis(20_000));
    std::fs::write(host.paths().current(&vm(4)).join("launch.bin"), b"x").unwrap();
    // Nobody can write the limit of this one.
    std::fs::create_dir_all(host.paths().vm_record(&vm(6)).join("stop/x")).unwrap();
    let limit = || {
        let mut trouble = 0;
        limit_stops(host.paths(), |_| trouble += 1).unwrap();
        let asked = [1, 2, 3, 4, 5].map(|n| {
            let asked = read_stop_request(host.paths(), &vm(n)).unwrap();
            asked.map(|asked| asked.0 / 1000)
        });
        (asked, trouble)
    };
    // What each has of its own is 90 seconds.
    assert_eq!(limit(), ([None, Some(600), Some(20), None, None], 0));
    let set = |limit| CoreRequest::SetShutdownLimit { limit };
    host.ok(set(Millis(60_000)));
    let all = [Some(60), Some(60), Some(20), Some(60), Some(60)];
    assert_eq!(limit(), (all, 1));
    host.ok(host.unit(5, UnitVerb::Start));
    assert_eq!(read_stop_request(host.paths(), &vm(5)).unwrap(), None);

    assert_eq!(host.refused(set(Millis(1_500_001))), RefusalKind::Invalid);
    let user = Host::new(HostMode::User);
    assert_eq!(user.refused(set(Millis(1))), RefusalKind::Unsupported);
}

#[test]
fn all_vms_together_use_no_more_memory_than_somebody_says() {
    let host = Host::new(HostMode::System);
    host.define(1);
    let set = |limit: Option<u64>| CoreRequest::SetMemoryLimit {
        limit: limit.map(MiB),
    };
    let units = host.executor.units();
    let told = || {
        let path = host.paths().units().join("roost-vms.slice.d/roost.conf");
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let line = text.lines().find(|line| line.starts_with("MemoryMax="));
        line.map(str::to_owned)
    };
    host.ok(set(None));
    assert_eq!((told(), units.calls()), (None, Vec::new()));
    host.ok(set(Some(4096)));
    assert_eq!(told().as_deref(), Some("MemoryMax=4096M"));
    assert!(units.calls().contains(&"reload".to_owned()));

    // A lower limit would end a VM at once.
    units.use_memory(MiB(3000));
    assert_eq!(host.refused(set(Some(2999))), RefusalKind::Busy);
    assert_eq!(told().as_deref(), Some("MemoryMax=4096M"));
    host.ok(set(Some(3000)));

    // The VMs that start with the host are there before roostd.
    std::fs::remove_dir_all(host.paths().units()).unwrap();
    host.executor.autostart(|_, _| {}).unwrap();
    assert_eq!(told().as_deref(), Some("MemoryMax=3000M"));
    // Until systemd has read that it is gone, the limit still holds.
    units.fail_reloads(true);
    host.refused(set(None));
    units.fail_reloads(false);
    let before = units.calls().len();
    host.ok(set(None));
    assert_eq!(units.calls()[before..], ["reload"]);
    assert_eq!(told(), None);
    host.executor.autostart(|_, _| {}).unwrap();
    assert_eq!(told(), None);

    units.ignore_limit();
    assert_eq!(host.refused(set(Some(4096))), RefusalKind::Unsupported);
    assert_eq!(told().as_deref(), Some("MemoryMax=4096M"));
    host.ok(set(None));

    units.lose_controller("memory");
    assert_eq!(host.refused(set(Some(4096))), RefusalKind::Unsupported);
    assert_eq!(told(), None);
    host.ok(set(None));

    let user = Host::new(HostMode::User);
    assert_eq!(user.refused(set(Some(1))), RefusalKind::Unsupported);
}

#[test]
fn the_vms_of_an_instance_have_a_limit_of_their_own() {
    let root = tempfile::tempdir().unwrap();
    let all = [None, Some("a"), Some("a-b"), Some("vms"), Some("a--b")].map(|instance| {
        let instance = instance.map(|name| name.parse().unwrap());
        let paths = Paths::new(HostMode::System, instance.as_ref(), &BTreeMap::new());
        let paths = paths.unwrap().under(root.path());
        std::fs::create_dir_all(paths.vms()).unwrap();
        paths
    });
    let set = |paths, limit| memory::set_limit(paths, limit, || Ok(())).unwrap();
    for paths in &all {
        set(paths, Some(MiB(4096)));
    }
    set(&all[1], None);
    let limited = std::fs::read_dir(all[0].units()).unwrap();
    let limited = limited.map(|slice| slice.unwrap().path());
    let limited = limited.filter(|slice| slice.join("roost.conf").exists());
    let limited = limited.map(|slice| {
        let slice = slice.file_name().unwrap().to_str().unwrap();
        slice.strip_suffix(".slice.d").unwrap().to_owned()
    });
    let mut limited: Vec<_> = limited.collect();
    limited.sort();
    assert_eq!(
        limited,
        [
            "roost-vms",
            "roost_a__b-vms",
            "roost_a_b-vms",
            "roost_vms-vms"
        ]
    );
    for (slice, other) in limited.iter().zip(limited.iter().skip(1)) {
        assert!(
            !other.starts_with(&format!("{slice}-")),
            "{other} lies in {slice}"
        );
    }
}

#[test]
fn the_last_exit_can_be_asked_for() {
    let host = Host::new(HostMode::User);
    host.define(1);
    let ask = CoreRequest::ExitRecord { vm: vm(1) };
    assert_eq!(host.ok(ask.clone()), HostReply::Exit(None));
    let start = host.mark_started(1, 1);
    let record = ExitRecord {
        incarnation: start.incarnation,
        code: None,
        signal: Some(9),
        oom: true,
        at: UnixMillis(7),
        stop: None,
    };
    write_exit(host.paths(), &vm(1), &record).unwrap();
    assert_eq!(host.ok(ask.clone()), HostReply::Exit(Some(record.clone())));

    // What nobody can read does not stay for ever.
    let file = host.paths().vm_record(&vm(1)).join("exit.bin");
    std::fs::write(&file, [0]).unwrap();
    assert_eq!(host.refused(ask.clone()), RefusalKind::Invalid);
    finish_run(host.paths(), &vm(1), &record).unwrap();
    assert_eq!(host.ok(ask), HostReply::Exit(Some(record)));
}

#[test]
fn a_failed_unit_can_be_reset_and_the_relay_has_a_unit() {
    let host = Host::new(HostMode::User);
    host.define(1);
    host.ok(host.apply(host.launch(1, 1)));
    host.ok(host.unit(1, UnitVerb::Start));
    let unit = UnitKind::Vmm.name(host.paths(), &vm(1));
    host.executor.units().set(&unit, ActiveState::Failed);
    assert_eq!(host.states()[0].vmm, ActiveState::Failed);
    host.ok(host.unit(1, UnitVerb::ResetFailed));
    assert_eq!(host.states(), []);
    host.ok(CoreRequest::Relay { run: true });
    host.ok(CoreRequest::Relay { run: false });
    let calls = host.executor.units().calls();
    assert_eq!(calls.last().unwrap(), "stop roost-default-relay.service");
}

#[test]
fn hello_and_facts_describe_the_host() {
    let host = Host::new(HostMode::System);
    assert!(matches!(
        host.ok(CoreRequest::Hello { proto: PROTO }),
        HostReply::Hello {
            mode: HostMode::System,
            ..
        }
    ));
    assert_eq!(
        host.refused(StorageRequest::Hello { proto: 99 }),
        RefusalKind::Unsupported
    );
    let HostReply::Facts(facts) = host.ok(CoreRequest::Facts) else {
        panic!("no facts");
    };
    assert!(facts.memory > MiB(0) && facts.cpu_threads > 0);
    assert!(facts.programs.contains_key(&BundleProgram::Qemu));
}

#[test]
fn unit_files_are_as_reviewed() {
    let directory = tempfile::tempdir().unwrap();
    let bundle = Bundle::placeholder(&directory.path().canonicalize().unwrap()).unwrap();
    let real = bundle.source().parent().unwrap().display().to_string();
    let programs = Programs::new("/opt/roost/bin".into());
    for mode in [HostMode::User, HostMode::System] {
        let units = render_units(&paths(mode, Path::new("/")), &bundle, &programs).unwrap();
        for (name, text) in &units {
            if name.contains('@') {
                assert!(text.contains("ExecStart=/opt/roost/bin/roost-launch --role"));
            }
        }
        let all: String = units
            .into_iter()
            .map(|(name, text)| format!("### {name}\n{text}\n"))
            .collect();
        let all = match mode {
            HostMode::User => all,
            HostMode::System => {
                let tmpfiles = render_tmpfiles(&paths(mode, Path::new("/"))).unwrap();
                format!("{all}### tmpfiles.d/roost.conf\n{tmpfiles}")
            }
        };
        let name = format!("units_{mode:?}").to_lowercase();
        insta::assert_snapshot!(name, all.replace(&real, "/nix/store/bundle"));
    }
}

#[test]
fn storage_roots_come_from_the_configuration_of_the_node() {
    let root = tempfile::tempdir().unwrap();
    let paths = paths(HostMode::System, root.path());
    assert_eq!(storage_roots(&paths).unwrap(), Vec::<PathBuf>::new());

    let write = |text: &str| {
        let file = paths.node_config();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    };
    write("name = \"home\"\nstorageRoots = [\"/srv/roost\"]\n[listen]\niroh = \"0.0.0.0:1\"\n");
    assert_eq!(storage_roots(&paths).unwrap(), [Path::new("/srv/roost")]);
    for text in [
        "storageRoots = [\"srv\"]",
        "storageRoots = [\"/srv/../etc\"]",
        "secret",
    ] {
        write(text);
        let error = storage_roots(&paths).unwrap_err().to_string();
        assert!(!error.contains("secret"), "{error}");
    }
}
