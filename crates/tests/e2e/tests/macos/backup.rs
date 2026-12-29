use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

use roost_api::{Backup, BackupOrigin, List};
use roost_types::{ARM_VIRT_FLASH_BANK_BYTES, VZ_EFI_VARIABLE_STORE_BYTES};

use super::markers::{Guest, marker, refused};
use super::*;

fn register(lab: &Lab, sheet: &Path) {
    let mut cmd = lab.command(bin("roost"));
    cmd.args(["backup", "init", "--file"]).arg(sheet);
    let prompt = run(&mut cmd, Some(""));
    assert!(!prompt.status.success());
    assert!(String::from_utf8_lossy(&prompt.stderr).contains("nobody confirmed"));
    assert_eq!(
        owned_file(sheet, false).metadata().unwrap().mode() & 0o7777,
        0o600
    );
    let bytes = read_owned(sheet, 64 << 10);
    let answer = confirmation(std::str::from_utf8(&bytes).unwrap());
    let result = run(&mut cmd, Some(&format!("{answer}\n")));
    assert!(result.status.success(), "recovery key registration failed");
    for output in [&prompt, &result] {
        for data in [&output.stderr, &output.stdout] {
            assert!(!String::from_utf8_lossy(data).contains("AGE-SECRET-KEY"));
        }
    }
}

fn envelopes(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            envelopes(&entry.path(), found);
        } else if entry.file_name() == "key.age" {
            found.push(entry.path());
        }
    }
}

fn verify_archive(guest: &Guest<'_>, vault: &Path, key: &str) -> String {
    let [backup]: [Backup; 1] = catalog(guest).try_into().unwrap();
    assert_eq!(backup.vm.to_string(), guest.uid);
    assert_eq!(backup.root.to_string(), "proof");
    assert!(backup.problem.is_none() && backup.left_out.is_empty());
    assert_eq!(backup.made_by, backup.node);
    assert_eq!(backup.origin, BackupOrigin::Member);
    assert_eq!(json!(backup.disks), json!({"root":1<<30}));

    let mut paths = Vec::new();
    envelopes(vault, &mut paths);
    let [envelope]: [PathBuf; 1] = paths.try_into().unwrap();
    let magic = b"age-encryption.org/v1";
    let mut header = [0; 21];
    owned_file(&envelope, false)
        .read_exact(&mut header)
        .unwrap();
    assert_eq!(&header, magic);
    let series = envelope
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap();
    let id = backup.id.to_string();
    let opened = guest
        .lab
        .cli(&["backup", "open", vault.to_str().unwrap(), &id, "--key", key]);
    let signed = &opened["manifest"];
    assert_eq!(signed["backup"], id);
    assert_eq!(signed["vm"], guest.uid);
    assert_eq!(signed["node"], json!(backup.made_by));
    assert_eq!(signed["series"]["id"], series);
    let (layout, size) = match guest.backend {
        "vz" => ("uefi.vz-efi", VZ_EFI_VARIABLE_STORE_BYTES),
        "qemu" => ("uefi.arm-virt-pflash", ARM_VIRT_FLASH_BANK_BYTES),
        _ => panic!("unexpected backend"),
    };
    assert_eq!(
        signed["disks"],
        json!({"root":{"size":1<<30},(layout):{"size":size}})
    );
    assert_eq!(signed["leftOut"], json!([]));
    let files = signed["files"].as_object().unwrap();
    assert_eq!(files.len(), 3);
    for name in ["root.list", "vm.json.age", &format!("{layout}.list")] {
        assert!(files.contains_key(name));
    }
    id
}

fn alone(lab: &Lab, binary: &str) -> PathBuf {
    // Archive helpers are discovered next to the invoking executable.
    let path = lab.home.join(binary);
    fs::copy(bin(binary), &path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

pub(super) fn without_proxy_worker(lab: &mut Lab) {
    let proxy = alone(lab, "roost-vmm-proxy");
    install::replace_bundle(lab, "vmm-proxy", &proxy);
}

fn offers(lab: &Lab, first: &str, second: &str) {
    assert!(lab.loaded(&lab.state.join("node.plist")).is_some());
    let nodes = lab.cli(&["node", "list"]);
    assert_eq!(nodes["items"].as_array().unwrap().len(), 1);
    let status = &nodes["items"][0]["status"];
    assert_eq!(status["isolation"], "user");
    assert_eq!(status["path"], "local");
    let actual: Vec<_> = status["offers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["backend"].as_str().unwrap())
        .collect();
    assert_eq!(actual, [first, second]);
}

fn catalog(guest: &Guest<'_>) -> Vec<Backup> {
    let list: List<Backup> =
        serde_json::from_value(guest.lab.cli(&["backup", "list", &guest.uid])).unwrap();
    assert!(list.unreachable.is_empty());
    list.items
}

fn untouched(guest: &Guest<'_>, vault: &Path) {
    assert!(catalog(guest).is_empty());
    assert!(fs::read_dir(vault).unwrap().next().is_none());
}

fn unsupported(guest: &Guest<'_>, vault: &Path, reason: &str) {
    let prior = guest.stopped();
    refused(
        guest.lab,
        &["vm", "backup", &guest.uid, "--same-disk"],
        reason,
    );
    untouched(guest, vault);
    let after = guest.stopped();
    assert_eq!(after.status.incarnation, prior.status.incarnation);
    assert_eq!(after.status.last_stop, prior.status.last_stop);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Setup {
    Seed,
    Install,
    MissingDaemon,
    MissingProxy,
}

fn backup(backend: &str, setup: Setup) {
    let mut lab = Lab::new("backup");
    let pin = (setup == Setup::Install).then(|| install::prepare(&mut lab, "guest.raw"));
    if setup == Setup::MissingProxy {
        without_proxy_worker(&mut lab);
    }
    let vault = lab.home.join("vault");
    fs::DirBuilder::new().mode(0o700).create(&vault).unwrap();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&lab.state)
        .unwrap();
    let path = json!(vault.canonicalize().unwrap());
    fs::write(
        lab.state.join("node.toml"),
        format!("backupRoots.proof.path = {path}\n"),
    )
    .unwrap();
    let other = if backend == "vz" { "qemu" } else { "vz" };
    let order = format!("{backend},{other}");
    if setup == Setup::MissingDaemon {
        let daemon = alone(&lab, "roostd");
        ok(run(
            lab.command(daemon)
                .args(["user", "up", "--backend", &order]),
            None,
        ));
    } else {
        lab.up(&order);
    }
    offers(&lab, backend, other);
    let private = tempfile::tempdir_in(&lab.home).unwrap();
    let sheet = private.path().join("sheet");
    register(&lab, &sheet);
    let key = sheet.to_str().unwrap();
    let missing = matches!(setup, Setup::MissingDaemon | Setup::MissingProxy);
    if backend == "vz" && !missing {
        let direct = Guest::blank(&lab, backend, true);
        unsupported(&direct, &vault, "macOS backup requires ARM64 UEFI");
        direct.delete(true);
    }
    let source = if let Some(expected) = pin {
        install::install(&lab, backend, &expected, |attached| {
            unsupported(attached, &vault, "macOS backup requires VM-owned raw disks")
        })
    } else {
        Guest::blank(&lab, backend, false)
    };
    let uid = source.uid.as_str();
    let take = ["vm", "backup", uid, "--to", "proof", "--same-disk"];
    if missing {
        let before = storage(&lab.state, uid, backend);
        refused(&lab, &take, "macOS backup requires both archive helpers");
        assert_eq!(storage(&lab.state, uid, backend), before);
        let after = source.stopped();
        assert!(after.status.incarnation.is_none() && after.status.last_stop.is_none());
        assert!(fs::read_dir(&vault).unwrap().next().is_none());
        source.delete(true);
        return;
    }
    if setup == Setup::Seed {
        seed_efi(&lab.state, uid, &fixture("guest.raw"), false);
    }
    let token = marker();
    let run = source.boot_shell();
    refused(
        &lab,
        &["vm", "backup", uid, "--stop", "--same-disk"],
        "stop the VM before a macOS backup",
    );
    source.verify_running(run);
    untouched(&source, &vault);
    source.markers(None, Some(&token));
    source.stop();
    let identity = source.identity();
    let original = storage(&lab.state, uid, backend);
    let stopped = source.stopped();
    let unchanged = || {
        let current = source.stopped();
        assert_vm_identity(&stopped, &current);
        assert_eq!(current.status.incarnation, stopped.status.incarnation);
        assert_eq!(current.status.last_stop, stopped.status.last_stop);
        assert_eq!(storage(&lab.state, uid, backend), original);
        assert_eq!(source.identity(), identity);
    };
    refused(
        &lab,
        &["vm", "backup", uid, "--to", "proof"],
        "could share physical storage on this Mac",
    );
    untouched(&source, &vault);
    unchanged();
    lab.cli(&take);
    unchanged();
    let id = verify_archive(&source, &vault, key);
    let restore = &["vm", "restore", uid, "--backup", &id, "--key", key][..];
    refused(
        &lab,
        &[restore, &["--over", "--yes"]].concat(),
        "macOS restore requires --as",
    );
    unchanged();

    lab.cleanup(true);
    lab.up(&format!("{other},{backend}"));
    offers(&lab, other, backend);
    let beside = [
        restore,
        &["--as", "copy", "--network", "none", "--agent", "off"],
    ]
    .concat();
    for choice in [&[][..], &["--backend", other]] {
        refused(&lab, &[&beside[..], choice].concat(), "backup EFI format");
        assert_eq!(
            lab.cli(&["vm", "list"])["items"].as_array().unwrap().len(),
            1
        );
        unchanged();
    }
    let restored = lab.cli(&[&beside[..], &["--backend", backend]].concat());
    let copy = Guest::fresh(&lab, backend, &restored);
    assert_ne!(copy.uid, source.uid);
    assert_ne!(copy.serial, source.serial);
    let vm = lab.cli(&["vm", "show", &copy.uid]);
    let placement = &vm["spec"]["placement"];
    assert_eq!(placement["require"]["backend"], backend);
    assert!(placement["prefer"]["backend"].is_null());
    offers(&lab, other, backend);
    let copies = storage(&lab.state, &copy.uid, backend);
    for (kind, (volume, checksum)) in &original {
        assert_ne!(copies[kind].0, *volume);
        assert_eq!(copies[kind].1, *checksum);
    }
    let run = copy.boot_shell();
    copy.markers(Some(&token), None);
    copy.verify_running(run);
    copy.stop();
    assert_ne!(identity, copy.identity());
    unchanged();
    copy.delete(true);
    source.delete(true);
}

#[test]
#[ignore = "e2e; shows backup.init vm.backup backup.list backup.open backup.open.directory backup.restore on vz-arm64; refuses vm.backup vm.restore on vz-arm64"]
fn guest_vz_encrypted_restore() {
    backup("vz", Setup::Seed);
}

#[test]
#[ignore = "e2e; shows backup.init vm.backup backup.list backup.open backup.open.directory backup.restore on hvf-arm64; refuses vm.backup vm.restore on hvf-arm64"]
fn guest_hvf_encrypted_restore() {
    backup("qemu", Setup::Seed);
}

#[test]
#[ignore = "e2e; shows backup.init vm.backup backup.list backup.open backup.open.directory backup.restore on vz-arm64; refuses vm.backup vm.restore on vz-arm64"]
fn guest_vz_installed_encrypted_restore() {
    backup("vz", Setup::Install);
}

#[test]
#[ignore = "e2e; shows backup.init vm.backup backup.list backup.open backup.open.directory backup.restore on hvf-arm64; refuses vm.backup vm.restore on hvf-arm64"]
fn guest_hvf_installed_encrypted_restore() {
    backup("qemu", Setup::Install);
}

#[test]
#[ignore = "e2e; refuses vm.backup on vz-arm64 when host-only"]
fn guest_vz_missing_daemon_worker() {
    backup("vz", Setup::MissingDaemon);
}

#[test]
#[ignore = "e2e; refuses vm.backup on vz-arm64 when host-only"]
fn guest_vz_missing_proxy_worker() {
    backup("vz", Setup::MissingProxy);
}

#[test]
#[ignore = "e2e; refuses vm.backup on hvf-arm64 when host-only"]
fn guest_hvf_missing_daemon_worker() {
    backup("qemu", Setup::MissingDaemon);
}

#[test]
#[ignore = "e2e; refuses vm.backup on hvf-arm64 when host-only"]
fn guest_hvf_missing_proxy_worker() {
    backup("qemu", Setup::MissingProxy);
}
