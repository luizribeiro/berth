#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used)]

use std::{
    collections::BTreeMap,
    fs::{self, File},
    os::unix::fs::{PermissionsExt, symlink},
    process::Command,
};

use berth_backend_qemu::{QemuFacts, QemuHvfLower, QemuMachine};
use berth_backend_vz::VzLower;
use berth_hostfx::{
    Bundle, Executor, Launchd, MemoryUnits, Paths, current_launch, hold_down, lock_for_start,
    prepare_user, read_exit, read_start,
};
use berth_lower::{Lower, LowerInput, RenderedLaunch, props};
use berth_privd_proto::{
    CoreRequest, HostMode, PoolId, RefusalKind, StorageRequest, UnitVerb, VolumeOp,
};
use berth_types::{Arch, GiB, ImageFormat, Name, OperationId, UnixMillis, VmId};

struct Guest {
    _root: tempfile::TempDir,
    paths: Paths,
    bundle: Bundle,
    vm: VmId,
}

impl Guest {
    fn new() -> Self {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let home = root.path();
        let env = BTreeMap::from([
            (
                "XDG_RUNTIME_DIR".into(),
                home.join("r").display().to_string(),
            ),
            (
                "XDG_STATE_HOME".into(),
                home.join("s").display().to_string(),
            ),
        ]);
        let paths = Paths::new(HostMode::User, None, &env).unwrap();
        prepare_user(&paths).unwrap();
        let file = home.join("bundle.toml");
        let flash = home.join("flash");
        File::create(&flash).unwrap().set_len(64 << 20).unwrap();
        fs::write(&file, format!(
            "vz='/usr/bin/false'\nvmm-proxy='/usr/bin/false'\nqemu='/usr/bin/false'\novmf-code={flash:?}\novmf-vars={flash:?}\n"
        )).unwrap();
        let bundle = Bundle::load(&file).unwrap();
        let vm = props::example(Arch::Aarch64).vm;
        let guest = Self {
            _root: root,
            paths,
            bundle,
            vm,
        };
        guest
            .host()
            .handle(CoreRequest::AllocateUid { vm }.into())
            .unwrap();
        guest
    }

    fn host(&self) -> Executor<MemoryUnits> {
        Executor::new(
            self.paths.clone(),
            self.bundle.clone(),
            MemoryUnits::default(),
        )
    }

    fn launch(&self, runner: &str) -> RenderedLaunch {
        let host = self.host();
        let vm = self.vm;
        let pool = PoolId(Name::default_storage());
        host.handle(
            StorageRequest::PutPool {
                pool: pool.clone(),
                path: None,
            }
            .into(),
        )
        .unwrap();
        let mut spec = props::example(Arch::Aarch64);
        spec.seed = None;
        spec.nics.clear();
        spec.has.clear();
        spec.disks.truncate(1);
        let disk = &mut spec.disks[0];
        disk.base = None;
        disk.format = ImageFormat::Raw;
        disk.size = GiB(1);
        host.handle(
            VolumeOp::CreateBlank {
                id: disk.volume,
                vm: Some(vm),
                pool: pool.clone(),
                size: disk.size,
            }
            .into(),
        )
        .unwrap();
        let mut context = props::context(&spec);
        context.runtime = self.bundle.id();
        match runner {
            "vz" => {
                spec.firmware = serde_json::from_str(r#""linux""#).unwrap();
                let facts = VzLower::interpret(
                    &props::host(Arch::Aarch64),
                    br#"{"minMemoryMiB":4,"maxVcpus":8,"maxMemoryMiB":8192,"minVcpus":1}"#,
                )
                .unwrap();
                VzLower::lower(&LowerInput {
                    spec: &spec,
                    facts: &facts,
                })
                .unwrap()
                .render(&context)
                .unwrap()
            }
            "hvf" => {
                host.handle(
                    VolumeOp::CreateNvram {
                        id: spec.nvram,
                        vm,
                        pool,
                    }
                    .into(),
                )
                .unwrap();
                let facts = props::facts::<QemuHvfLower>(
                    Arch::Aarch64,
                    QemuFacts {
                        machines: vec![QemuMachine {
                            name: "virt-11.1".parse().unwrap(),
                            deprecated: false,
                        }],
                        kvm_present: false,
                        hvf: true,
                        hvf_el2: false,
                        cpu_models: None,
                        nested_cpu_models: Default::default(),
                    },
                );
                QemuHvfLower::lower(&LowerInput {
                    spec: &spec,
                    facts: &facts,
                })
                .unwrap()
                .render(&context)
                .unwrap()
            }
            _ => unreachable!(),
        }
    }

    fn denied(&self, runner: &str, reason: &str) {
        let out = Command::new(env!("CARGO_BIN_EXE_berth-vmm-proxy"))
            .env_clear()
            .envs(self.paths.environment().iter().cloned())
            .arg(runner)
            .arg(self.vm.to_string())
            .output()
            .unwrap();
        let message = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && message.contains(reason),
            "{runner}: {message}"
        );
        assert!(read_start(&self.paths, &self.vm).unwrap().is_none());
        assert!(read_exit(&self.paths, &self.vm).unwrap().is_none());
        assert!(!self.paths.control_socket(&self.vm).exists());
    }
}

#[test]
fn a_replaced_gate_cannot_bypass_move_or_archive_exclusion() {
    let guest = Guest::new();
    let state = guest.paths.vm_state(&guest.vm);
    let other = guest._root.path().join("other");
    for gate in [state.join("lock"), guest.paths.archive_file(&guest.vm)] {
        if !gate.exists() {
            File::create(&gate).unwrap();
        }
        fs::hard_link(&gate, &other).unwrap();
        for runner in ["vz", "hvf", "hvf-exec"] {
            guest.denied(runner, "single-link");
        }
        fs::remove_file(&gate).unwrap();
        symlink(&other, &gate).unwrap();
        for runner in ["vz", "hvf", "hvf-exec"] {
            guest.denied(runner, "opening");
        }
        fs::remove_file(&gate).unwrap();
        fs::rename(&other, &gate).unwrap();
    }
}

#[test]
fn runners_reject_replaced_state_and_linked_or_busy_identifiers_before_start() {
    for runner in ["vz", "hvf"] {
        let guest = Guest::new();
        let vm = guest.vm;
        let launch = guest.launch(runner);
        guest
            .host()
            .handle(
                CoreRequest::Apply {
                    launch: Box::new(launch),
                    autostart: None,
                }
                .into(),
            )
            .unwrap();
        let state = guest.paths.vm_state(&vm);
        guest.denied(
            if runner == "vz" { "hvf" } else { "vz" },
            "another VM or runner",
        );
        let renamed = guest._root.path().join("other");
        fs::rename(&state, &renamed).unwrap();
        symlink(&renamed, &state).unwrap();
        guest.denied(runner, "opening");
        guest.denied("hvf-exec", "opening");
        fs::remove_file(&state).unwrap();
        fs::rename(&renamed, &state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o770)).unwrap();
        guest.denied(runner, "write access");
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        let id = state.join("vz-machine-id");
        let vz = File::create(&id).unwrap();
        vz.lock().unwrap();
        guest.denied(runner, "VZ still owns");
        drop(vz);
        fs::hard_link(&id, &renamed).unwrap();
        guest.denied(runner, "single-link");
        fs::remove_file(&id).unwrap();
        symlink(&renamed, &id).unwrap();
        guest.denied(runner, "opening");
        assert_eq!(fs::metadata(&renamed).unwrap().len(), 0);
    }
}

#[test]
fn only_hvf_and_archives_retain_the_identity_while_swift_locks_its_own() {
    use berth_hostfx::darwin::{VmLease, startup};
    for runner in ["vz", "hvf"] {
        let guest = Guest::new();
        let vm = guest.vm;
        let paths = &guest.paths;
        let launch = guest.launch(runner);
        let program = launch.vmm.program;
        guest
            .host()
            .handle(
                CoreRequest::Apply {
                    launch: Box::new(launch),
                    autostart: None,
                }
                .into(),
            )
            .unwrap();
        let id = File::create(paths.vm_state(&vm).join("vz-machine-id")).unwrap();
        let run = startup(paths, &vm, program).unwrap();
        let copy = run.lease.directory().try_clone().unwrap();
        assert_eq!(id.try_lock().is_ok(), runner == "vz");
        drop(run);
        id.unlock().unwrap();
        File::create(paths.archive_file(&vm)).unwrap();
        assert!(VmLease::archive(paths, &vm).is_err());
        drop(copy);
        let archive = VmLease::archive(paths, &vm).unwrap();
        assert!(id.try_lock().is_err());
        assert!(hold_down(paths, &vm).is_err());
        drop(archive);
        id.try_lock().unwrap();
    }
}

#[test]
fn a_lingering_vmm_prevents_surrender_even_without_a_launchd_job() {
    let guest = Guest::new();
    let vm = guest.vm;
    let state = guest.paths.vm_state(&vm);
    let operation = OperationId::new(UnixMillis(1), [1; 10]);
    let units = Launchd::new(guest.paths.clone()).unwrap();
    let host = Executor::new(guest.paths.clone(), guest.bundle.clone(), units);
    let block = || host.handle(CoreRequest::BlockMove { vm, operation }.into());
    for owner in [
        File::open(&state).unwrap(),
        File::create(state.join("vz-machine-id")).unwrap(),
    ] {
        owner.try_lock().unwrap();
        assert_eq!(block().unwrap_err().kind, RefusalKind::Busy);
        lock_for_start(&guest.paths, &vm).unwrap();
    }
    block().unwrap();
    assert!(lock_for_start(&guest.paths, &vm).is_err());
    assert!(!state.join("runner.plist").exists());
}

#[test]
fn an_archive_blocks_each_boot_entry_point() {
    let guest = Guest::new();
    let vm = guest.vm;
    File::create(guest.paths.archive_file(&vm)).unwrap();
    let _hold = hold_down(&guest.paths, &vm).unwrap();
    for runner in ["vz", "hvf", "hvf-exec"] {
        guest.denied(runner, &format!("the disks of VM {vm}"));
    }
}

#[test]
fn a_move_survives_replay_and_retirement_cannot_boot_the_old_generation() {
    for runner in ["vz", "hvf"] {
        let guest = Guest::new();
        let vm = guest.vm;
        let launch = guest.launch(runner);
        let apply = || CoreRequest::Apply {
            launch: Box::new(launch.clone()),
            autostart: None,
        };
        let operation = OperationId::new(UnixMillis(1), [1; 10]);
        let other = OperationId::new(UnixMillis(2), [2; 10]);
        let block = |operation| CoreRequest::BlockMove { vm, operation };
        let retire = |operation| CoreRequest::RetireMove { vm, operation };
        let release = |operation| CoreRequest::ReleaseMove { vm, operation };
        let send = |request: CoreRequest| guest.host().handle(request.into());
        let reason = format!("move {operation} blocks VM {vm}");
        send(apply()).unwrap();
        send(block(operation)).unwrap();
        send(block(operation)).unwrap();
        send(apply()).unwrap();
        for request in [
            block(other),
            retire(other),
            release(other),
            CoreRequest::Unit {
                vm,
                verb: UnitVerb::Start,
            },
        ] {
            assert_eq!(send(request).unwrap_err().kind, RefusalKind::Busy);
        }
        guest.denied(runner, &reason);
        if runner == "hvf" {
            guest.denied("hvf-exec", &reason);
        }
        send(release(operation)).unwrap();
        lock_for_start(&guest.paths, &vm).unwrap();
        assert_eq!(current_launch(&guest.paths, &vm).unwrap().unwrap(), launch);
        send(block(other)).unwrap();
        assert_eq!(
            send(release(operation)).unwrap_err().kind,
            RefusalKind::Busy
        );
        send(retire(other)).unwrap();
        send(retire(other)).unwrap();
        assert!(!guest.paths.current(&vm).is_symlink());
        assert!(!guest.paths.generations(&vm).exists());
        guest.denied(runner, &format!("move {other} blocks VM {vm}"));
        send(release(other)).unwrap();
        send(release(other)).unwrap();
        guest.denied(runner, "no applied launch");
    }
}
