use std::{
    fs::{self, File},
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::Stdio,
};

use roost_backend_qemu::{QemuFacts, QemuHvfLower};
use roost_caps::PlatformFacts;
use roost_hostfx::{
    Bundle, Executor, MemoryUnits, prepare_user, read_exit, read_start, read_stop_request,
};
use roost_privd_proto::{
    CoreRequest, PoolId, RenderedLaunch, StopStep, StorageRequest, UnitVerb, VolumeOp,
};
use roost_types::{GiB, ImageFormat, MiB, Name, RuntimeId, VolumeId};
use roost_vmm_proto::{PauseReason, StreamKind, VmmCommand};
use rustix::process::{Resource, getrlimit};
use tokio::process::Command;

use super::*;

fn launch(facts: &PlatformFacts<QemuFacts>, runtime: RuntimeId) -> (RenderedLaunch, [VolumeId; 4]) {
    let mut spec = props::example(Arch::Aarch64);
    spec.memory = MiB(1024);
    spec.nics.clear();
    spec.has.clear();
    for disk in &mut spec.disks {
        disk.base = None;
        disk.format = ImageFormat::Raw;
        disk.size = GiB(1);
    }
    spec.disks[0].read_only = true;
    let plan = QemuHvfLower::lower(&LowerInput { spec: &spec, facts }).unwrap();
    let mut context = props::context(&spec);
    context.runtime = runtime;
    context.graceful = Millis(5_000);
    let ids = [
        spec.nvram,
        spec.disks[0].volume,
        spec.disks[1].volume,
        spec.seed.unwrap(),
    ];
    (plan.render(&context).unwrap(), ids)
}

fn check_core_limits(root: &Path, bundle: &Bundle) -> Bundle {
    let runtime = bundle.vz().unwrap();
    let hvf = runtime.hvf().unwrap();
    let checker = root.join("check-limits");
    symlink(hvf.qemu, root.join("qemu")).unwrap();
    fs::write(
        &checker,
        r#"#!/bin/sh
set -eu
[ "$(ulimit -Sc)" = 0 ] && [ "$(ulimit -Hc)" = 0 ] || exit 72
exec "${0%/*}/qemu" "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&checker, fs::Permissions::from_mode(0o700)).unwrap();
    let path = root.join("checked.toml");
    fs::write(
        &path,
        format!(
            "vz={:?}\nvmm-proxy={:?}\nqemu={checker:?}\novmf-code={:?}\novmf-vars={:?}\n",
            runtime.vz, runtime.vmm_proxy, hvf.ovmf_code, hvf.ovmf_vars
        ),
    )
    .unwrap();
    Bundle::load(&path).unwrap()
}

fn prepare(
    root: &Path,
    bundle: Bundle,
    facts: &PlatformFacts<QemuFacts>,
) -> (
    Paths,
    Executor<MemoryUnits>,
    RenderedLaunch,
    PoolId,
    VolumeId,
) {
    let (launch, [nvram, esp, data, seed]) = launch(facts, bundle.id());
    let vm = launch.vm;
    let env = BTreeMap::from([
        (
            "XDG_STATE_HOME".to_owned(),
            root.join("state").display().to_string(),
        ),
        (
            "XDG_RUNTIME_DIR".to_owned(),
            root.join("run").display().to_string(),
        ),
    ]);
    let paths = Paths::new(HostMode::User, None, &env).unwrap();
    prepare_user(&paths).unwrap();
    let executor = Executor::new(paths.clone(), bundle, MemoryUnits::default());
    let pool = PoolId(Name::default_storage());
    executor
        .handle(CoreRequest::AllocateUid { vm }.into())
        .unwrap();
    executor
        .handle(
            StorageRequest::PutPool {
                pool: pool.clone(),
                path: None,
            }
            .into(),
        )
        .unwrap();
    executor
        .handle(
            VolumeOp::CreateNvram {
                id: nvram,
                vm,
                pool: pool.clone(),
            }
            .into(),
        )
        .unwrap();
    let mut iso = vec![0; 4096];
    iso[..9].copy_from_slice(b"hvf-seed\n");
    executor
        .handle(
            VolumeOp::WriteSeed {
                id: seed,
                vm,
                pool: pool.clone(),
                iso,
            }
            .into(),
        )
        .unwrap();
    for id in [esp, data] {
        executor
            .handle(
                VolumeOp::CreateBlank {
                    id,
                    vm: Some(vm),
                    pool: pool.clone(),
                    size: GiB(1),
                }
                .into(),
            )
            .unwrap();
    }
    (paths, executor, launch, pool, esp)
}

fn apply(executor: &Executor<MemoryUnits>, launch: RenderedLaunch) {
    executor
        .handle(
            CoreRequest::Apply {
                launch: Box::new(launch),
                autostart: None,
            }
            .into(),
        )
        .unwrap();
}

fn update(executor: &Executor<MemoryUnits>, launch: &RenderedLaunch, graceful: Millis) {
    let mut next = launch.clone();
    next.generation.0 += 1;
    next.stop.graceful = graceful;
    apply(executor, next);
}

fn request_stop(executor: &Executor<MemoryUnits>, vm: VmId, graceful: Millis) {
    executor
        .handle(
            CoreRequest::Unit {
                vm,
                verb: UnitVerb::Stop { graceful },
            }
            .into(),
        )
        .unwrap();
}

#[tokio::test]
#[ignore = "requires an entitled HVF QEMU in ROOST_BUNDLE and ROOST_EFI_DISK from scripts/macos/fixtures/efi-disk; shows boot.uefi boot.cloud-init abi.disk-serial console.serial lifecycle.pause on hvf-arm64"]
async fn hvf_runs_a_networkless_efi_guest_with_qmp_and_persistent_storage() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let bundle = Bundle::load(Path::new(&std::env::var_os("ROOST_BUNDLE").unwrap())).unwrap();
    let probe = QemuHvfLower::PROBE.unwrap();
    let mut qemu = Command::new(bundle.program(probe.program).unwrap())
        .args(probe.args)
        .current_dir(root.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    qemu.stdin
        .take()
        .unwrap()
        .write_all(probe.input.as_bytes())
        .await
        .unwrap();
    let output = within(qemu.wait_with_output()).await.unwrap();
    assert!(output.status.success());
    let facts = QemuHvfLower::interpret(&props::host(Arch::Aarch64), &output.stdout).unwrap();
    let parent_limit = getrlimit(Resource::Core);
    let bundle = check_core_limits(root.path(), &bundle);
    let (paths, executor, launch, pool, esp) = prepare(root.path(), bundle, &facts);
    let host = Arc::new(Host(paths.clone()));
    let vm = launch.vm;
    {
        let mut src = File::open(std::env::var_os("ROOST_EFI_DISK").unwrap()).unwrap();
        let mut dst = File::options()
            .write(true)
            .open(paths.volume(&pool, &esp))
            .unwrap();
        assert!(src.metadata().unwrap().len() <= dst.metadata().unwrap().len());
        std::io::copy(&mut src, &mut dst).unwrap();
        dst.sync_all().unwrap();
    }
    apply(&executor, launch.clone());
    let boot = async |write| {
        let (end, stop) = oneshot::channel();
        let client = async {
            let (client, mut events) = CtlClient::connect(host.clone(), vm, ClientRole::Controller)
                .await
                .unwrap();
            state(&mut events, &RunState::Running).await;
            let kind = StreamKind::Serial {
                port: 0,
                replay: 1 << 20,
            };
            let stream = client.open_stream(kind).await.unwrap();
            let mut lines = BufReader::new(stream).lines();
            loop {
                let line = lines
                    .next_line()
                    .await
                    .unwrap()
                    .expect("console ended before boot");
                if line.contains("ROOST READY arch=aarch64 serial=ONE") {
                    break;
                }
            }
            client.command(VmmCommand::Pause, COMMAND).await.unwrap();
            state(
                &mut events,
                &RunState::Paused {
                    reason: PauseReason::User,
                },
            )
            .await;
            client.command(VmmCommand::Resume, COMMAND).await.unwrap();
            state(&mut events, &RunState::Running).await;
            let mut stream = lines.into_inner().into_inner();
            if write {
                stream
                    .write_all(b"echo hvf-proof >/dev/vdb; sync\n")
                    .await
                    .unwrap();
            }
            stream
                .write_all(
                    b"test -d /sys/firmware/efi && \
                test $(cat /sys/block/vda/ro) = 1 && \
                test $(cat /sys/block/vdb/serial) = TWO && \
                test $(cat /sys/block/vdc/serial) = roost-seed && \
                test $(cat /sys/block/vdc/ro) = 1 && \
                test $(dd if=/dev/vdc bs=9 count=1 2>/dev/null) = hvf-seed && \
                dd if=/dev/vdb bs=10 count=1 2>/dev/null\n",
                )
                .await
                .unwrap();
            let mut lines = BufReader::new(stream).lines();
            loop {
                if lines
                    .next_line()
                    .await
                    .unwrap()
                    .unwrap()
                    .contains("hvf-proof")
                {
                    break;
                }
            }
            if write {
                update(&executor, &launch, Millis(0));
            } else {
                request_stop(&executor, vm, launch.stop.graceful);
            }
            end.send(()).unwrap();
        };
        let runner = async {
            crate::hvf::run_until(paths.clone(), vm, async { stop.await.unwrap() })
                .await
                .unwrap();
        };
        within(async { tokio::join!(runner, client) }).await;
        let exit = read_exit(&paths, &vm).unwrap().unwrap();
        assert_eq!(exit.code, Some(0));
        if write {
            assert_eq!(exit.stop, Some(StopStep::Quit));
        } else {
            assert!(matches!(
                exit.stop,
                Some(StopStep::Asked | StopStep::GaveUp)
            ));
        }
        for socket in [SocketFile::Qmp, SocketFile::Events, SocketFile::Serial] {
            assert!(!paths.vm_socket(&vm, socket).exists());
        }
        exit.incarnation
    };
    assert_ne!(boot(true).await, boot(false).await);
    assert_eq!(getrlimit(Resource::Core), parent_limit);
}

fn machine() -> PlatformFacts<QemuFacts> {
    use roost_backend_qemu::QemuMachine;

    props::facts::<QemuHvfLower>(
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
    )
}

#[tokio::test]
async fn failed_bringup_and_forced_stop_keep_their_own_exit_records() {
    use crate::darwin;
    use roost_privd_proto::BundleProgram;
    use rustix::process::Signal;
    use std::{os::unix::process::ExitStatusExt, process::ExitStatus};

    let root = tempfile::tempdir_in("/tmp").unwrap();
    let flash = root.path().join("flash");
    File::create(&flash).unwrap().set_len(64 << 20).unwrap();
    let manifest = root.path().join("bundle.toml");
    fs::write(&manifest, format!(
        "vz='/usr/bin/false'\nvmm-proxy='/usr/bin/false'\nqemu='/usr/bin/false'\novmf-code={flash:?}\novmf-vars={flash:?}\n"
    )).unwrap();
    let bundle = Bundle::load(&manifest).unwrap();
    let (paths, executor, launch, _, _) = prepare(root.path(), bundle, &machine());
    let vm = launch.vm;
    apply(&executor, launch.clone());
    let error = within(crate::hvf::run_until(
        paths.clone(),
        vm,
        std::future::pending(),
    ))
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("exited during bringup"),
        "{error:#}"
    );
    let failed = read_exit(&paths, &vm).unwrap().unwrap();
    let start = read_start(&paths, &vm).unwrap().unwrap();
    assert_eq!(failed.incarnation, start.incarnation);
    assert_eq!(start.generation, launch.generation);
    assert_eq!(failed.code, Some(1));
    assert_eq!(failed.stop, None);

    let signal = Signal::KILL.as_raw();
    let result = darwin::run(
        &paths,
        vm,
        BundleProgram::Qemu,
        async |_, start, lock, _| {
            drop(lock);
            assert_ne!(start.incarnation, failed.incarnation);
            let mut next = launch.clone();
            next.generation.0 += 1;
            next.stop.graceful = Millis(350);
            next.stop.quit_grace = Millis(20);
            next.stop.acpi = false;
            apply(&executor, next);
            let policy = darwin::stop_policy(&paths, vm)?;
            assert_eq!(policy.graceful, Millis(350));
            assert_eq!(policy.quit_grace, launch.stop.quit_grace);
            assert!(policy.acpi);
            request_stop(&executor, vm, Millis(0));
            assert_eq!(darwin::stop_policy(&paths, vm)?.graceful, Millis(0));
            darwin::exited(
                &paths,
                vm,
                start,
                ExitStatus::from_raw(signal),
                Some(StopStep::Kill),
            )?;
            anyhow::bail!("forced exit")
        },
    )
    .await;
    assert_eq!(result.unwrap_err().to_string(), "forced exit");
    let forced = read_exit(&paths, &vm).unwrap().unwrap();
    assert_eq!(
        forced.incarnation,
        read_start(&paths, &vm).unwrap().unwrap().incarnation
    );
    assert_eq!(forced.signal, Some(signal));
    assert_eq!(forced.code, None);
    assert_eq!(forced.stop, Some(StopStep::Kill));
    assert_eq!(read_stop_request(&paths, &vm).unwrap(), None);
}

#[test]
fn hvf_rejects_changed_disk_and_socket_bindings() {
    use roost_lower::{Arg, LaunchResourceKind, slot_name};

    let facts = machine();
    let (original, _) = launch(&facts, RuntimeId::of(b"test"));
    let verify = crate::hvf::validate_bindings;
    verify(&original).unwrap();

    let mutate = |flag: &str, change: fn(&mut Vec<Arg>)| {
        let mut tampered = original.clone();
        let args = &mut tampered.vmm.argv;
        let at = args
            .iter()
            .position(|arg| arg == &Arg::Lit(flag.into()))
            .unwrap();
        let Arg::Joined(parts) = &mut args[at + 1] else {
            panic!("expected joined argument")
        };
        change(parts);
        assert!(verify(&tampered).is_err(), "accepted changed {flag}");
    };
    mutate("-add-fd", |parts| parts[1] = Arg::Fd(slot_name("nvram")));
    mutate("-chardev", |parts| {
        parts[0] = Arg::Lit("socket,id=other,fd=".into())
    });
    mutate("-blockdev", |parts| {
        parts[1] = Arg::FdSet(slot_name("disk-0"))
    });
    mutate("-blockdev", |parts| {
        let Arg::Lit(prefix) = &mut parts[0] else {
            panic!("no blockdev JSON")
        };
        *prefix = prefix.replace("/dev/fdset/", "/tmp/");
    });

    let mut changed = original.clone();
    changed.vmm.argv.extend([
        Arg::Lit("-chardev".into()),
        Arg::Lit("socket,id=extra,path=/tmp/extra".into()),
    ]);
    assert!(verify(&changed).is_err());
    for wrong_slot in [false, true] {
        let mut changed = original.clone();
        let LaunchResourceKind::Volume { disk, writable, .. } = &mut changed.resources[2].kind
        else {
            panic!("missing volume")
        };
        if wrong_slot {
            *disk = "disk-other".parse().unwrap();
        } else {
            *writable = !*writable;
        }
        assert!(verify(&changed).is_err());
    }
}

#[test]
fn hvf_opens_only_raw_volumes_that_were_made_for_this_use_by_the_vm() {
    use roost_hostfx::Purpose;

    let root = tempfile::tempdir().unwrap();
    let paths = Paths::new(HostMode::System, None, &BTreeMap::new())
        .unwrap()
        .under(root.path());
    let pool = PoolId(Name::default_storage());
    fs::create_dir_all(paths.volumes(&pool)).unwrap();
    let [vm, stranger] = [1, 2].map(|n| VmId::new(UnixMillis(1), [n; 10]));
    let volume = VolumeId::new(UnixMillis(1), [3; 10]);
    let path = paths.volume(&pool, &volume);
    let record = path.with_extension("toml");
    fs::write(&path, b"disk").unwrap();
    let write = |vm: VmId, purpose: &str, format: &str| {
        let text = format!("v=1\nvm='{vm}'\npurpose='{purpose}'\n{format}\n");
        fs::write(&record, text).unwrap();
    };
    let raw = "format='raw'";
    let overlay = format!("[format.overlay]\nbase='{}'\nsize=1", "03".repeat(32));
    for (purpose, name, other) in [
        (Purpose::Disk, "disk", "nvram"),
        (Purpose::Nvram, "nvram", "seed"),
        (Purpose::Seed, "seed", "disk"),
    ] {
        let open = || crate::hvf::volume(&paths, vm, volume, purpose, true);
        let refuses = |why: String| assert_eq!(open().unwrap_err().to_string(), why);
        refuses(format!("no volume {volume}"));
        write(stranger, name, raw);
        refuses(format!("volume {volume} does not belong to VM {vm}"));
        write(vm, other, raw);
        refuses(format!("volume {volume} was made for something else"));
        write(vm, name, &overlay);
        refuses(format!("volume {volume} has another format"));
        write(vm, name, raw);
        open().unwrap();
        fs::remove_file(&record).unwrap();
    }
}

#[tokio::test]
async fn a_forced_stop_interrupts_an_unanswered_acpi_command() {
    use std::os::unix::process::ExitStatusExt;

    use roost_host::ctl::{LinkError, split};
    use roost_vmm_proto::{EndpointHello, FromBackend, Hosting, PROTO, StopMode, ToBackend};

    let mut rig = Rig::new();
    rig.launch();
    let vm = rig.vm;
    let stop = rig.paths().vm_record(&vm).join("stop");
    fs::write(&stop, "60000\n").unwrap();
    let listener = UnixListener::bind(rig.paths().control_socket(&vm)).unwrap();
    let proxy = async {
        for mode in [StopMode::Acpi, StopMode::Quit] {
            let (mut reader, mut writer) = split(listener.accept().await.unwrap().0);
            let hello = reader.read().await.unwrap().message().unwrap();
            assert_eq!(
                hello,
                Some(ToBackend::Hello {
                    proto: PROTO,
                    client: ClientRole::Vmctl,
                })
            );
            let reply = FromBackend::Hello(EndpointHello {
                proto: PROTO,
                endpoint: "test".into(),
                backend: "qemu".parse().unwrap(),
                hosting: Hosting::PerVmProxy,
                vm,
                generation: Generation(1),
                incarnation: rig.incarnation(),
                caps: [roost_caps::Cap::AcpiShutdown].into(),
            });
            writer.write(&reply).await.unwrap();
            let command = reader.read().await.unwrap().message().unwrap();
            let Some(ToBackend::Cmd {
                vm: target, cmd, ..
            }) = command
            else {
                panic!("expected stop command");
            };
            assert_eq!(target, vm);
            assert_eq!(cmd, VmmCommand::Stop(mode));
            if mode == StopMode::Acpi {
                fs::write(&stop, "0\n").unwrap();
            } else {
                let grace = crate::darwin::stop_policy(rig.paths(), vm)
                    .unwrap()
                    .quit_grace;
                tokio::time::pause();
                tokio::time::advance(Duration::from_millis(grace.0)).await;
                tokio::time::resume();
            }
            assert!(matches!(reader.read().await, Err(LinkError::Closed)));
        }
    };
    let mut child = Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    // Child::wait closes stdin, which would make cat exit before the kill deadline.
    let _input = child.stdin.take().unwrap();
    let stopping = crate::hvf::stop_child(&mut child, rig.host.clone(), vm);
    let (result, ()) = timeout(Duration::from_secs(12), async {
        tokio::join!(stopping, proxy)
    })
    .await
    .expect("the pending command kept the original ACPI deadline");
    let (status, step) = result.unwrap();
    assert_eq!(step, Some(StopStep::Kill));
    assert_eq!(status.signal(), Some(9));
}
