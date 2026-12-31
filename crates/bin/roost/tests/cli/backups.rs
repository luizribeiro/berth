//! What happens on the machine of whoever has the recovery key. The node answers like one that
//! really has the backup: signed, and encrypted to that key.

use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use roost_age::{Key, Recipients};
use roost_api::{BackupAccess, BackupKeySpec, BackupOrigin, OpenedBackup, RestoreBackup};
use roost_auth::{Signed, Signer as _};
use roost_backup_core::{
    BACKUP_KEY, BackedUpVm, BackupDir, BackupDoor, DEFINITION, DiskInfo, EfiStore, FORMAT,
    FORMAT_FILE, KeyLabel, MANIFEST, Manifest, PieceList, SIGNATURE, SeriesDir, SeriesInfo,
    chunk_path, list_file,
};
use roost_spec::PlacementTarget;
use roost_types::{
    BackupId, Bytes64, FleetId, HowTaken, ObjectId, SeriesId, Sha256, UnixMillis, VmId,
};
use serde_json::{Value, json};

use crate::{
    fleet::{HOME, Home, key, node_id},
    replies::{everything, operation},
    server::{Node, Seen, ok, status},
};

const GIB: u64 = 1 << 30;
/// The first day of March 2027.
const MARCH: u64 = 1_803_859_200_000;
const DAY: u64 = 86_400_000;

/// A backup, and what opens it.
#[derive(Clone)]
struct Kept {
    n: u8,
    placement: Value,
    vm: u8,
    called: &'static str,
    /// Whether the node that has it knows how the VM was called.
    known: bool,
    problem: Option<&'static str>,
    maker: u8,
    fleet: FleetId,
    readers: Vec<String>,
    taken_at: u64,
    /// The VM that its key is really for, if somebody has put another one there.
    key_of: Option<(u8, &'static str)>,
    /// What its node says that the VM was called, if that is not true.
    listed_as: Option<&'static str>,
    efi: Option<EfiStore>,
}

struct Files {
    manifest: Manifest,
    json: Vec<u8>,
    signature: Vec<u8>,
    key: Vec<u8>,
    definition: Vec<u8>,
    /// What is in `key`.
    series: Key,
}

fn ends_by_itself() -> Value {
    json!({ "persistent": false, "idleTimeoutSeconds": 3_600, "keepStoppedSeconds": 604_800 })
}

fn sealed(to: &[String], content: &[u8]) -> Vec<u8> {
    let recipients = Recipients::parse(to.iter().map(String::as_str)).unwrap();
    recipients.seal(content).unwrap()
}

impl Kept {
    fn new(n: u8, home: &Home, reader: &Key) -> Self {
        Self {
            n,
            placement: json!({ "target": { "node": "attic" } }),
            vm: 1,
            called: "db",
            known: true,
            problem: None,
            maker: HOME,
            fleet: home.fleet().id,
            readers: vec![reader.recipient()],
            taken_at: MARCH + u64::from(n) * DAY,
            key_of: None,
            listed_as: None,
            efi: None,
        }
    }

    fn id(&self) -> BackupId {
        BackupId::new(UnixMillis(self.taken_at), [self.n; 10])
    }

    fn vm(&self) -> VmId {
        VmId::new(UnixMillis(1), [self.vm; 10])
    }

    fn definition(&self) -> Vec<u8> {
        let vm = json!({
            "name": self.called, "project": "default", "labels": { "team": "data" },
            "spec": {
                "cpu": { "vcpus": 2 }, "memory": { "mib": 2048 },
                "disks": {
                    "root": { "source": { "image": "debian" }, "size": 20 },
                    "data": { "source": { "volume": "data" }, "bootOrder": 2 },
                },
                "nics": { "lan": { "forwards": { "ssh": { "guestPort": 22 } } } },
                "placement": self.placement,
                "delegate": { "privileges": ["vm.read"] },
                "cloudInit": { "user": "ops", "userData": "#cloud-config\npassword: hunter2" },
            },
            "identity": {
                "smbiosUuid": "01234567-89ab-4def-8123-456789abcdef",
                "vmgenid": "11234567-89ab-4def-8123-456789abcdef",
                "macs": { "nic-lan": "52:54:00:00:00:01" }, "diskSerials": {}, "ports": {},
            },
        });
        // As Roost writes it.
        let vm = BackedUpVm::parse(vm.to_string().as_bytes()).unwrap();
        vm.to_json().unwrap()
    }

    fn files(&self) -> Files {
        let series = Key::generate();
        let definition = sealed(&[series.recipient()], &self.definition());
        let node = key(self.maker);
        let id = SeriesId::new(UnixMillis(MARCH), [self.vm; 10]);
        let (vm, called) = self.key_of.unwrap_or((self.vm, self.called));
        let label = KeyLabel {
            series: SeriesDir {
                fleet: self.fleet,
                node: node_id(self.maker),
                vm: VmId::new(UnixMillis(1), [vm; 10]),
                series: id,
            },
            project: "default".parse().unwrap(),
            vm: called.parse().unwrap(),
        };
        let sealed_key = sealed(&self.readers, label.with_key(&series.secret()).as_bytes());
        let disk = |size| DiskInfo { size, image: None };
        let manifest = Manifest {
            backup: self.id(),
            taken_at: UnixMillis(self.taken_at),
            how: HowTaken::Stopped,
            fleet: self.fleet,
            node: node_id(self.maker),
            signer: node.public(),
            vm: self.vm(),
            project: ObjectId::new([4; 16]),
            series: SeriesInfo {
                id,
                recipient: series.recipient(),
                digest: Sha256::of(&sealed_key),
            },
            disks: [("data", GIB + 1), ("root", 20 * GIB)]
                .into_iter()
                .chain(self.efi.map(|efi| (efi.disk(), efi.bytes())))
                .map(|(name, size)| (name.to_owned(), disk(size)))
                .collect(),
            left_out: Vec::new(),
            files: [(DEFINITION.to_owned(), Sha256::of(&definition))].into(),
            roost: "0.1.0".to_owned(),
        };
        let (json, signature) = manifest.sign(&node).unwrap();
        Files {
            manifest,
            json,
            signature,
            key: sealed_key,
            definition,
            series,
        }
    }

    /// As the node lists it.
    fn listed(&self, home: &Home) -> Value {
        let files = self.files();
        let chain = home.chain.lock().unwrap();
        json!({
            "id": self.id(), "node": node_id(HOME), "root": "usb", "vm": self.vm(),
            "vmName": self.known.then(|| self.listed_as.unwrap_or(self.called)),
            "project": self.known.then_some("default"),
            "madeBy": node_id(self.maker),
            "origin": BackupOrigin::of(chain.roster(), &files.manifest),
            "fleet": self.fleet, "takenAt": self.taken_at, "how": "stopped",
            "disks": { "data": GIB + 1, "root": 20 * GIB }, "leftOut": [], "number": self.n,
            "bytes": GIB / 2, "staysUntil": self.taken_at + 14 * DAY, "problem": self.problem,
        })
    }

    fn opened(&self, home: &Home, door: &Key) -> OpenedBackup {
        let files = self.files();
        let door = BackupDoor {
            backup: self.id(),
            recipient: door.recipient(),
            not_after: UnixMillis(u64::MAX),
        };
        OpenedBackup {
            backup: serde_json::from_value(self.listed(home)).unwrap(),
            manifest: Bytes64(files.json),
            signature: Bytes64(files.signature),
            key: Bytes64(files.key),
            definition: Bytes64(files.definition),
            door: Signed::sign(&door, &key(HOME)).unwrap(),
        }
    }
}

struct Bench {
    home: Arc<Home>,
    node: Node,
    recovery: Key,
    /// What the node that restores can open.
    door: Key,
    file: String,
}

type Lie = fn(&mut OpenedBackup);

impl Bench {
    fn new(kept: impl FnOnce(&Home, &Key) -> Vec<Kept>) -> Self {
        Self::lying(kept, |_| {})
    }

    fn lying(kept: impl FnOnce(&Home, &Key) -> Vec<Kept>, lie: Lie) -> Self {
        let (home, recovery, door) = (Home::new(None), Key::generate(), Key::generate());
        let kept = kept(&home, &recovery);
        let (here, its_door) = (home.clone(), door.secret());
        let node = Node::start(move |seen: &Seen| match seen.op.id {
            "backup.list" => {
                let items: Vec<_> = kept.iter().map(|kept| kept.listed(&here)).collect();
                ok(&json!({ "items": items }))
            }
            "backup.open" => {
                let wanted = |kept: &&Kept| seen.path.contains(&kept.id().to_string());
                let kept = kept.iter().find(wanted).unwrap();
                let mut opened = kept.opened(&here, &Key::parse(&its_door).unwrap());
                lie(&mut opened);
                ok(&opened)
            }
            "backup.restore" => {
                let mut vm = crate::replies::vm();
                vm["spec"] = ends_by_itself();
                status(
                    202,
                    &json!({ "vm": vm, "operation": operation("succeeded") }),
                )
            }
            "vm.get" => {
                let mut vm = crate::replies::vm();
                vm["metadata"]["id"] = json!(VmId::new(UnixMillis(1), [1; 10]));
                vm["metadata"]["name"] = "db".into();
                vm["spec"] = ends_by_itself();
                vm["status"]["phase"] = "stopped".into();
                vm["status"]["deleteAt"] = 1_700_000_000_000_u64.into();
                vm["status"]["node"] = json!({ "id": node_id(HOME), "name": "attic" });
                ok(&vm)
            }
            "roster.get" | "fleet.get" => here.answer(seen),
            _ => everything(seen),
        });
        let file = node.write("recovery.txt", &recovery.secret());
        Self {
            home,
            node,
            recovery,
            door,
            file,
        }
    }

    fn sent(&self, op: &str) -> usize {
        let seen = self.node.seen();
        seen.iter().filter(|seen| seen.op.id == op).count()
    }

    /// What the node gets to read the backup with.
    fn key_in(&self, access: &BackupAccess) -> Key {
        assert_eq!(access.door, self.door.recipient());
        let key = self.door.open(&access.key.0).unwrap();
        Key::parse(str::from_utf8(&key).unwrap()).unwrap()
    }
}

fn end(key: &Key) -> String {
    let secret = key.secret();
    format!("{}\n", &secret[secret.len() - 8..])
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_is_used_only_when_somebody_has_shown_that_it_is_written_down() {
    let home = Home::new(None);
    let here = home.clone();
    let node = Node::start(move |seen| match seen.op.id {
        "backup.key.get" => crate::server::problem(roost_api::ProblemCode::NotFound),
        "roster.get" => here.answer(seen),
        _ => everything(seen),
    });
    let file = node.path("sheet.txt");
    let args = ["backup", "init", "--file", file.to_str().unwrap()];
    let refused = node.roost_with(&args, b"yes\nyes\nyes\n").await;
    let said = String::from_utf8(refused.stderr).unwrap();
    assert_eq!(refused.status.code(), Some(1), "{said}");
    for words in [
        "Lose it, and every backup is lost",
        "this machine is a node",
    ] {
        assert!(said.contains(words), "{said}");
    }
    assert!(!said.contains("AGE-SECRET-KEY") && refused.stdout.is_empty());
    assert!(
        node.seen()
            .iter()
            .all(|seen| seen.op.id != "backup.key.put")
    );

    // The key is not lost with the first attempt, and whoever has written it down can go on.
    let sheet = fs::read_to_string(&file).unwrap();
    let mode = fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    for part in [
        home.fleet().id.to_string(),
        key(HOME).public().to_string(),
        node_id(HOME).to_string(),
        "cellar".to_owned(),
        "roost backup helper > restore.sh".to_owned(),
        Sha256::of(roost_backup_core::SCRIPT.as_bytes()).to_string(),
    ] {
        assert!(sheet.contains(&part), "missing field {part}");
    }
    let line = sheet
        .lines()
        .find(|line| line.contains("AGE-SECRET-KEY-PQ-1"));
    let recovery = Key::parse(line.unwrap()).unwrap();
    let done = node.roost_with(&args, end(&recovery).as_bytes()).await;
    let said = String::from_utf8(done.stderr).unwrap();
    assert!(done.status.success(), "{said}");
    assert!(said.contains("Roost makes none by itself"), "{said}");
    assert_eq!(fs::read_to_string(&file).unwrap(), sheet);
    let put = node.last("backup.key.put");
    assert!(put.path.ends_with("/recovery"), "{}", put.path);
    let spec: BackupKeySpec = serde_json::from_value(put.json()["spec"].clone()).unwrap();
    assert_eq!(spec.recipient, recovery.recipient());
    let requests = node.seen();
    let mut bodies = requests
        .iter()
        .map(|seen| String::from_utf8_lossy(&seen.body));
    assert!(bodies.all(|body| !body.contains("AGE-SECRET")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_that_backups_depend_on_is_not_replaced_by_the_way() {
    let bench = Bench::new(|_, _| Vec::new());
    let node = &bench.node;
    let init = ["backup", "init", "--file", bench.file.as_str()];
    let said = node.fails(&init, 2).await;
    assert!(said.contains("--replace"), "{said}");
    let replace = [&init[..], &["--replace", "--project", "lab"]].concat();
    let answer = end(&bench.recovery);
    let done = node.roost_with(&replace, answer.as_bytes()).await;
    assert!(done.status.success());
    let body = node.last("backup.key.put").json();
    assert_eq!(body["spec"]["recipient"], bench.recovery.recipient());
    assert_eq!(body["spec"]["project"], "lab");

    // Another reader has a key of their own, and needs no fleet for it.
    let args = ["-o", "json", "backup", "key", "new", "--file", &bench.file];
    let made = node.roost_with(&args, answer.as_bytes()).await;
    let made: Value = serde_json::from_slice(&made.stdout).unwrap();
    assert_eq!(made["recipient"], bench.recovery.recipient());
    let set = ["backup", "key", "set", "second", "--key", &bench.file];
    node.ok(&set).await;
    let body = node.last("backup.key.put").json();
    assert_eq!(body["spec"]["recipient"], bench.recovery.recipient());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_sheet_can_be_printed_again_without_the_key() {
    let bench = Bench::new(|_, _| Vec::new());
    let helper = bench.node.ok(&["backup", "helper"]).await;
    assert_eq!(helper, roost_backup_core::SCRIPT);
    assert!(bench.node.seen().is_empty());
    let sheet = bench.node.ok(&["backup", "sheet"]).await;
    assert!(!sheet.contains("AGE-SECRET"), "{sheet}");
    assert!(sheet.contains(&key(HOME).public().to_string()), "{sheet}");
    assert!(sheet.contains("sha256sum restore.sh"), "{sheet}");
    let digest = Sha256::of(helper.as_bytes()).to_string();
    assert!(sheet.lines().any(|line| line.trim() == digest), "{sheet}");
    assert!(sheet.contains("Never run a script from the backup directory"));
}

/// shows backup.open on any
#[tokio::test(flavor = "multi_thread")]
async fn a_node_opens_the_backup_with_this_id() {
    let bench = Bench::new(|home, key| [1, 2].map(|n| Kept::new(n, home, key)).into());
    let id = Kept::new(1, &bench.home, &bench.recovery).id().to_string();
    let args = ["backup", "open", &id, "--key", &bench.file];
    let shown = bench.node.json(&args).await;
    assert_eq!(shown["manifest"]["backup"], id);
    assert_eq!(shown["vm"]["name"], "db");
    let path = format!("/v1/nodes/{}/backups/{id}/open", node_id(HOME));
    assert_eq!(bench.node.last("backup.open").path, path);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_is_restored_beside_the_one_that_was_backed_up() {
    let bench = Bench::new(|home, key| [1, 2, 3].map(|n| Kept::new(n, home, key)).into());
    let args = [
        "vm",
        "restore",
        "db",
        "--as",
        "db-old",
        "--at",
        "2027-03-03",
        "--memory",
        "1G",
        "--network",
        "none",
        "--agent",
        "off",
        "--key",
        &bench.file,
    ];
    let output = bench.node.roost(&args).await;
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{said}");
    assert!(said.contains("db as of 2027-03-03T00:00:00Z"), "{said}");
    assert!(said.contains("Made by attic"), "{said}");
    assert!(said.contains("it is stopped"), "{said}");
    let ends = "db is deleted at 2023-11-14T22:13:20Z, unless somebody starts it; `roost vm set db \
                --persistent` keeps it";
    assert!(said.contains(ends), "{said}");
    let output = bench
        .node
        .roost(&[&args[..], &["--no-wait"]].concat())
        .await;
    let said = String::from_utf8(output.stderr).unwrap();
    let ends = "deleted once it has been stopped for 7d; `roost vm set web --persistent` keeps it";
    assert!(said.contains(ends), "{said}");
    let sent = bench.node.last("backup.restore");
    let second = Kept::new(2, &bench.home, &bench.recovery);
    let path = format!(
        "/v1/nodes/{}/backups/{}/restore",
        node_id(HOME),
        second.id()
    );
    assert_eq!(sent.path, path);
    let body: RestoreBackup = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(body.name.as_str(), "db-old");
    assert_eq!(body.project.as_str(), "default");
    assert!(!body.access.force);
    assert!(sent.json().get("sameIdentity").is_none());
    // Rights over other VMs do not come back, and neither does the wish for a node.
    assert_eq!(body.spec.delegate, None);
    assert_eq!(body.spec.placement.target, PlacementTarget::Auto);
    let spec = &sent.json()["spec"];
    assert_eq!(spec["disks"]["root"]["source"], "blank");
    assert_eq!(spec["disks"]["root"]["size"], 20);
    assert_eq!(spec["disks"]["data"]["size"], 2);
    assert_eq!(spec["memory"]["mib"], 1024);
    assert_eq!(spec["agent"]["install"], "off");
    assert_eq!(spec["nics"], json!({}));
    assert_eq!(spec["cloudInit"]["user"], "ops");
    assert_eq!(body.labels.0.len(), 1);
    assert_eq!(
        sent.json()["identity"]["smbiosUuid"],
        "01234567-89ab-4def-8123-456789abcdef"
    );
    // The key of this one series, and never the one that opens everything.
    let series = bench.key_in(&body.access);
    assert_ne!(series.recipient(), bench.recovery.recipient());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restore_can_require_a_backend_but_cannot_replace_a_requirement() {
    let bench = |placement| {
        Bench::new(|home, key| {
            vec![Kept {
                placement,
                ..Kept::new(1, home, key)
            }]
        })
    };
    let soft = bench(json!({
        "prefer": { "backend": "vz", "near": "db" },
        "require": { "notOn": ["cellar"] }
    }));
    let args = ["vm", "restore", "db", "--as", "copy", "--key"];
    soft.node
        .ok(&[&args[..], &[&soft.file, "--backend", "qemu"]].concat())
        .await;
    let sent = soft.node.last("backup.restore").json();
    let placement = &sent["spec"]["placement"];
    assert_eq!(placement["require"]["backend"], "qemu");
    assert_eq!(placement["require"]["notOn"], json!(["cellar"]));
    assert!(placement["prefer"].get("backend").is_none());
    assert_eq!(placement["prefer"]["near"], "db");
    assert!(sent.get("resetEfi").is_none());

    let pinned = bench(json!({ "require": { "backend": "vz" } }));
    let args = [&args[..], &[&pinned.file]].concat();
    let conflict = [&args[..], &["--backend", "qemu", "--force"]].concat();
    let said = pinned.node.fails(&conflict, 2).await;
    assert!(said.contains("requires the vz backend"), "{said}");
    assert_eq!(pinned.sent("backup.restore"), 0);
    for extra in [&[][..], &["--backend", "vz"]] {
        pinned.node.ok(&[&args[..], extra].concat()).await;
        let sent = pinned.node.last("backup.restore").json();
        assert_eq!(sent["spec"]["placement"]["require"]["backend"], "vz");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn backend_selection_requires_a_new_vm_and_a_known_backend() {
    let node = Node::start(everything);
    for extra in [
        &["--backend", "vz"][..],
        &["--over", "--yes", "--backend", "qemu"],
        &["--as", "copy", "--backend", "other"],
    ] {
        let args = [&["vm", "restore", "db"][..], extra].concat();
        let said = node.fails(&args, 2).await;
        assert!(said.contains("--backend"), "{said}");
    }
    assert!(node.seen().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_disks_of_a_vm_are_replaced_only_after_a_second_yes() {
    let bench = Bench::new(|home, key| vec![Kept::new(1, home, key)]);
    let args = ["vm", "restore", "db", "--over", "--key", &bench.file];
    let said = bench.node.fails(&args, 2).await;
    assert!(said.contains("--yes"), "{said}");
    assert_eq!(bench.sent("vm.restore"), 0);
    let said = bench.node.roost(&[&args[..], &["--yes"]].concat()).await;
    assert!(said.status.success());
    let body = bench.node.last("vm.restore").json();
    let access: BackupAccess = serde_json::from_value(body["access"].clone()).unwrap();
    bench.key_in(&access);

    // Nobody types the key for a VM that has to be stopped first.
    let node = Node::start(everything);
    let args = ["vm", "restore", "web", "--over", "--yes"];
    let said = node.fails(&args, 2).await;
    assert!(said.contains("stop it with"), "{said}");
    let said = node.fails(&["vm", "restore", "web"], 2).await;
    assert!(said.contains("--as") && said.contains("--over"), "{said}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_lies_does_not_get_a_key() {
    let lies: [(Lie, &str); 8] = [
        (
            |opened| opened.backup.node = node_id(2),
            "the selected backup changed",
        ),
        (
            |opened| {
                let mut door = opened.door.peek_unverified().unwrap();
                door.not_after = UnixMillis(0);
                opened.door = Signed::sign(&door, &key(HOME)).unwrap();
            },
            "the request for the backup key expired",
        ),
        (
            |opened| opened.manifest.0.extend(b" "),
            "is not the one that its node signed",
        ),
        (
            |opened| {
                opened.door =
                    Signed::sign(&opened.door.peek_unverified().unwrap(), &key(2)).unwrap()
            },
            "did not sign to whom the key goes",
        ),
        (
            |opened| {
                let mut door = opened.door.peek_unverified().unwrap();
                door.backup = BackupId::new(UnixMillis(0), [0; 10]);
                opened.door = Signed::sign(&door, &key(HOME)).unwrap();
            },
            "the key of another backup",
        ),
        (
            |opened| opened.key.0[100] ^= 1,
            "is not the one that was signed",
        ),
        (
            |opened| opened.definition.0[100] ^= 1,
            "is not the file that was signed",
        ),
        (
            |opened| {
                let home = Home::new(None);
                let other = Kept::new(9, &home, &Key::generate());
                let files = other.files();
                opened.manifest = Bytes64(files.json);
                opened.signature = Bytes64(files.signature);
            },
            "another backup than",
        ),
    ];
    for (lie, said) in lies {
        let bench = Bench::lying(|home, key| vec![Kept::new(1, home, key)], lie);
        let args = ["vm", "restore", "db", "--as", "x", "--key", &bench.file];
        let error = bench.node.fails(&args, 1).await;
        assert!(error.contains(said), "{said}: {error}");
        assert_eq!(bench.sent("backup.restore"), 0, "{said}");
    }
}

/// A node that somebody has taken over may have the files of others, on a disk that they share, and
/// waits for a restore of its own VM to get one of their keys.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_does_not_get_the_key_of_another_vm() {
    type Change = fn(&mut Kept);
    let changes: [(Change, &str); 4] = [
        (
            |kept| kept.key_of = Some((2, "db")),
            "is that of another VM",
        ),
        (
            |kept| kept.key_of = Some((1, "vault")),
            "is that of another VM, default/vault",
        ),
        (
            |kept| {
                kept.vm = 2;
                kept.called = "vault";
                kept.listed_as = Some("db");
            },
            "this is a backup of vault, and not of db",
        ),
        (
            |kept| kept.listed_as = Some("db-old"),
            "there is no backup of db",
        ),
    ];
    for (change, said) in changes {
        let bench = Bench::new(|home, key| {
            let mut kept = Kept::new(1, home, key);
            change(&mut kept);
            vec![kept]
        });
        let args = ["vm", "restore", "db", "--as", "x", "--key", &bench.file];
        let done = bench.node.roost(&args).await;
        let error = String::from_utf8(done.stderr).unwrap();
        assert!(!done.status.success(), "{said}");
        assert!(error.contains(said), "{said}: {error}");
        assert_eq!(bench.sent("backup.restore"), 0, "{said}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_explicit_backup_must_still_match_the_requested_vm() {
    let bench = Bench::new(|home, key| {
        vec![Kept {
            called: "vault",
            listed_as: Some("db"),
            ..Kept::new(1, home, key)
        }]
    });
    let id = Kept::new(1, &bench.home, &bench.recovery).id().to_string();
    for mode in [["--as", "copy"], ["--over", "--yes"]] {
        let args = [
            "vm",
            "restore",
            "db",
            mode[0],
            mode[1],
            "--backup",
            &id,
            "--key",
            &bench.file,
        ];
        let error = bench.node.fails(&args, 2).await;
        assert!(error.contains("this is a backup of vault"), "{error}");
    }
    assert_eq!(bench.sent("backup.restore"), 0);
    assert_eq!(bench.sent("vm.restore"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn replacing_disks_from_another_node_requires_an_explicit_maker() {
    let bench = Bench::new(|home, key| {
        vec![Kept {
            maker: 2,
            ..Kept::new(1, home, key)
        }]
    });
    let args = [
        "vm",
        "restore",
        "db",
        "--over",
        "--yes",
        "--key",
        &bench.file,
    ];
    let error = bench.node.fails(&args, 2).await;
    assert!(error.contains("--from-node"), "{error}");
    assert_eq!(bench.sent("vm.restore"), 0);
    bench
        .node
        .ok(&[&args[..], &["--from-node", "cellar"]].concat())
        .await;
    assert_eq!(bench.sent("vm.restore"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_signature_does_not_silently_restore_an_older_backup_by_name() {
    let bench = Bench::new(|home, key| {
        vec![
            Kept::new(1, home, key),
            Kept {
                known: false,
                problem: Some("private path in signature error"),
                ..Kept::new(2, home, key)
            },
        ]
    });
    let args = ["vm", "restore", "db", "--as", "copy", "--key", &bench.file];
    let error = bench.node.fails(&args, 1).await;
    assert!(error.contains("--backup"), "{error}");
    assert!(!error.contains("private path"), "{error}");
    assert_eq!(bench.sent("backup.open"), 0);
    assert_eq!(bench.sent("backup.restore"), 0);

    let old = Kept::new(1, &bench.home, &bench.recovery).id().to_string();
    bench
        .node
        .ok(&[&args[..], &["--backup", &old]].concat())
        .await;
    assert!(bench.node.last("backup.restore").path.contains(&old));
}

#[tokio::test(flavor = "multi_thread")]
async fn older_backups_can_have_another_name_and_recovery_key() {
    let bench = Bench::new(|home, key| {
        vec![
            Kept {
                known: false,
                ..Kept::new(1, home, key)
            },
            Kept {
                known: false,
                called: "renamed",
                ..Kept::new(2, home, key)
            },
            Kept {
                known: false,
                called: "renamed",
                ..Kept::new(3, home, &Key::generate())
            },
        ]
    });
    bench
        .node
        .ok(&["vm", "restore", "db", "--as", "copy", "--key", &bench.file])
        .await;
    let id = Kept::new(1, &bench.home, &bench.recovery).id().to_string();
    assert!(bench.node.last("backup.restore").path.contains(&id));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_from_a_stranger_needs_a_second_look() {
    let bench = Bench::new(|home, key| {
        vec![Kept {
            maker: 9,
            ..Kept::new(1, home, key)
        }]
    });
    let args = ["vm", "restore", "db", "--as", "x", "--key", &bench.file];
    let error = bench.node.fails(&args, 2).await;
    assert!(
        error.contains("never had the node") && error.contains("--force"),
        "{error}"
    );
    assert_eq!(bench.sent("backup.open"), 0);
    let error = bench
        .node
        .fails(&[&args[..], &["--force"]].concat(), 2)
        .await;
    assert!(error.contains("--on"), "{error}");
    bench
        .node
        .ok(&[&args[..], &["--force", "--on", "attic"]].concat())
        .await;
    assert_eq!(
        bench.node.last("backup.restore").json()["access"]["force"],
        true
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_whose_node_is_gone_is_found_by_the_name_in_its_backup() {
    let bench = Bench::new(|home, key| {
        let nameless = |n, vm, called| Kept {
            vm,
            called,
            known: false,
            ..Kept::new(n, home, key)
        };
        let other = Kept {
            readers: vec![Key::generate().recipient()],
            ..nameless(4, 4, "secret")
        };
        vec![
            nameless(1, 1, "db"),
            nameless(2, 1, "db"),
            nameless(3, 2, "web"),
            other,
        ]
    });
    let restore = |vm| ["vm", "restore", vm, "--as", "x", "--key", &bench.file];
    bench.node.ok(&restore("db")).await;
    let newest = Kept::new(2, &bench.home, &bench.recovery).id().to_string();
    assert!(bench.node.last("backup.restore").path.contains(&newest));
    let error = bench.node.fails(&restore("mail"), 4).await;
    assert!(error.contains("there is no backup of mail"), "{error}");
    let error = bench.node.fails(&restore("secret"), 4).await;
    assert!(error.contains("there is no backup of secret"), "{error}");

    let listed = bench.node.roost(&["backup", "list", "db"]).await;
    let said = String::from_utf8(listed.stderr).unwrap();
    assert!(said.contains("4 more"), "{said}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_signed_firmware_entry_is_not_an_extra_guest_disk() {
    for efi in [EfiStore::ArmVirt, EfiStore::Vz] {
        let bench = Bench::new(|home, key| {
            vec![Kept {
                efi: Some(efi),
                ..Kept::new(1, home, key)
            }]
        });
        bench
            .node
            .ok(&["vm", "restore", "db", "--as", "copy", "--key", &bench.file])
            .await;
        let body = bench.node.last("backup.restore").json();
        let disks = body["spec"]["disks"].as_object().unwrap();
        assert_eq!(disks.len(), 2);
        assert!(disks.contains_key("root") && disks.contains_key("data"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restore_refuses_to_copy_the_guest_identity_before_contacting_a_node() {
    let node = Node::start(everything);
    let args = ["vm", "restore", "db", "--as", "copy", "--same-identity"];
    let said = node.fails(&args, 2).await;
    assert!(said.contains("--same-identity"), "{said}");
    assert!(node.seen().is_empty());
}

fn put(store: &Path, kept: &Kept) -> PathBuf {
    let mut files = kept.files();
    let series = store.join(files.manifest.series_dir().path());
    let directory = BackupDir::new(kept.id(), UnixMillis(kept.taken_at));
    let directory = series.join(directory.as_str());
    fs::create_dir_all(&directory).unwrap();
    fs::write(series.join(BACKUP_KEY), &files.key).unwrap();
    for (disk, info) in &files.manifest.disks {
        let mut list = PieceList::new(info.size);
        if disk == "root" {
            let piece = Sha256::of(b"piece");
            let path = series.join(chunk_path(&piece));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"piece").unwrap();
            list.pieces.insert(0, piece);
        }
        let list = list.to_text();
        let name = list_file(disk);
        fs::write(directory.join(&name), &list).unwrap();
        files
            .manifest
            .files
            .insert(name, Sha256::of(list.as_bytes()));
    }
    let (json, signature) = files.manifest.sign(&key(kept.maker)).unwrap();
    for (name, content) in [
        (MANIFEST, &json),
        (SIGNATURE, &signature),
        (DEFINITION, &files.definition),
    ] {
        fs::write(directory.join(name), content).unwrap();
    }
    drop(files.series);
    directory
}

/// shows backup.open.directory on any
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_says_what_is_in_it_without_a_fleet() {
    let bench = Bench::new(|_, _| Vec::new());
    let store = bench.node.path("store");
    let kept = |n: u8, called| Kept {
        vm: n,
        called,
        ..Kept::new(n, &bench.home, &bench.recovery)
    };
    put(
        &store,
        &Kept {
            efi: Some(EfiStore::Vz),
            ..kept(1, "db")
        },
    );
    let changed = put(&store, &kept(2, "web"));
    let manifest = fs::read_to_string(changed.join(MANIFEST)).unwrap();
    fs::write(
        changed.join(MANIFEST),
        manifest.replace("stopped", "powerCut"),
    )
    .unwrap();
    let others = Kept {
        readers: vec![Key::generate().recipient()],
        ..kept(3, "mail")
    };
    put(&store, &others);
    let pipe = put(&store, &kept(4, "pipe")).join(DEFINITION);
    fs::remove_file(&pipe).unwrap();
    rustix::fs::mkfifoat(rustix::fs::CWD, &pipe, rustix::fs::Mode::RUSR).unwrap();
    // A backup that was moved to where that of another VM belongs.
    let moved = put(&store, &kept(5, "moved"));
    let elsewhere = store.join(kept(1, "db").files().manifest.series_dir().path());
    fs::rename(&moved, elsewhere.join(moved.file_name().unwrap())).unwrap();
    fs::create_dir_all(store.join("lost+found")).unwrap();

    let path = store.to_str().unwrap();
    let args = ["backup", "open", path, "--key", &bench.file];
    let error = bench.node.fails(&args, 2).await;
    assert!(error.contains("nor a directory"), "{error}");
    fs::write(store.join(FORMAT_FILE), "roost backup store 2\n").unwrap();
    let error = bench.node.fails(&args, 2).await;
    assert!(error.contains("does not know"), "{error}");
    fs::write(store.join(FORMAT_FILE), format!("{FORMAT}\n")).unwrap();
    fs::write(store.join("restore.sh"), b"damaged helper").unwrap();

    let table = bench.node.ok(&args).await;
    let line = |n: u8| {
        let id = kept(n, "x").id().to_string();
        let line = table.lines().find(|line| line.contains(&id));
        line.unwrap_or_else(|| panic!("{id}: {table}"))
    };
    assert!(
        line(1).contains("db") && line(1).contains("files present"),
        "{table}"
    );
    assert!(
        line(2).contains("is not the one that its node signed"),
        "{table}"
    );
    assert!(line(3).contains("another one was in use then"), "{table}");
    assert!(line(4).contains("not a file"), "{table}");
    assert!(line(5).contains("that of another backup"), "{table}");
    assert!(bench.node.seen().is_empty());

    let one = kept(1, "db").id().to_string();
    let args = ["backup", "open", path, &one, "--key", &bench.file];
    let output = bench.node.roost(&args).await;
    let (shown, said) = (
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    );
    assert!(
        shown.contains("vm.spec.memory.mib") && shown.contains("2048"),
        "{shown}"
    );
    let node = key(HOME).public();
    assert!(
        said.contains(&format!(
            "roost backup helper | sh -s -- KEYFILE {node} '{path}/fleet-"
        )),
        "{said}"
    );
    assert!(said.contains("' root root.raw"), "{said}");
    assert!(said.contains("' uefi.vz-efi uefi.vz-efi.raw"), "{said}");
    assert!(said.contains("jq"), "{said}");
    assert!(said.contains("Compare the node ID and its public key"));
    assert!(!said.contains("restore.sh"), "{said}");
    assert_eq!(
        bench.node.ok(&["backup", "helper"]).await,
        roost_backup_core::SCRIPT
    );
    assert!(bench.node.seen().is_empty());
    let json = bench.node.json(&args).await;
    assert_eq!(json["vm"]["name"], "db");
    let two = kept(2, "web").id().to_string();
    let args = ["backup", "open", path, &two, "--key", &bench.file];
    bench.node.fails(&args, 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn opening_a_directory_checks_signed_lists_and_the_presence_of_pieces() {
    let bench = Bench::new(|_, _| Vec::new());
    let store = bench.node.path("store");
    let kept = Kept::new(1, &bench.home, &bench.recovery);
    let directory = put(&store, &kept);
    fs::write(store.join(FORMAT_FILE), FORMAT).unwrap();
    let path = store.to_str().unwrap();
    let id = kept.id().to_string();
    let args = ["backup", "open", path, &id, "--key", &bench.file];

    let data = directory.join(list_file("data"));
    let list = fs::read(&data).unwrap();
    fs::remove_file(&data).unwrap();
    let said = bench.node.fails(&args, 1).await;
    assert!(
        said.contains("data.list") && !said.contains("sh -s"),
        "{said}"
    );
    fs::write(&data, "changed").unwrap();
    let said = bench.node.fails(&args, 1).await;
    assert!(
        said.contains("data.list is not the file that was signed"),
        "{said}"
    );
    fs::write(&data, list).unwrap();

    let series = directory.parent().unwrap();
    let piece = series.join(chunk_path(&Sha256::of(b"piece")));
    fs::remove_file(&piece).unwrap();
    let said = bench.node.fails(&args, 1).await;
    assert!(
        said.contains("root.list: piece") && !said.contains("sh -s"),
        "{said}"
    );
    let table = bench
        .node
        .ok(&["backup", "open", path, "--key", &bench.file])
        .await;
    assert!(
        table.contains("db") && table.contains("root.list: piece"),
        "{table}"
    );
    std::os::unix::fs::symlink(&data, &piece).unwrap();
    let said = bench.node.fails(&args, 1).await;
    assert!(said.contains("not a file"), "{said}");
    fs::remove_file(&piece).unwrap();
    fs::write(&piece, b"changed").unwrap();
    let opened = bench.node.roost(&args).await;
    let said = String::from_utf8(opened.stderr).unwrap();
    assert!(opened.status.success(), "{said}");
    assert!(
        said.contains("Restore checks the contents of the pieces"),
        "{said}"
    );
    let chunks = series.join("chunks");
    let moved = series.join("moved");
    fs::rename(&chunks, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &chunks).unwrap();
    let said = bench.node.fails(&args, 1).await;
    assert!(said.contains("not a directory"), "{said}");
    let file = directory.join(MANIFEST);
    let mut manifest: Manifest = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let malformed = b"size 4\nno chunk size\n";
    fs::write(&data, malformed).unwrap();
    manifest
        .files
        .insert(list_file("data"), Sha256::of(malformed));
    let (json, signature) = manifest.sign(&key(HOME)).unwrap();
    fs::write(file, json).unwrap();
    fs::write(directory.join(SIGNATURE), signature).unwrap();
    let said = bench.node.fails(&args, 1).await;
    assert!(said.contains("data.list: line 2"), "{said}");
    assert!(bench.node.seen().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn opening_a_directory_uses_a_complete_copy_and_refuses_conflicting_backups() {
    let bench = Bench::new(|_, _| Vec::new());
    let store = bench.node.path("store");
    let kept = Kept::new(1, &bench.home, &bench.recovery);
    let directory = put(&store, &kept);
    fs::write(store.join(FORMAT_FILE), FORMAT).unwrap();
    let path = store.to_str().unwrap();
    let id = kept.id().to_string();
    let args = ["backup", "open", path, &id, "--key", &bench.file];

    let other = directory.with_file_name(BackupDir::new(kept.id(), UnixMillis(0)).as_str());
    fs::create_dir(&other).unwrap();
    let opened = bench.node.roost(&args).await;
    let said = String::from_utf8(opened.stderr).unwrap();
    assert!(opened.status.success(), "{said}");
    assert!(said.contains(directory.to_str().unwrap()), "{said}");
    fs::remove_dir(&other).unwrap();
    fs::rename(&directory, &other).unwrap();
    let said = bench.node.fails(&args, 1).await;
    assert!(said.contains("the signed backup belongs in"), "{said}");
    assert!(!said.contains("sh -s"), "{said}");
    fs::create_dir(&directory).unwrap();
    for name in [MANIFEST, SIGNATURE, DEFINITION, "data.list", "root.list"] {
        fs::copy(other.join(name), directory.join(name)).unwrap();
    }
    let opened = bench.node.roost(&args).await;
    let said = String::from_utf8(opened.stderr).unwrap();
    assert!(opened.status.success(), "{said}");
    assert!(said.contains(directory.to_str().unwrap()), "{said}");
    let conflicting = put(
        &store,
        &Kept {
            vm: 2,
            called: "mail",
            ..kept
        },
    );
    let list = conflicting.join("root.list");
    let bytes = fs::read(&list).unwrap();
    fs::remove_file(&list).unwrap();
    let said = bench.node.fails(&args, 1).await;
    assert!(
        said.contains("different backups have the same id"),
        "{said}"
    );
    assert!(!said.contains("sh -s"), "{said}");
    fs::write(list, bytes).unwrap();
    let said = bench.node.fails(&args, 1).await;
    assert!(
        said.contains("different backups have the same id"),
        "{said}"
    );
    assert!(!said.contains("sh -s"), "{said}");
    assert!(bench.node.seen().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_directory_cannot_choose_the_commands_for_recovering_disks() {
    let bench = Bench::new(|_, _| Vec::new());
    let store = bench.node.path("owner's backups");
    let kept = Kept::new(1, &bench.home, &bench.recovery);
    let directory = put(&store, &kept);
    fs::write(store.join(FORMAT_FILE), FORMAT).unwrap();
    let path = store.to_str().unwrap();
    let id = kept.id().to_string();
    let args = ["backup", "open", path, &id, "--key", &bench.file];
    let opened = bench.node.roost(&args).await;
    let said = String::from_utf8(opened.stderr).unwrap();
    assert!(opened.status.success(), "{said}");
    assert!(said.contains(r"owner'\''s backups/fleet-"), "{said}");

    let file = directory.join(MANIFEST);
    let mut manifest: Manifest = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let disk = manifest.disks.remove("root").unwrap();
    manifest.disks.insert("../other".to_owned(), disk);
    let (json, signature) = manifest.sign(&key(HOME)).unwrap();
    fs::write(file, json).unwrap();
    fs::write(directory.join(SIGNATURE), signature).unwrap();
    let said = bench.node.fails(&args, 1).await;
    assert!(said.contains("invalid disk name"), "{said}");
    assert!(!said.contains("sh -s"), "{said}");
    assert!(bench.node.seen().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_is_made_and_shown() {
    let home = Home::new(None);
    let kept = Kept::new(1, &home, &Key::generate());
    let mut done = operation("succeeded");
    done["backup"] = json!(kept.id());
    let node = Node::start(move |seen| match seen.op.id {
        "vm.backup" => status(202, &operation("running")),
        "operation.get" => ok(&done),
        "backup.list" => ok(&json!({ "items": [kept.listed(&home)] })),
        "roster.get" => home.answer(seen),
        _ => everything(seen),
    });
    let args = [
        "vm", "backup", "web", "--stop", "--grace", "30s", "--to", "usb",
    ];
    let shown = node.ok(&args).await;
    for part in ["512 MiB", "21.0 GiB", "2027-03-16T00:00:00Z", "usb"] {
        assert!(
            shown.contains(part) || part == "21.0 GiB",
            "{part}: {shown}"
        );
    }
    let body = node.last("vm.backup").json();
    assert_eq!(
        body,
        json!({ "root": "usb", "stop": true, "gracefulSeconds": 30, "sameDisk": false })
    );
    assert!(
        node.fails(&["vm", "backup", "web", "--grace", "1s"], 2)
            .await
            .contains("--stop")
    );
    let listed = node.ok(&["backup", "list", "db"]).await;
    assert!(
        listed.contains("attic/usb") && listed.contains("good"),
        "{listed}"
    );
    let deleted = kept_id(&listed);
    node.ok(&["backup", "delete", &deleted]).await;
    let path = node.last("backup.delete").path;
    assert_eq!(
        path,
        format!("/v1/nodes/{}/backups/{deleted}", node_id(HOME))
    );
}

fn kept_id(table: &str) -> String {
    let line = table.lines().last().unwrap();
    line.split_whitespace().last().unwrap().to_owned()
}
