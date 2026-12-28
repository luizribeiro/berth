use std::{
    fs::File,
    path::{Path, PathBuf},
};

use roost_hostfx::{Bundle, Executor, MemoryUnits, prepare_user, read_exit};
use roost_privd_proto::{CoreRequest, PoolId, StorageRequest, VolumeOp};
use roost_types::{ExecRequest, GiB, ImageFormat, MiB, Name, StreamControl};
use roost_vmm_proto::{
    Ack, AgentEvent, ErrorKind, ExecDecoder, PauseReason, StopMode, StreamKind, VmmCommand,
};

use super::*;

#[tokio::test]
#[ignore = "requires ROOST_BUNDLE with the scripts/macos/fixtures/initrd test guest and a signed VZ helper; shows boot.direct-kernel abi.disk-serial console.serial lifecycle.pause stop.acpi on vz-arm64"]
async fn a_vz_guest_keeps_its_disk_and_machine_across_runs() {
    exercise_guest(Guest::Direct).await;
}

#[tokio::test]
#[ignore = "requires ROOST_BUNDLE with the scripts/macos/fixtures/initrd test guest and a signed VZ helper; refuses lifecycle.pause on vz-arm64 when legacy-plan"]
async fn a_legacy_vz_plan_still_rejects_pause() {
    exercise_guest(Guest::Legacy).await;
}

#[tokio::test]
#[ignore = "requires ROOST_BUNDLE with a signed VZ helper and ROOST_EFI_DISK from scripts/macos/fixtures/efi-disk; shows boot.uefi nvram.persistent abi.disk-serial console.serial lifecycle.pause stop.acpi on vz-arm64"]
async fn a_vz_efi_guest_keeps_its_variables_and_raw_disks_across_runs() {
    let image = std::env::var_os("ROOST_EFI_DISK").unwrap();
    exercise_guest(Guest::Efi(image.into())).await;
}

#[tokio::test]
#[ignore = "requires ROOST_BUNDLE with scripts/macos/fixtures/initrd, the ARM64 guest agent and matching vsock modules; shows guest-channel.vsock on vz-arm64"]
async fn a_vz_agent_reports_and_executes_without_a_nic() {
    exercise_guest(Guest::Agent).await;
}

#[tokio::test]
#[ignore = "requires ROOST_BUNDLE with the scripts/macos/fixtures/initrd test guest and a signed VZ helper; shows boot.cloud-init abi.disk-serial on vz-arm64"]
async fn a_vz_guest_reads_the_seed_after_its_raw_disk() {
    exercise_guest(Guest::Seed).await;
}

async fn verify_agent(client: &CtlClient, events: &mut CtlEvents) {
    let boot = event(events, |event| match event {
        CtlEvent::Event(VmmEvent::Agent(AgentEvent::Ready { boot_id, .. })) => Some(boot_id),
        _ => None,
    })
    .await;
    let report = event(events, |event| match event {
        CtlEvent::Event(VmmEvent::Agent(AgentEvent::Report(report))) => Some(report),
        _ => None,
    })
    .await;
    assert!(!boot.is_empty());
    assert_eq!(report.agent.boot_id, boot);
    assert_eq!(report.arch, Arch::Aarch64);
    assert!(report.nics.is_empty());
    let exec = ExecRequest {
        argv: vec!["/bin/uname".into(), "-m".into()],
        env: BTreeMap::new(),
        user: None,
        cwd: None,
        pty: None,
    };
    let mut stream = client.open_stream(StreamKind::Exec(exec)).await.unwrap();
    let mut decoder = ExecDecoder::default();
    let mut output = Vec::new();
    let mut buffer = [0; 1024];
    loop {
        let n = stream.read(&mut buffer).await.unwrap();
        assert!(n > 0, "guest exec stream ended before exit status");
        decoder.push(&buffer[..n]);
        while let Some(frame) = decoder.take().unwrap() {
            match frame.channel {
                1 => output.extend_from_slice(&frame.payload),
                3 => match serde_json::from_slice::<StreamControl>(&frame.payload).unwrap() {
                    StreamControl::Started { .. } => {}
                    StreamControl::Exited {
                        code: Some(0),
                        signal: None,
                    } => {
                        assert_eq!(output, b"aarch64\n");
                        return;
                    }
                    other => panic!("unexpected guest exec status {other:?}"),
                },
                channel => panic!("unexpected guest exec channel {channel}"),
            }
        }
    }
}

async fn verify_pause(client: &CtlClient, events: &mut CtlEvents) {
    for (command, next) in [
        (
            VmmCommand::Pause,
            RunState::Paused {
                reason: PauseReason::User,
            },
        ),
        (VmmCommand::Resume, RunState::Running),
    ] {
        assert_eq!(
            client.command(command.clone(), COMMAND).await.unwrap(),
            Ack::Done
        );
        state(events, &next).await;
        assert_eq!(
            client.command(command, COMMAND).await.unwrap(),
            Ack::NoChange
        );
        client.command(VmmCommand::Probe, COMMAND).await.unwrap();
        assert_eq!(observed(events).await.run, next);
    }
}

enum Guest {
    Direct,
    Legacy,
    Efi(PathBuf),
    Agent,
    Seed,
}

async fn exercise_guest(guest: Guest) {
    let legacy = matches!(guest, Guest::Legacy);
    let agent = matches!(guest, Guest::Agent);
    let seed = matches!(guest, Guest::Seed);
    let efi = matches!(guest, Guest::Efi(_));
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let bundle = Bundle::load(Path::new(&std::env::var_os("ROOST_BUNDLE").unwrap())).unwrap();
    let probe = tokio::process::Command::new(&bundle.vz().unwrap().vz)
        .arg("probe")
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(probe.status.success(), "{probe:?}");
    let mut probe = probe.stdout;
    if legacy {
        let mut limits: serde_json::Value = serde_json::from_slice(&probe).unwrap();
        limits.as_object_mut().unwrap().remove("pause");
        probe = serde_json::to_vec(&limits).unwrap();
    }
    let facts = roost_backend_vz::VzLower::interpret(&props::host(Arch::Aarch64), &probe).unwrap();
    if agent {
        let caps = roost_backend_vz::VzLower::declared(&facts).effective();
        assert!(
            caps.contains(&roost_caps::Cap::VsockChannel),
            "VZ helper lacks vsock"
        );
    }
    let runtime = bundle.id();
    let env = BTreeMap::from([
        ("HOME".to_owned(), "/home/me".to_owned()),
        ("XDG_RUNTIME_DIR".to_owned(), "/run".to_owned()),
    ]);
    let paths = Paths::new(HostMode::User, None, &env)
        .unwrap()
        .under(root.path());
    prepare_user(&paths).unwrap();
    let host = Arc::new(Host(paths.clone()));
    let executor = Executor::new(paths.clone(), bundle, MemoryUnits::default());
    let mut spec = props::example(Arch::Aarch64);
    if !efi {
        spec.firmware = serde_json::from_str(r#""linux""#).unwrap();
        spec.disks.truncate(1);
    }
    spec.memory = MiB(512);
    if !seed {
        spec.seed = None;
    }
    spec.has.clear();
    spec.nics.clear();
    let vm = spec.vm;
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
    for disk in &mut spec.disks {
        disk.base = None;
        disk.format = ImageFormat::Raw;
        disk.size = GiB(1);
        executor
            .handle(
                VolumeOp::CreateBlank {
                    id: disk.volume,
                    vm: Some(vm),
                    pool: pool.clone(),
                    size: disk.size,
                }
                .into(),
            )
            .unwrap();
    }
    if let Some(id) = spec.seed {
        let mut iso = b"seed-proof\n".to_vec();
        iso.resize(2048, 0);
        executor
            .handle(
                VolumeOp::WriteSeed {
                    id,
                    vm,
                    pool: pool.clone(),
                    iso,
                }
                .into(),
            )
            .unwrap();
    }
    let data = if let Guest::Efi(esp) = &guest {
        spec.disks[0].read_only = true;
        let mut src = File::open(esp).unwrap();
        let boot = paths.volume(&pool, &spec.disks[0].volume);
        let mut dst = File::options().write(true).open(boot).unwrap();
        assert!(src.metadata().unwrap().len() <= dst.metadata().unwrap().len());
        std::io::copy(&mut src, &mut dst).unwrap();
        dst.sync_all().unwrap();
        executor
            .handle(
                VolumeOp::CreateVzNvram {
                    id: spec.nvram,
                    vm,
                    pool: pool.clone(),
                }
                .into(),
            )
            .unwrap();
        "/dev/vdb"
    } else {
        "/dev/vda"
    };
    let plan = roost_backend_vz::VzLower::lower(&LowerInput {
        spec: &spec,
        facts: &facts,
    })
    .unwrap();
    let mut context = props::context(&spec);
    context.runtime = runtime;
    let launch = Box::new(plan.render(&context).unwrap());
    executor
        .handle(
            CoreRequest::Apply {
                launch,
                autostart: None,
            }
            .into(),
        )
        .unwrap();

    let boot = async |write| {
        let client = async {
            let (client, mut events) = CtlClient::connect(host.clone(), vm, ClientRole::Controller)
                .await
                .unwrap();
            let running = observed(&mut events).await;
            assert_eq!(running.run, RunState::Running);
            if agent {
                verify_agent(&client, &mut events).await;
            }
            let kind = StreamKind::Serial {
                port: 0,
                replay: 1 << 20,
            };
            let stream = client.open_stream(kind).await.unwrap();
            let mut lines = BufReader::new(stream).lines();
            let mut until = async |text: &str| {
                loop {
                    let line = lines.next_line().await.unwrap().unwrap();
                    if line.contains(text) {
                        break;
                    }
                }
            };
            until("ROOST READY arch=aarch64 serial=ONE").await;
            let mut stream = lines.into_inner().into_inner();
            if legacy {
                let err = client
                    .command(VmmCommand::Pause, COMMAND)
                    .await
                    .unwrap_err();
                assert_eq!(err.kind, ErrorKind::Unsupported(roost_caps::Cap::Pause));
            } else {
                verify_pause(&client, &mut events).await;
            }
            if seed {
                stream
                    .write_all(
                        b"test $(cat /sys/block/vdb/ro) = 1 && \
                    test $(cat /sys/block/vdb/serial) = roost-seed && \
                    dd if=/dev/vdb bs=11 count=1 2>/dev/null\n",
                    )
                    .await
                    .unwrap();
            }
            if efi {
                stream
                    .write_all(
                        b"test $(cat /sys/block/vda/ro) = 1 && \
                    test $(cat /sys/block/vdb/serial) = TWO && \
                    mount -t efivarfs efivarfs /sys/firmware/efi/efivars && \
                    V=/sys/firmware/efi/efivars/Roost-910a1156-49d4-42e7-b02b-75229bc19b13\n",
                    )
                    .await
                    .unwrap();
                if write {
                    stream
                        .write_all(b"printf '\\007\\000\\000\\000saved' >$V\n")
                        .await
                        .unwrap();
                }
                stream
                    .write_all(b"echo EFI-$(dd if=$V bs=1 skip=4 2>/dev/null)\n")
                    .await
                    .unwrap();
            }
            if write {
                stream
                    .write_all(format!("echo roost-proof >{data}; sync\n").as_bytes())
                    .await
                    .unwrap();
            }
            stream
                .write_all(format!("dd if={data} bs=12 count=1 2>/dev/null\n").as_bytes())
                .await
                .unwrap();
            let mut lines = BufReader::new(stream).lines();
            let mut variables = false;
            let mut read_seed = false;
            loop {
                let line = lines.next_line().await.unwrap().unwrap();
                variables |= line.contains("EFI-saved");
                read_seed |= line.contains("seed-proof");
                if line.contains("roost-proof") {
                    break;
                }
            }
            assert_eq!(variables, efi);
            assert_eq!(read_seed, seed);
            assert_eq!(
                client
                    .command(VmmCommand::Stop(StopMode::Acpi), COMMAND)
                    .await
                    .unwrap(),
                Ack::Done
            );
            running.incarnation
        };
        let runner = async { crate::vz::run(paths.clone(), vm).await.unwrap() };
        let ((), id) = within(async { tokio::join!(runner, client) }).await;
        let base = paths.vm_socket(&vm, SocketFile::VsockBase);
        assert!(!base.exists());
        assert!(!Path::new(&format!("{}_1083", base.display())).exists());
        let exit = read_exit(&paths, &vm).unwrap().unwrap();
        assert_eq!(exit.incarnation, id);
        assert_eq!(exit.code, Some(0));
        let machine = std::fs::read(paths.vm_state(&vm).join("vz-machine-id")).unwrap();
        (id, machine)
    };
    let (first, machine) = boot(true).await;
    let (second, again) = boot(false).await;
    assert_ne!(first, second);
    assert!(!machine.is_empty());
    assert_eq!(machine, again);
    if efi {
        let store = paths.volume(&pool, &spec.nvram);
        std::fs::write(&store, b"damaged").unwrap();
        let error = crate::vz::run(paths.clone(), vm).await.unwrap_err();
        assert!(
            error.to_string().contains("invalid EFI variable store"),
            "{error}"
        );
        assert_eq!(std::fs::read(&store).unwrap(), b"damaged");
        std::fs::remove_file(&store).unwrap();
        let error = crate::vz::run(paths, vm).await.unwrap_err();
        assert!(
            error.to_string().contains(store.to_str().unwrap()),
            "{error}"
        );
        assert!(!store.exists());
    }
}
