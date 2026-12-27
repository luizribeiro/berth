use std::path::Path;

use berth_hostfx::{Bundle, Executor, MemoryUnits, prepare_user, read_exit};
use berth_privd_proto::{CoreRequest, PoolId, StorageRequest, VolumeOp};
use berth_types::{GiB, ImageFormat, MiB, Name};
use berth_vmm_proto::{Ack, ErrorKind, StopMode, StreamKind, VmmCommand};

use super::*;

#[tokio::test]
#[ignore = "requires BERTH_BUNDLE with the macos/initrd test guest and a signed VZ helper"]
async fn a_vz_guest_keeps_its_disk_and_machine_across_runs() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let bundle = Bundle::load(Path::new(&std::env::var_os("BERTH_BUNDLE").unwrap())).unwrap();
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
    spec.firmware = serde_json::from_str(r#""linux""#).unwrap();
    spec.memory = MiB(512);
    spec.seed = None;
    spec.has.clear();
    spec.nics.clear();
    spec.disks.truncate(1);
    spec.disks[0].base = None;
    spec.disks[0].format = ImageFormat::Raw;
    spec.disks[0].size = GiB(1);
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
    executor
        .handle(
            VolumeOp::CreateBlank {
                id: spec.disks[0].volume,
                vm: Some(vm),
                pool,
                size: GiB(1),
            }
            .into(),
        )
        .unwrap();
    let facts = berth_backend_vz::VzLower::interpret(
        &props::host(Arch::Aarch64),
        br#"{"minMemoryMiB":4,"maxVcpus":8,"maxMemoryMiB":8192,"minVcpus":1}"#,
    )
    .unwrap();
    let plan = berth_backend_vz::VzLower::lower(&LowerInput {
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
            let err = client
                .command(VmmCommand::Pause, COMMAND)
                .await
                .unwrap_err();
            assert_eq!(err.kind, ErrorKind::Unsupported(berth_caps::Cap::Pause));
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
            until("BERTH READY arch=aarch64 serial=ONE").await;
            let mut stream = lines.into_inner().into_inner();
            if write {
                stream
                    .write_all(b"echo berth-proof >/dev/vda; sync\n")
                    .await
                    .unwrap();
            }
            stream
                .write_all(b"dd if=/dev/vda bs=12 count=1 2>/dev/null\n")
                .await
                .unwrap();
            let mut lines = BufReader::new(stream).lines();
            while !lines
                .next_line()
                .await
                .unwrap()
                .unwrap()
                .contains("berth-proof")
            {}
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
}
