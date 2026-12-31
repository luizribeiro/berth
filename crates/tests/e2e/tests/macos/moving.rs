use super::{fleet::Fleet, *};
use roost_api::{MoveReply, Vm};
use roost_spec::{RunStrategy, VmPhase};
use roost_types::{ARM_VIRT_FLASH_BANK_BYTES, NodeId, VZ_EFI_VARIABLE_STORE_BYTES};
use rustix::fs::{Mode, OFlags, open};
use std::thread;
use uuid::Uuid;

struct Peer {
    name: &'static str,
    backend: &'static str,
    lab: Lab,
    id: NodeId,
}

impl Peer {
    fn start(name: &'static str, backend: &'static str, missing_worker: bool) -> Self {
        let mut lab = Lab::new(name);
        if missing_worker {
            super::backup::without_proxy_worker(&mut lab);
        }
        let port = lab.loopback(name);
        lab.up(backend);
        assert!(lab.loaded(&lab.state.join("node.plist")).is_some());
        let report = lab.cli(&["node", "list"]);
        assert_eq!(report["items"].as_array().unwrap().len(), 1);
        let status = &report["items"][0]["status"];
        assert_eq!(status["hostConfig"]["listen"], format!("127.0.0.1:{port}"));
        assert_eq!(status["isolation"], "user");
        assert_eq!(status["path"], "local");
        assert_eq!(lab.cli(&["fleet", "relay", "list"])["items"], json!([]));
        Self {
            name,
            backend,
            lab,
            id: serde_json::from_value(status["id"].clone()).unwrap(),
        }
    }

    fn check_offer(&self, status: &Value) {
        assert_eq!(status["id"], self.id.to_string());
        assert_eq!(status["hostOs"], "macos");
        assert_eq!(status["arch"], "aarch64");
        assert_eq!(status["offers"].as_array().unwrap().len(), 1);
        assert_eq!(status["offers"][0]["backend"], self.backend);
        assert_eq!(status["offers"][0]["arch"], "aarch64");
    }

    fn directory(&self, uid: &str) -> PathBuf {
        self.lab.state.join("vm").join(uid)
    }

    fn check(&self, fleet: &Fleet<'_>, original: &Vm) -> Vm {
        let current: Vm =
            serde_json::from_value(fleet.cli(&["vm", "show", &original.metadata.id])).unwrap();
        assert_vm_identity(original, &current);
        assert_eq!(current.status.node.id, self.id);
        assert_eq!(current.status.phase, VmPhase::Stopped);
        assert!(current.status.lock.is_none());
        assert_eq!(current.spec.run_strategy, Some(RunStrategy::Manual));
        assert!(
            current
                .spec
                .nics
                .as_ref()
                .is_none_or(|nics| nics.is_empty())
        );
        assert!(current.status.nics.is_empty() && current.status.forwards.is_empty());
        assert_eq!(current.status.abi.as_ref().unwrap().backend, self.backend);
        current
    }

    fn boot(&self, fleet: &Fleet<'_>, vm: &Vm, prior: &str) -> String {
        self.check(fleet, vm);
        let saved = alpine_boot_via(
            fleet.home,
            &fleet.prefix(),
            &vm.metadata.id,
            self.backend,
            &vm.status.disks[0].serial,
            prior,
        );
        self.check(fleet, vm);
        saved
    }

    fn fenced(&self, uid: &str) -> String {
        let directory = self.directory(uid);
        let marker = read_owned(&directory.join("move"), 64);
        let operation = std::str::from_utf8(&marker).unwrap().trim();
        assert_eq!(Uuid::parse_str(operation).unwrap().to_string(), operation);
        // If the fence regresses, ownership must still prevent a duplicate boot.
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let guard = fs::File::from(open(&directory, flags, Mode::empty()).unwrap());
        guard.try_lock().unwrap();
        let runner = if self.backend == "vz" { "vz" } else { "hvf" };
        let denied = run(
            self.lab
                .command(bin("roost-vmm-proxy"))
                .env("ROOST_MODE", "user")
                .args([runner, uid]),
            None,
        );
        let message = format!("move {operation} blocks VM {uid}");
        assert!(
            !denied.status.success() && String::from_utf8_lossy(&denied.stderr).contains(&message),
            "{denied:?}"
        );
        operation.to_owned()
    }

    fn delete(&self, fleet: &Fleet<'_>, uid: &str) {
        let directory = self.directory(uid);
        let jobs: Vec<_> = fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "plist"))
            .map(|path| self.lab.job(&path))
            .collect();
        fleet.cli(&["vm", "delete", uid]);
        assert!(!directory.exists());
        for job in jobs {
            self.lab.wait_unloaded(&job);
        }
    }
}

fn machine_id(apple: &Peer, uid: &str) -> String {
    let file = owned_file(&apple.directory(uid).join("vz-machine-id"), false);
    assert!(file.metadata().unwrap().len() > 0);
    digest(&file)
}

fn staging(volumes: &Path) -> Vec<PathBuf> {
    fs::read_dir(volumes)
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name();
            let id = name
                .to_str()
                .unwrap()
                .strip_prefix('.')?
                .strip_suffix(".new")?;
            assert_eq!(Uuid::parse_str(id).unwrap().to_string(), id);
            Some(entry.path())
        })
        .collect()
}

fn interrupt(fleet: &Fleet<'_>, source: &Peer, target: &Peer, uid: &str, args: &[&str]) -> String {
    let volumes = target.lab.state.join("pools/default/volumes");
    assert!(staging(&volumes).is_empty());
    let expected = if target.backend == "vz" {
        VZ_EFI_VARIABLE_STORE_BYTES
    } else {
        ARM_VIRT_FLASH_BANK_BYTES
    };
    // Returning to the retired VM requires this lock to publish its staged volumes.
    let guard = owned_file(&target.directory(uid).join("lock"), false);
    guard.try_lock().unwrap();
    let mut cmd = fleet.home.command(bin("roost"));
    // The client must outlive the 35-second staging wait, even on a busy host.
    cmd.args(["-o", "json", "--timeout", "45s"])
        .args(fleet.prefix())
        .args(args);
    let operation = thread::scope(|scope| {
        let client = scope.spawn(move || run(&mut cmd, None));
        let staged = wait_for(|| {
            if client.is_finished() {
                return Some(false);
            }
            let fenced = source.directory(uid).join("move").is_file();
            (fenced
                && staging(&volumes)
                    .iter()
                    .any(|path| owned_file(path, false).metadata().unwrap().len() == expected))
            .then_some(true)
        });
        if !staged {
            let out = client.join().unwrap();
            panic!(
                "the move exited before staging EFI ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let operation = source.fenced(uid);
        target.lab.kill_node();
        assert!(
            !client.join().unwrap().status.success(),
            "interrupted move reported success"
        );
        operation
    });
    drop(guard);
    wait_for(|| {
        target
            .lab
            .output(&["node", "list"], None)
            .status
            .success()
            .then_some(())
    });
    assert_eq!(source.fenced(uid), operation);
    let nodes = fleet.online();
    for peer in [source, target] {
        peer.check_offer(&nodes[peer.name]);
    }
    operation
}

fn resume(
    fleet: &Fleet<'_>,
    source: &Peer,
    uid: &str,
    operation: &str,
    args: &[&str],
) -> MoveReply {
    // The source can hold the old stream until its 180-second timeout.
    let until = Instant::now() + Duration::from_secs(190);
    loop {
        let pending: Vm = serde_json::from_value(fleet.cli(&["vm", "show", uid])).unwrap();
        assert_eq!(pending.status.node.id, source.id);
        assert_eq!(
            pending.status.lock.unwrap().operation.to_string(),
            operation
        );
        let out = fleet.output(args, None);
        if out.status.code() != Some(1)
            || !String::from_utf8_lossy(&out.stderr).contains("a move is already transferring data")
        {
            return serde_json::from_str(&ok(out)).unwrap();
        }
        assert!(Instant::now() < until, "interrupted stream held the move");
        thread::sleep(Duration::from_secs(2));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Transfer {
    Complete,
    Interrupt,
    MissingWorker,
}

fn transfer(fleet: &Fleet<'_>, source: &Peer, target: &Peer, vm: &Vm, mode: Transfer) {
    let uid = vm.metadata.id.as_str();
    let original = storage(&source.lab.state, uid, source.backend);
    let mut args = vec!["vm", "move", uid, "--to", target.name];
    let exact: MoveReply =
        serde_json::from_value(fleet.blocked(&[args.as_slice(), &["--dry-run"]].concat(), None))
            .unwrap();
    assert!(!exact.complete, "{exact:?}");
    if source.backend != target.backend {
        assert!(
            exact
                .blockers
                .iter()
                .any(|b| b.contains("incompatible backends")),
            "{exact:?}"
        );
    } else {
        let report = fleet.cli(&["vm", "compatibility", uid]);
        assert!(
            report["checks"].as_array().unwrap().iter().any(|check| {
                check["node"] == target.id.to_string()
                    && check["action"] == "portableMove"
                    && check["state"] == "ready"
                    && check["requiresEfiReset"] == true
            }),
            "{report}"
        );
    }
    if mode != Transfer::MissingWorker {
        let why = "macOS transfers require an explicit backend and fresh EFI";
        assert!(exact.blockers.iter().any(|b| b == why), "{exact:?}");
        assert!(fleet.refusal(&args).contains(why));
    }
    args.extend(["--backend", target.backend]);
    assert!(fleet.refusal(&args).contains("--reset-efi"));
    let version = source.check(fleet, vm).metadata.resource_version;
    let preview = [args.as_slice(), &["--dry-run"]].concat();
    let result: MoveReply = serde_json::from_value(if mode == Transfer::MissingWorker {
        fleet.blocked(&preview, None)
    } else {
        fleet.cli(&preview)
    })
    .unwrap();
    assert_eq!(result.vm.to_string(), uid);
    assert_eq!(result.from, source.id);
    assert_eq!(result.to, target.id);
    assert!(!result.complete && !result.unavailable);
    assert_eq!(source.check(fleet, vm).metadata.resource_version, version);
    assert_eq!(storage(&source.lab.state, uid, source.backend), original);
    args.push("--reset-efi");
    let retired = source.directory(uid);
    if mode == Transfer::MissingWorker {
        let why = "the macOS archive helper is unavailable";
        assert!(result.blockers.iter().any(|b| b == why), "{result:?}");
        assert!(fleet.refusal(&args).contains(why));
        assert_eq!(source.check(fleet, vm).metadata.resource_version, version);
        assert!(!retired.join("move").exists() && !target.directory(uid).exists());
        assert_eq!(storage(&source.lab.state, uid, source.backend), original);
        return;
    }
    assert!(result.blockers.is_empty(), "{result:?}");
    let moved: MoveReply = if mode == Transfer::Interrupt {
        let operation = interrupt(fleet, source, target, uid, &args);
        resume(fleet, source, uid, &operation, &args)
    } else {
        serde_json::from_value(fleet.cli(&args)).unwrap()
    };
    assert_eq!(
        moved,
        MoveReply {
            complete: true,
            ..result
        }
    );
    wait_for(|| (retired.join("move").is_file() && !retired.join("gen").exists()).then_some(()));
    assert!(!retired.join("current").is_symlink());
    source.fenced(uid);
    assert!(!target.directory(uid).join("move").exists());
    target.check(fleet, vm);
    let received = storage(&target.lab.state, uid, target.backend);
    assert_eq!(received["disk"].1, original["disk"].1);
    assert_ne!(received["nvram"].0, original["nvram"].0);
    assert_eq!(
        serde_json::from_value::<MoveReply>(fleet.cli(&args)).unwrap(),
        moved
    );
    assert_eq!(storage(&target.lab.state, uid, target.backend), received);
}

fn round_trip(from: &'static str, to: &'static str, mode: Transfer) {
    let first = &Peer::start("one", from, false);
    let other = &Peer::start("two", to, mode == Transfer::MissingWorker);
    let fleet = Fleet::join(&first.lab, &other.lab, first.name, other.name);
    let nodes = fleet.online();
    for peer in [first, other] {
        peer.check_offer(&nodes[peer.name]);
    }
    assert_eq!(fleet.cli(&["fleet", "relay", "list"])["items"], json!([]));
    let apple = if from == "vz" { first } else { other };
    let request = json!({"memory":{"mib":1024},"disks":{"root":{"source":"blank","size":1}},"nics":{},"agent":{"install":"off"},"runStrategy":"manual"});
    let vm: Vm = serde_json::from_value(fleet.input(
        &[
            "vm",
            "create",
            "arm",
            "--on",
            first.name,
            "--persistent",
            "--protected",
            "off",
            "-f",
            "-",
        ],
        &request,
    ))
    .unwrap();
    let uid = &vm.metadata.id;
    let initial = first.check(&fleet, &vm);
    assert!(initial.status.incarnation.is_none() && initial.status.last_stop.is_none());
    seed_efi(&first.lab.state, uid, &fixture("alpine.raw"), true);
    let mut saved = first.boot(&fleet, &vm, "fresh");
    let mut identity = (first.backend == "vz").then(|| machine_id(apple, uid));
    for (source, target) in [(first, other), (other, first)] {
        let step = if mode == Transfer::Interrupt && target.name != first.name {
            Transfer::Complete
        } else {
            mode
        };
        transfer(&fleet, source, target, &vm, step);
        if step == Transfer::MissingWorker {
            break;
        }
        saved = target.boot(&fleet, &vm, &saved);
        if target.backend == "vz" && identity.is_none() {
            identity = Some(machine_id(apple, uid));
        }
    }
    assert_eq!(machine_id(apple, uid), identity.unwrap());
    first.delete(&fleet, uid);
}

#[test]
#[ignore = "e2e; shows vm.compatibility vm.move vm.move.preflight on vz-arm64>vz-arm64; refuses vm.move vm.move.preflight on vz-arm64>vz-arm64"]
fn alpine_moves_between_vz_nodes_with_fresh_efi() {
    round_trip("vz", "vz", Transfer::Complete);
}

#[test]
#[ignore = "e2e; shows vm.move vm.move.preflight on vz-arm64>hvf-arm64 hvf-arm64>vz-arm64; refuses vm.move vm.move.preflight on vz-arm64>hvf-arm64 hvf-arm64>vz-arm64"]
fn alpine_moves_from_vz_to_hvf_and_back() {
    round_trip("vz", "qemu", Transfer::Complete);
}

#[test]
#[ignore = "e2e; shows vm.move vm.move.preflight on vz-arm64>hvf-arm64 hvf-arm64>vz-arm64; refuses vm.move vm.move.preflight on vz-arm64>hvf-arm64 hvf-arm64>vz-arm64"]
fn interrupted_return_to_vz_preserves_the_source_fence() {
    round_trip("vz", "qemu", Transfer::Interrupt);
}

#[test]
#[ignore = "e2e; shows vm.move vm.move.preflight on vz-arm64>hvf-arm64 hvf-arm64>vz-arm64; refuses vm.move vm.move.preflight on vz-arm64>hvf-arm64 hvf-arm64>vz-arm64"]
fn interrupted_return_to_hvf_preserves_the_source_fence() {
    round_trip("qemu", "vz", Transfer::Interrupt);
}

#[test]
#[ignore = "e2e; refuses vm.move vm.move.preflight on vz-arm64>hvf-arm64"]
fn missing_archive_worker_refuses_move_before_fencing() {
    round_trip("vz", "qemu", Transfer::MissingWorker);
}
