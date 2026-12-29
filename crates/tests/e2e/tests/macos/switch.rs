use super::*;
use roost_api::Vm;
use roost_spec::{RunStrategy, VmPhase};
use std::{fs::File, os::unix::fs::MetadataExt, thread};

enum FirstSwitch {
    Complete,
    Interrupt,
    Pending,
}

fn check(lab: &Lab, original: &Vm, backend: &str) -> Vm {
    let current: Vm = serde_json::from_value(lab.cli(&["vm", "show", "arm"])).unwrap();
    assert_vm_identity(original, &current);
    assert_eq!(current.status.node, original.status.node);
    assert_eq!(current.status.abi.as_ref().unwrap().backend, backend);
    assert_eq!(current.status.phase, VmPhase::Stopped);
    assert!(current.status.pending_restart.is_empty());
    assert!(current.status.lock.is_none());
    current
}

fn preview(lab: &Lab, before: &Vm, destination: &str) {
    let report = lab.cli(&["vm", "compatibility", "arm"]);
    assert_eq!(report["vm"], before.metadata.id);
    assert_eq!(
        report["currentBackend"],
        before.status.abi.as_ref().unwrap().backend
    );
    assert!(report["unreachable"].as_array().unwrap().is_empty());
    let checks = report["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 1);
    let option = &checks[0];
    assert_eq!(option["backend"], destination);
    assert_eq!(option["action"], "switch");
    assert_eq!(option["state"], "ready");
    assert_eq!(option["requiresEfiReset"], true);
    let args = ["vm", "switch-backend", "arm", "--to", destination];
    let refused = lab.output(&args, None);
    assert!(
        !refused.status.success()
            && String::from_utf8_lossy(&refused.stderr).contains("--reset-efi"),
        "{refused:?}"
    );
    let preview = lab.cli(&[&args[..], &["--dry-run"]].concat());
    assert_eq!(preview["changed"], true);
    assert_eq!(preview["object"]["status"]["abi"]["backend"], destination);
}

fn recover(lab: &Lab, directory: &Path, args: &[&str], pending: bool) {
    // Publication waits for this lock after recording the operation in the journal.
    let guard = owned_file(&directory.join("lock"), false);
    guard.try_lock().unwrap();
    let mut cmd = lab.command(bin("roost"));
    cmd.args(["-o", "json", "--timeout", "50s"]).args(args);
    thread::scope(|scope| {
        let mut client = Some(scope.spawn(move || run(&mut cmd, None)));
        let operation = wait_for(|| {
            lab.cli(&["vm", "show", "arm"])["status"]["lock"]["operation"]
                .as_str()
                .map(str::to_owned)
        });
        if pending {
            let out = client.take().unwrap().join().unwrap();
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(
                !out.status.success() && error.contains("pending") && error.contains(&operation),
                "{error}"
            );
            let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(reply["object"]["status"]["lock"]["operation"], operation);
        }
        let again = lab.output(args, None);
        assert!(
            !again.status.success() && String::from_utf8_lossy(&again.stderr).contains(&operation),
            "{again:?}"
        );
        lab.kill_node();
        if let Some(client) = client {
            assert!(
                !client.join().unwrap().status.success(),
                "interrupted switch reported success"
            );
        }
    });
    drop(guard);
    online(lab);
}

fn online(lab: &Lab) {
    wait_for(|| {
        lab.output(&["node", "list"], None)
            .status
            .success()
            .then_some(())
    });
}

fn file_identity(file: &File) -> (u64, u64, std::time::SystemTime) {
    let info = file.metadata().unwrap();
    (info.ino(), info.len(), info.modified().unwrap())
}

fn round_trip(first: &str, mode: FirstSwitch) {
    let other = if first == "vz" { "qemu" } else { "vz" };
    let lab = Lab::new("test");
    lab.up(&format!("{first},{other}"));
    online(&lab);
    let node = lab.cli(&["node", "list"]);
    let offers = node["items"][0]["status"]["offers"].as_array().unwrap();
    assert_eq!(
        offers
            .iter()
            .map(|offer| offer["backend"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [first, other]
    );
    let spec = json!({"memory":{"mib":1024},"disks":{"root":{"source":"blank","size":1}},"nics":{},"agent":{"install":"off"},"runStrategy":"manual"});
    let vm: Vm = serde_json::from_value(lab.input(
        &["vm", "create", "arm", "--protected", "off", "-f", "-"],
        &spec.to_string(),
    ))
    .unwrap();
    let uid = &vm.metadata.id;
    let serial = &vm.status.disks[0].serial;
    let initial = check(&lab, &vm, first);
    assert_eq!(initial.spec.run_strategy, Some(RunStrategy::Manual));
    assert!(initial.status.incarnation.is_none() && initial.status.last_stop.is_none());
    seed_efi(&lab.state, uid, &fixture("alpine.raw"), true);
    let directory = lab.state.join("vm").join(uid);
    let volumes =
        |backend: &str| super::disk::inspect_storage(&lab.state, uid, backend, file_identity);
    let mut saved = alpine_boot(&lab, "arm", first, serial, "fresh");
    for (source, destination) in [(first, other), (other, first)] {
        let before = check(&lab, &vm, source);
        let storage = volumes(source);
        preview(&lab, &before, destination);
        assert_eq!(
            check(&lab, &vm, source).metadata.resource_version,
            before.metadata.resource_version
        );
        assert_eq!(volumes(source), storage);
        let args = [
            "vm",
            "switch-backend",
            "arm",
            "--to",
            destination,
            "--reset-efi",
        ];
        if source == first && !matches!(mode, FirstSwitch::Complete) {
            recover(
                &lab,
                &directory,
                &args,
                matches!(mode, FirstSwitch::Pending),
            );
        } else {
            assert_eq!(lab.cli(&args)["changed"], true);
        }
        wait_for(|| {
            let vm = lab.cli(&["vm", "show", "arm"]);
            let status = &vm["status"];
            (status["phase"] == "stopped" && status["lock"].is_null()).then_some(())
        });
        check(&lab, &vm, destination);
        let updated = volumes(destination);
        assert_eq!(storage["disk"], updated["disk"]);
        assert_ne!(storage["nvram"].0, updated["nvram"].0);
        assert_eq!(lab.cli(&args)["changed"], false);
        assert_eq!(volumes(destination), updated);
        saved = alpine_boot(&lab, "arm", destination, serial, &saved);
        check(&lab, &vm, destination);
    }
    lab.cli(&["vm", "delete", "arm"]);
    assert!(!directory.exists());
}

#[test]
#[ignore = "e2e; shows vm.compatibility on vz-arm64>hvf-arm64; refuses vm.switch-backend on vz-arm64>hvf-arm64"]
fn hvf_cannot_take_a_vm_with_an_agent_channel() {
    let lab = Lab::new("channel");
    lab.up("vz,qemu");
    online(&lab);
    let vm: Vm = serde_json::from_value(lab.cli(&[
        "vm",
        "create",
        "arm",
        "--backend",
        "vz",
        "--protected",
        "off",
        "--disk",
        "root=1G",
        "--network",
        "none",
        "--run-strategy",
        "manual",
        "--agent",
        "on",
    ]))
    .unwrap();
    let report = lab.cli(&["vm", "compatibility", "arm"]);
    let option = &report["checks"][0];
    assert_eq!(option["backend"], "qemu");
    assert_eq!(option["state"], "blocked", "{option}");
    assert!(option["reasons"].to_string().contains("agent"), "{option}");
    super::markers::refused(
        &lab,
        &["vm", "switch-backend", "arm", "--to", "qemu", "--reset-efi"],
        "agent",
    );
    assert_eq!(
        check(&lab, &vm, "vz").metadata.resource_version,
        vm.metadata.resource_version
    );
    lab.cli(&["vm", "delete", "arm"]);
}

#[test]
#[ignore = "e2e; shows vm.compatibility vm.switch-backend on vz-arm64>hvf-arm64 hvf-arm64>vz-arm64; refuses vm.switch-backend on vz-arm64>hvf-arm64 hvf-arm64>vz-arm64"]
fn alpine_switches_from_vz_to_hvf_and_back() {
    round_trip("vz", FirstSwitch::Complete);
}

#[test]
#[ignore = "e2e; shows vm.compatibility vm.switch-backend on vz-arm64>hvf-arm64 hvf-arm64>vz-arm64; refuses vm.switch-backend on vz-arm64>hvf-arm64 hvf-arm64>vz-arm64"]
fn interrupted_switch_to_vz_recovers_under_launchd() {
    round_trip("qemu", FirstSwitch::Interrupt);
}

#[test]
#[ignore = "e2e; shows vm.compatibility vm.switch-backend on vz-arm64>hvf-arm64 hvf-arm64>vz-arm64; refuses vm.switch-backend on vz-arm64>hvf-arm64 hvf-arm64>vz-arm64"]
fn pending_switch_to_hvf_recovers_under_launchd() {
    round_trip("vz", FirstSwitch::Pending);
}
