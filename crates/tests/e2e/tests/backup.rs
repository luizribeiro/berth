//! Backups that outlive their VM, their node, and a roostd that is killed while it makes them.
//!
//! The tests named `guest_*` boot real guests.
//! fixtures: roost-guest-image
#![allow(clippy::unwrap_used)]

mod common;

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

use rand::Rng as _;
use roost_api::{Backup, List, OpState, Operation, Vm, Volume};
use roost_e2e::{Instance, Target, fixture};
use roost_spec::VmPhase;
use serde_json::json;
use tokio::{
    process::Command,
    time::{Instant, sleep},
};

use common::{fails, ok, read, settled, spec_file};

const PATIENCE: Duration = Duration::from_secs(120);
const MIB: usize = 1 << 20;
/// How much of the disk anybody has written to.
const CONTENT: usize = 6 * MIB;
/// The tests keep the backups on the disk that the VMs are on, which roost wants to hear.
const BACK_UP: [&str; 5] = ["vm", "backup", "web", "--stop", "--same-disk"];

/// The directory goes with the first instance that keeps its backups there.
fn store_of(node: &Instance) -> PathBuf {
    node.state_dir().with_file_name("usb")
}

async fn keep_backups_in(node: &mut Instance, store: &Path) {
    fs::create_dir_all(store).unwrap();
    let line = format!("backupRoots.usb.path = {store:?}");
    node.configure(&line).unwrap();
    restart_with(node, "").await;
}

async fn restart_with(node: &mut Instance, failpoints: &str) {
    node.stop_daemon().await.unwrap();
    node.set_failpoints(failpoints);
    node.start_daemon().await.unwrap();
}

/// Kills the daemon at this point of an operation, and starts it again.
async fn die_at(node: &mut Instance, point: &str, args: &[&str]) {
    let phase = quiet(node).await[0].status.phase;
    restart_with(node, &format!("{point}=abort")).await;
    // A VM that is pretended ends with the daemon, and the next one starts it.
    settled(node, "web", phase).await;
    // The answer may come before the end or not at all.
    let args = [args, &["--no-wait"]].concat();
    let answer = node.roost(&args).await.unwrap();
    let revived = node.revive().await;
    assert!(revived.is_ok(), "{point}: {answer:?}");
}

/// Makes a recovery key as a person does, and returns the file with it.
async fn make_key(node: &Instance) -> String {
    let sheet = node.state_dir().with_file_name("sheet");
    let file = sheet.to_str().unwrap();
    let init = ["backup", "init", "--file", file];
    let nobody = fails(node, &init, 1).await;
    assert!(nobody.contains("nobody confirmed"), "{nobody}");
    let text = fs::read_to_string(&sheet).unwrap();
    let end = roost_e2e::confirmation(&text);
    let made = node.roost_answered(&init, end).await.unwrap();
    let stderr = String::from_utf8(made.stderr).unwrap();
    assert!(made.status.success(), "{stderr}");
    // The key is for the file alone.
    let told = String::from_utf8(made.stdout).unwrap() + &stderr;
    assert!(!told.contains("AGE-SECRET-KEY"), "{told}");
    file.to_owned()
}

async fn backups(node: &Instance) -> Vec<Backup> {
    let list: List<Backup> = read(node, &["backup", "list"]).await;
    assert_eq!(list.unreachable, []);
    for backup in &list.items {
        assert_eq!(backup.problem, None);
    }
    list.items
}

/// A VM with a disk that has this content at its beginning.
async fn make_web(node: &Instance) -> Vec<u8> {
    let mut content = vec![0; CONTENT];
    rand::rng().fill_bytes(&mut content);
    let image = node.state_dir().join("image.raw");
    fs::write(&image, &content).unwrap();
    let import = ["image", "import", "data", image.to_str().unwrap()];
    ok(node, &[&import[..], &["--format", "raw"]].concat()).await;
    let spec = json!({
        "memory": { "mib": 256 },
        "disks": {
            "root": { "source": { "image": "data" }, "size": 1, "bootOrder": 1 },
            "data": { "source": "blank", "size": 1 },
        },
        "runStrategy": "always",
        "protected": false,
    });
    let file = spec_file(node, "web", &spec);
    ok(node, &["vm", "create", "web", "--file", &file]).await;
    content
}

/// The disk as somebody gets it who has the directory, the key and no roost.
async fn without_roost(node: &Instance, store: &Path, backup: &Backup, sheet: &str) -> Vec<u8> {
    let id = backup.id.to_string();
    let open = [
        "backup",
        "open",
        store.to_str().unwrap(),
        &id,
        "--key",
        sheet,
    ];
    let shown = node.roost(&open).await.unwrap().stderr;
    let shown = String::from_utf8(shown).unwrap();
    let command = shown.lines().find(|line| line.ends_with(" root root.raw"));
    let command = command.unwrap_or_else(|| panic!("{shown}"));
    let here = tempfile::Builder::new()
        .prefix("roost-test-")
        .tempdir()
        .unwrap();
    let helper = node.roost(&["backup", "helper"]).await.unwrap();
    assert!(helper.status.success());
    fs::write(here.path().join("restore.sh"), helper.stdout).unwrap();
    let arguments = command
        .trim()
        .strip_prefix("roost backup helper | sh -s -- KEYFILE ")
        .unwrap();
    let ran = Command::new("sh")
        .args([
            "-c",
            &format!(r#"sh ./restore.sh "$1" {arguments}"#),
            "sh",
            sheet,
        ])
        .current_dir(here.path())
        .output()
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success(), "{command}: {stderr}");
    let mut disk = fs::File::open(here.path().join("root.raw")).unwrap();
    assert_eq!(disk.metadata().unwrap().len(), 1 << 30);
    let mut start = vec![0; CONTENT + MIB];
    disk.read_exact(&mut start).unwrap();
    start
}

fn is_content(disk: &[u8], content: &[u8]) -> bool {
    let (start, rest) = disk.split_at(content.len());
    start == content && rest.iter().all(|byte| *byte == 0)
}

/// Waits until nothing works on any VM.
async fn quiet(node: &Instance) -> Vec<Vm> {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let list: List<Vm> = read(node, &["vm", "list"]).await;
        if list.items.iter().all(|vm| vm.status.lock.is_none()) {
            return list.items;
        }
        assert!(Instant::now() < deadline, "{:?}", list.items);
        sleep(Duration::from_millis(50)).await;
    }
}

async fn leaves_nothing(node: Instance) {
    let volumes: List<Volume> = read(&node, &["volume", "list"]).await;
    for volume in volumes.items {
        ok(&node, &["volume", "delete", volume.metadata.name.as_str()]).await;
    }
    for vm in quiet(&node).await {
        let set = ["vm", "set", vm.metadata.name.as_str(), "--protected", "off"];
        ok(&node, &set).await;
        ok(
            &node,
            &["vm", "delete", vm.metadata.name.as_str(), "--force"],
        )
        .await;
    }
    common::leaves_nothing(node).await;
}

#[tokio::test]
#[ignore = "e2e; shows backup.init backup.archive backup.open backup.open.directory backup.helper vm.backup backup.restore on fake-x86_64; refuses vm.backup backup.restore backup.delete on fake-x86_64"]
async fn a_disk_comes_back_with_roost_and_without_it() {
    let mut node = Target::Fake.node("attic").await.unwrap();
    let store = store_of(&node);
    keep_backups_in(&mut node, &store).await;
    let content = make_web(&node).await;
    let refused = fails(&node, &BACK_UP, 1).await;
    assert!(refused.contains("roost backup init"), "{refused}");
    let sheet = make_key(&node).await;
    let refused = fails(&node, &BACK_UP[..4], 1).await;
    assert!(refused.contains("--same-disk"), "{refused}");
    let first: Backup = read(&node, &BACK_UP).await;
    settled(&node, "web", VmPhase::Running).await;
    let disk = without_roost(&node, &store, &first, &sheet).await;
    assert!(is_content(&disk, &content));
    let too_early = fails(&node, &["backup", "delete", &first.id.to_string()], 1).await;
    assert!(too_early.contains("another 14 days"), "{too_early}");

    let restore = ["vm", "restore", "web", "--as", "copy", "--key", &sheet];
    let copy: Vm = read(&node, &restore).await;
    assert_eq!(copy.status.phase, VmPhase::Stopped);
    let back_up: Backup = read(&node, &["vm", "backup", "copy", "--same-disk"]).await;
    let disk = without_roost(&node, &store, &back_up, &sheet).await;
    assert!(is_content(&disk, &content));

    // Whoever changes a byte is noticed, whichever of the ways he takes.
    let mut pieces = Vec::new();
    files_below(&store, &mut pieces);
    pieces.retain(|file| file.components().any(|part| part.as_os_str() == "chunks"));
    for piece in &pieces {
        let mut bytes = fs::read(piece).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 1;
        fs::write(piece, bytes).unwrap();
    }
    let restore = ["vm", "restore", "web", "--as", "broken", "--key", &sheet];
    let damaged = fails(&node, &restore, 1).await;
    assert!(damaged.contains("other content"), "{damaged}");
    assert_eq!(quiet(&node).await.len(), 2);
    leaves_nothing(node).await;
}

fn files_below(directory: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files_below(&path, found);
        } else {
            found.push(path);
        }
    }
}

#[tokio::test]
#[ignore = "e2e; shows vm.backup backup.list on fake-x86_64"]
async fn a_backup_and_its_vm_survive_roostd_at_every_step() {
    let mut node = Target::Fake.node("attic").await.unwrap();
    let store = store_of(&node);
    keep_backups_in(&mut node, &store).await;
    make_web(&node).await;
    make_key(&node).await;
    for point in ["stop", "read", "start", "check"] {
        die_at(&mut node, &format!("backup.after_{point}"), &BACK_UP).await;
        settled(&node, "web", VmPhase::Running).await;
        let before = backups(&node).await;
        ok(&node, &BACK_UP).await;
        assert_eq!(backups(&node).await.len(), before.len() + 1, "{point}");
    }
    leaves_nothing(node).await;
}

#[tokio::test]
#[ignore = "e2e; shows vm.restore backup.restore on fake-x86_64"]
async fn a_restore_happens_as_a_whole_or_not_at_all() {
    let mut node = Target::Fake.node("attic").await.unwrap();
    let store = store_of(&node);
    keep_backups_in(&mut node, &store).await;
    make_web(&node).await;
    let sheet = make_key(&node).await;
    ok(&node, &BACK_UP).await;
    ok(&node, &["vm", "stop", "web", "--force"]).await;
    let volumes = |node: &Instance| {
        let mut files = Vec::new();
        files_below(&node.state_dir().join("pools"), &mut files);
        files.len()
    };
    let before = volumes(&node);
    let beside = ["vm", "restore", "web", "--as", "copy", "--key", &sheet];
    for point in ["volumes", "write", "apply"] {
        die_at(&mut node, &format!("restore.after_{point}"), &beside).await;
        if quiet(&node).await.len() == 1 {
            ok(&node, &beside).await;
        }
        ok(&node, &["vm", "start", "copy"]).await;
        ok(&node, &["vm", "delete", "copy", "--force"]).await;
        assert_eq!(volumes(&node), before, "{point}");
    }
    let over = ["vm", "restore", "web", "--over", "--yes", "--key", &sheet];
    for point in ["volumes", "write", "apply", "keep"] {
        die_at(&mut node, &format!("restore.after_{point}"), &over).await;
        quiet(&node).await;
        ok(&node, &["vm", "start", "web"]).await;
        settled(&node, "web", VmPhase::Running).await;
        ok(&node, &["vm", "stop", "web", "--force"]).await;
        ok(&node, &over).await;
    }
    leaves_nothing(node).await;
}

/// The other node has the directory, as after somebody has carried the disk over.
#[tokio::test]
#[ignore = "e2e; shows backup.restore on fake-x86_64>fake-x86_64; refuses backup.restore on fake-x86_64>fake-x86_64"]
async fn a_vm_comes_back_on_another_node_when_its_own_is_gone() {
    let (mut home, mut attic) = (
        Target::Fake.node("home").await.unwrap(),
        Target::Fake.node("attic").await.unwrap(),
    );
    let store = store_of(&home);
    home.add_node(&attic).await.unwrap();
    keep_backups_in(&mut attic, &store).await;
    let web: Vm = {
        make_web(&attic).await;
        read(&attic, &["vm", "show", "web"]).await
    };
    let sheet = make_key(&home).await;
    ok(&home, &BACK_UP).await;
    attic.kill_daemon().await.unwrap();

    keep_backups_in(&mut home, &store).await;
    let restore = ["vm", "restore", "web", "--as", "web", "--key", &sheet];
    let refused = fails(&home, &restore, 2).await;
    assert!(refused.contains("--on"), "{refused}");
    ok(&home, &["node", "remove", "attic"]).await;
    let restore = [&restore[..], &["--on", "home"]].concat();
    let back: Vm = read(&home, &restore).await;
    assert_eq!(back.metadata.name, web.metadata.name);
    assert_ne!(back.metadata.id, web.metadata.id);
    assert_eq!(back.status.phase, VmPhase::Stopped);
    assert_eq!(back.status.disks.len(), web.status.disks.len());
    for (new, old) in back.status.disks.iter().zip(&web.status.disks) {
        assert_eq!(new.name, old.name);
        assert_eq!(new.size, old.size);
        assert_ne!(new.serial, old.serial);
    }
    ok(&home, &["vm", "start", "web"]).await;
    leaves_nothing(home).await;
}

async fn inside(node: &Instance, vm: &str, script: &str) -> String {
    let deadline = Instant::now() + PATIENCE;
    let exec = ["vm", "exec", vm, "--", "sh", "-ec", script];
    loop {
        let output = node.roost(&exec).await.unwrap();
        if output.status.success() {
            return String::from_utf8(output.stdout).unwrap();
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(Instant::now() < deadline, "{script}: {stderr}");
        sleep(Duration::from_millis(500)).await;
    }
}

#[tokio::test]
#[ignore = "e2e; shows vm.backup vm.restore backup.restore backup.archive op.list on kvm-x86_64"]
async fn guest_comes_back_as_it_was() {
    let mut node = Target::Qemu.node("attic").await.unwrap();
    let store = store_of(&node);
    keep_backups_in(&mut node, &store).await;
    let sheet = make_key(&node).await;
    let file = fixture("roost-guest-image");
    let import = ["image", "import", "guest", file.to_str().unwrap()];
    ok(&node, &[&import[..], &["--format", "qcow2"]].concat()).await;
    let options = ["--image", "guest", "--memory", "1G", "--protected", "off"];
    ok(&node, &[&["vm", "create", "web"][..], &options].concat()).await;
    let boot_id = "cat /proc/sys/kernel/random/boot_id";
    let first_boot = inside(&node, "web", boot_id).await;
    let write = "head -c 20000000 /dev/urandom > /root/data; sha256sum /root/data > /root/sum; \
                 echo first > /root/note; sync; cat /etc/machine-id";
    let machine = inside(&node, "web", write).await;
    let first: Backup = read(&node, &BACK_UP).await;
    assert_ne!(inside(&node, "web", boot_id).await, first_boot);
    inside(&node, "web", "echo second > /root/note; sync").await;

    // roostd ends while the disks are read.
    ok(&node, &[&BACK_UP[..], &["--no-wait"]].concat()).await;
    let deadline = Instant::now() + PATIENCE;
    loop {
        let list: List<Operation> = read(&node, &["op", "list"]).await;
        let mut running = list.items.iter().filter(|op| op.state == OpState::Running);
        let step = running.next().and_then(|op| op.steps.last());
        if step.is_some_and(|step| step.name == "read") {
            break;
        }
        assert!(Instant::now() < deadline, "{list:?}");
        sleep(Duration::from_millis(20)).await;
    }
    node.kill_daemon().await.unwrap();
    node.start_daemon().await.unwrap();
    settled(&node, "web", VmPhase::Running).await;
    assert_eq!(inside(&node, "web", "cat /root/note").await, "second\n");

    let id = first.id.to_string();
    let from = ["--backup", &id, "--key", &sheet];
    let beside = ["vm", "restore", "web", "--as", "before"];
    ok(&node, &[&beside[..], &from].concat()).await;
    ok(&node, &["vm", "start", "before"]).await;
    let whole = "sha256sum --quiet --check /root/sum; cat /root/note /etc/machine-id";
    let expected = format!("first\n{machine}");
    assert_eq!(inside(&node, "before", whole).await, expected);
    ok(&node, &["vm", "delete", "before"]).await;

    ok(&node, &["vm", "stop", "web"]).await;
    let over = ["vm", "restore", "web", "--over", "--yes"];
    ok(&node, &[&over[..], &from].concat()).await;
    ok(&node, &["vm", "start", "web"]).await;
    assert_eq!(inside(&node, "web", whole).await, expected);
    leaves_nothing(node).await;
}
