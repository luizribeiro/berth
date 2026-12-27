use super::markers::{Guest, marker, refused};
use super::*;
use roost_api::{VmSnapshot, VmSnapshots};
use roost_types::{GiB, Incarnation};

fn require_apfs(lab: &Lab) {
    let usage = ok(run(lab.command("/bin/df").arg("-P").arg(&lab.home), None));
    let device = usage
        .lines()
        .last()
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    let mounts = ok(run(lab.command("/sbin/mount").args(["-t", "apfs"]), None));
    assert!(
        mounts
            .lines()
            .any(|line| line.starts_with(&format!("{device} on "))),
        "snapshot tests require an APFS lab"
    );
}

fn snapshots(guest: &Guest<'_>) -> Vec<VmSnapshot> {
    let report: VmSnapshots =
        serde_json::from_value(guest.lab.cli(&["vm", "snapshot", "list", &guest.uid])).unwrap();
    assert_eq!(report.vm.to_string(), guest.uid);
    report.snapshots
}

fn boot(guest: &Guest<'_>, prior: Option<&str>, save: Option<&str>) -> Incarnation {
    let run = guest.boot_shell();
    if save.is_some() {
        let listed = snapshots(guest);
        let args: &[&str] = if prior.is_some() {
            &["vm", "snapshot", "restore", &guest.uid, "saved", "--yes"]
        } else {
            &["vm", "snapshot", "create", &guest.uid, "running"]
        };
        refused(guest.lab, args, "stop the VM");
        assert_eq!(snapshots(guest), listed);
    }
    guest.markers(prior, save);
    guest.verify_running(run);
    guest.stop();
    run
}

fn saved_volume(state: &Path, kind: &str, checksum: &str) -> PathBuf {
    // The journal detaches the snapshot from the VM once both copies exist.
    let expected = format!("v = 1\npurpose = \"{kind}\"\nformat = \"raw\"\n");
    let mut matches = fs::read_dir(state.join("pools/default/volumes"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|p| {
            p.extension().is_some_and(|ext| ext == "toml")
                && read_owned(p, 64 << 10) == expected.as_bytes()
        });
    let path = matches.next().unwrap().with_extension("");
    assert!(matches.next().is_none());
    assert_eq!(
        digest(&owned_file(&path, false)),
        checksum,
        "saved {kind} changed with the VM"
    );
    path
}

fn rollback(backend: &str) {
    let lab = Lab::new("snapshot");
    require_apfs(&lab);
    lab.up(backend);
    assert!(lab.loaded(&lab.state.join("node.plist")).is_some());
    let guest = Guest::blank(&lab, backend, false);
    let uid = &guest.uid;
    let machine = guest.stopped();
    seed_efi(&lab.state, uid, &fixture("guest.raw"), false);

    let before = marker();
    let after = marker();
    let first = boot(&guest, None, Some(&before));
    let identity = guest.identity();
    let runner = lab.job(&guest.directory().join("runner.plist"));
    let original = storage(&lab.state, uid, backend);
    lab.cli(&["vm", "snapshot", "create", uid, "saved"]);
    let saved = snapshots(&guest);
    assert_eq!(saved.len(), 1);
    assert!(saved[0].ready);
    assert_eq!(saved[0].name.to_string(), "saved");
    assert_eq!(saved[0].backend, backend);
    assert_eq!(saved[0].size, GiB(1));

    let second = boot(&guest, Some(&before), Some(&after));
    assert_eq!(guest.identity(), identity);
    let active = storage(&lab.state, uid, backend);
    let mut retired = Vec::new();
    for (kind, (name, checksum)) in &original {
        assert_eq!(active[kind].0, *name);
        assert_ne!(active[kind].1, *checksum);
        let copy = saved_volume(&lab.state, kind, checksum);
        retired.extend([copy.with_file_name(name), copy]);
    }
    lab.cli(&["vm", "snapshot", "restore", uid, "saved", "--yes"]);
    assert_eq!(snapshots(&guest), saved);
    assert_vm_identity(&machine, &guest.stopped());
    lab.cli(&["vm", "snapshot", "delete", uid, "saved", "--yes"]);
    assert!(snapshots(&guest).is_empty());
    let restored = storage(&lab.state, uid, backend);
    for (kind, (name, checksum)) in original {
        assert_ne!(restored[&kind].0, name);
        assert_eq!(restored[&kind].1, checksum);
    }
    for path in retired {
        assert!(!path.try_exists().unwrap(), "retired volume {path:?}");
        assert!(!path.with_extension("toml").try_exists().unwrap());
    }
    let third = boot(&guest, Some(&before), None);
    assert!(first != second && second != third && first != third);
    assert_eq!(guest.identity(), identity);

    refused(
        &lab,
        &["vm", "set", uid, "--autostart", "on"],
        "nothing can start with the host",
    );
    assert!(!guest.directory().join("autostart").try_exists().unwrap());
    assert!(!guest.stopped().spec.autostart.enabled.unwrap_or(false));
    guest.delete(false);
    lab.wait_unloaded(&runner);
}

#[test]
#[ignore = "e2e"]
fn guest_vz_restores_disk_and_efi() {
    rollback("vz");
}

#[test]
#[ignore = "e2e"]
fn guest_hvf_restores_disk_and_efi() {
    rollback("qemu");
}
