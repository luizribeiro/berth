use std::{env, fs::File, path::PathBuf};

use anyhow::{Context as _, ensure};
use roost_api::NodeStatus;
use roost_client::ContextStore;
use roost_e2e::{Lab, VmHandle};
use roost_spec::VmSpec;
use roost_types::{Arch, NodeId};

struct Pair {
    vm: VmHandle,
    from: NodeId,
    to: NodeId,
    _lock: File,
}

fn required(key: &str) -> anyhow::Result<String> {
    env::var(key).with_context(|| format!("set {key} explicitly for the physical pair"))
}

enum Action {
    Preflight,
    Move,
}

fn authorize(action: Action, setting: impl Fn(&str) -> Option<String>) -> anyhow::Result<()> {
    // Different daemon IDs may still refer to a single machine.
    ensure!(
        setting("ROOST_TEST_PHYSICAL_PAIR").as_deref() == Some("1"),
        "set ROOST_TEST_PHYSICAL_PAIR=1 to confirm that the nodes run on separate physical hosts"
    );
    if matches!(action, Action::Move) {
        ensure!(
            setting("ROOST_TEST_ALLOW_MOVE").as_deref() == Some("1"),
            "set ROOST_TEST_ALLOW_MOVE=1 to move the disposable VM"
        );
    }
    Ok(())
}

fn check_hosts(source: &NodeStatus, destination: &NodeStatus) -> anyhow::Result<()> {
    ensure!(
        source.id != destination.id,
        "both selectors identify the same node"
    );
    for status in [source, destination] {
        ensure!(
            status.online
                && status.path.as_deref() == Some("local")
                && status.arch == Arch::X86_64
                && status.virtual_machine == Some(false)
                && status.offers.iter().any(|offer| {
                    offer.backend.as_str() == "qemu"
                        && offer.arch == Arch::X86_64
                        && offer.accelerator.as_deref() == Some("kvm")
                        && offer.blocked.is_empty()
                }),
            "{} must be a physical x86_64 node offering QEMU with KVM",
            status.id
        );
    }
    Ok(())
}

fn check_vm(spec: &VmSpec, backend: Option<&str>) -> anyhow::Result<()> {
    ensure!(
        spec.protected == Some(false) && spec.autostart.enabled != Some(true),
        "the VM must be unprotected with autostart disabled"
    );
    ensure!(
        spec.arch == Some(Arch::X86_64) && backend == Some("qemu"),
        "the VM must be an x86_64 QEMU guest"
    );
    Ok(())
}

fn lock_pair(store: &ContextStore) -> anyhow::Result<File> {
    // Separate invocations can borrow the same VM even when nextest serializes the tests.
    let lock = File::open(store.dir())?;
    lock.try_lock()
        .context("cannot reserve the physical pair")?;
    Ok(lock)
}

async fn pair(action: Action) -> anyhow::Result<Pair> {
    authorize(action, |key| env::var(key).ok())?;
    let context = required("ROOST_TEST_CONTEXT")?.parse()?;
    let from = required("ROOST_TEST_FROM")?;
    let to = required("ROOST_TEST_TO")?;
    let id = required("ROOST_TEST_DISPOSABLE_VM")?.parse()?;
    let config = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::home_dir().map(|home| home.join(".config")))
        .context("no Roost CLI configuration directory")?;
    let store = ContextStore::new(config.join("roost"));
    let lock = lock_pair(&store)?;
    let lab = Lab::context(&store, context).await?;
    let source = lab.node(&from).await?;
    let destination = lab.node(&to).await?;
    check_hosts(&source.status, &destination.status)?;
    let from = source.status.id;
    let to = destination.status.id;
    let vm = lab.vm(id);
    let original = vm.stopped_on(from).await?;
    let backend = original.status.abi.as_ref().map(|pin| pin.backend.as_str());
    check_vm(&original.spec, backend).with_context(|| format!("invalid physical fixture {id}"))?;
    Ok(Pair {
        vm,
        from,
        to,
        _lock: lock,
    })
}

#[tokio::test]
#[ignore = "requires two prepared physical hosts and a disposable stopped VM; shows vm.move.preflight on kvm-x86_64>kvm-x86_64 when physical"]
async fn preflight() -> anyhow::Result<()> {
    let pair = pair(Action::Preflight).await?;
    pair.vm.preflight(pair.from, pair.to).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires an explicitly authorized physical pair; shows vm.move on kvm-x86_64>kvm-x86_64 when physical"]
async fn stopped_round_trip() -> anyhow::Result<()> {
    let pair = pair(Action::Move).await?;
    pair.vm.stopped_round_trip(pair.from, pair.to).await
}

#[test]
fn confirming_the_pair_does_not_authorize_a_move() {
    let allowed = |action, pair: Option<&str>, movement: Option<&str>| {
        authorize(action, |key| match key {
            "ROOST_TEST_PHYSICAL_PAIR" => pair.map(str::to_owned),
            "ROOST_TEST_ALLOW_MOVE" => movement.map(str::to_owned),
            _ => panic!("unexpected setting {key}"),
        })
        .is_ok()
    };
    for disabled in [None, Some("0"), Some("yes")] {
        assert!(!allowed(Action::Preflight, disabled, Some("1")));
        assert!(!allowed(Action::Move, disabled, Some("1")));
        assert!(allowed(Action::Preflight, Some("1"), disabled));
        assert!(!allowed(Action::Move, Some("1"), disabled));
    }
    assert!(allowed(Action::Move, Some("1"), Some("1")));
}

#[test]
fn both_hosts_must_report_usable_physical_kvm() -> anyhow::Result<()> {
    let source: NodeStatus = serde_json::from_value(serde_json::json!({
        "id": NodeId::new([1; 16]), "home": true, "online": true, "path": "local",
        "arch": "x86_64", "virtualMachine": false, "kernel": "", "version": "",
        "isolation": "user", "outdated": false, "capacity": {}, "free": {}, "guestReach": [],
        "offers": [{
            "backend": "qemu", "arch": "x86_64", "accelerator": "kvm",
            "caps": [], "lacking": {}, "conflicts": [], "limits": {}, "cpuModels": [], "blocked": []
        }]
    }))?;
    assert!(check_hosts(&source, &source).is_err());
    let mut destination = source.clone();
    destination.id = NodeId::new([2; 16]);
    check_hosts(&source, &destination)?;
    let reject = |change: fn(&mut NodeStatus)| {
        let mut invalid = destination.clone();
        change(&mut invalid);
        assert!(check_hosts(&source, &invalid).is_err());
        assert!(check_hosts(&invalid, &source).is_err());
    };
    reject(|s| s.online = false);
    reject(|s| s.path = Some("relay".into()));
    reject(|s| s.virtual_machine = None);
    reject(|s| s.virtual_machine = Some(true));
    reject(|s| s.arch = Arch::Aarch64);
    reject(|s| s.offers.clear());
    reject(|s| s.offers[0].blocked.push("no KVM".into()));
    reject(|s| s.offers[0].arch = Arch::Aarch64);
    reject(|s| s.offers[0].accelerator = Some("tcg".into()));
    reject(|s| s.offers[0].backend = "fake".parse().unwrap());
    Ok(())
}

#[test]
fn physical_fixture_requires_an_unprotected_qemu_guest_without_autostart() {
    let mut spec = VmSpec {
        arch: Some(Arch::X86_64),
        protected: Some(false),
        ..VmSpec::default()
    };
    let qemu = Some("qemu");
    assert!(check_vm(&spec, qemu).is_ok());
    assert!(check_vm(&spec, None).is_err());
    assert!(check_vm(&spec, Some("fake")).is_err());
    spec.autostart.enabled = Some(true);
    assert!(check_vm(&spec, qemu).is_err());
    spec.autostart.enabled = Some(false);
    assert!(check_vm(&spec, qemu).is_ok());
    for protected in [None, Some(true)] {
        spec.protected = protected;
        assert!(check_vm(&spec, qemu).is_err());
    }
    spec.protected = Some(false);
    spec.arch = Some(Arch::Aarch64);
    assert!(check_vm(&spec, qemu).is_err());
}

#[test]
fn a_second_invocation_cannot_borrow_the_pair_until_release() -> anyhow::Result<()> {
    let config = tempfile::tempdir()?;
    let store = ContextStore::new(config.path());
    let first = lock_pair(&store)?;
    assert!(lock_pair(&store).is_err());
    drop(first);
    lock_pair(&store)?;
    Ok(())
}
