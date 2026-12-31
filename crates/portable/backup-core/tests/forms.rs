#![allow(clippy::unwrap_used)]
use roost_auth::{Signer as _, SoftwareKey};
use roost_backup_core::{
    BackedUpVm, BackupDir, DEFINITION, DiskInfo, EfiStore, KeyLabel, LeftOut, Manifest,
    ManifestError, NVRAM, PieceList, Received, SeriesInfo, list_file,
};
use roost_types::{
    BackupId, FleetId, HowTaken, NodeId, ObjectId, SeriesId, Sha256, UnixMillis, VmId,
};
use serde_json::{Value, json};

const MANIFEST: &[u8] = include_bytes!("forms/manifest.json");
const SIGNATURE: &[u8] = include_bytes!("forms/manifest.sig");
const LIST: &[u8] = include_bytes!("forms/root.list");
const DEFINITION_JSON: &[u8] = include_bytes!("forms/vm.json");
/// Of a VM that is not persistent.
const EPHEMERAL_JSON: &[u8] = include_bytes!("forms/vm-ephemeral.json");
const RECEIVED: &[u8] = include_bytes!("forms/received.json");
/// With another word in the place of the key.
const SERIES_KEY: &str = include_str!("forms/series-key.txt");

const GIB: u64 = 1 << 30;

fn node() -> SoftwareKey {
    SoftwareKey::from_secret(&[7; 32]).unwrap()
}

fn list() -> PieceList {
    let mut list = PieceList::new(20 * GIB);
    list.pieces = [(0, Sha256::of(b"first")), (20_479, Sha256::of(b"last"))].into();
    list
}

fn manifest() -> Manifest {
    let signer = node().public();
    let disk = |size, image| DiskInfo { size, image };
    Manifest {
        backup: BackupId::new(UnixMillis(1_798_165_812_345), [1; 10]),
        taken_at: UnixMillis(1_798_165_812_345),
        how: HowTaken::Stopped,
        fleet: FleetId::new([2; 16]),
        node: NodeId::from_digest(&signer.digest()),
        signer,
        vm: VmId::new(UnixMillis(1_798_000_000_000), [3; 10]),
        project: ObjectId::new([4; 16]),
        series: SeriesInfo {
            id: SeriesId::new(UnixMillis(1_798_100_000_000), [5; 10]),
            recipient: "age1pq1example".to_owned(),
            digest: Sha256::of(b"key"),
        },
        disks: [
            (
                "root".to_owned(),
                disk(20 * GIB, Some(Sha256::of(b"image"))),
            ),
            (NVRAM.to_owned(), disk(540_672, None)),
        ]
        .into(),
        left_out: vec![LeftOut {
            what: "memory".to_owned(),
            why: "the VM was stopped".to_owned(),
        }],
        files: [
            (list_file("root"), Sha256::of(LIST)),
            (DEFINITION.to_owned(), Sha256::of(b"definition")),
        ]
        .into(),
        roost: "0.1.0".to_owned(),
    }
}

#[test]
fn the_manifest_matches_its_signed_fixture() {
    let (bytes, signature) = manifest().sign(&node()).unwrap();
    assert_eq!(str::from_utf8(&bytes), str::from_utf8(MANIFEST));
    assert_eq!(signature, SIGNATURE);
    assert_eq!(Manifest::open(MANIFEST, SIGNATURE), Ok(manifest()));
}

#[test]
fn a_signature_does_not_make_a_disk_name_valid() {
    for name in [
        "../outside",
        "root with spaces",
        "root;other",
        "uefi.future",
    ] {
        let mut backup = manifest();
        let root = backup.disks.remove("root").unwrap();
        backup.disks.insert(name.into(), root);
        let (bytes, signature) = backup.sign(&node()).unwrap();
        assert!(matches!(
            Manifest::open(&bytes, &signature),
            Err(ManifestError::Malformed(_))
        ));
    }
}

#[test]
fn firmware_entries_cannot_collide_with_disk_names_or_each_other() {
    for (store, bytes) in [(EfiStore::ArmVirt, 64 << 20), (EfiStore::Vz, 128 << 10)] {
        let mut backup = manifest();
        let disk = store.disk();
        assert_ne!(disk, NVRAM);
        assert!(disk.parse::<roost_types::Name>().is_err());
        assert_eq!(store.bytes(), bytes);
        backup.disks.insert(
            disk.into(),
            DiskInfo {
                size: bytes,
                image: None,
            },
        );
        let (bytes, signature) = backup.sign(&node()).unwrap();
        assert!(matches!(
            Manifest::open(&bytes, &signature),
            Err(ManifestError::Malformed(_))
        ));
        backup.disks.remove(NVRAM);
        let (bytes, signature) = backup.sign(&node()).unwrap();
        assert_eq!(Manifest::open(&bytes, &signature), Ok(backup));
    }
    assert_eq!(EfiStore::Ovmf.bytes(), 540_672);
}

#[test]
fn the_piece_list_matches_its_fixture() {
    assert_eq!(list().to_text().as_bytes(), LIST);
    assert_eq!(manifest().list("root", LIST), Ok(list()));
}

#[test]
fn the_vm_definition_round_trips() {
    let vm = BackedUpVm::parse(DEFINITION_JSON).unwrap();
    assert_eq!(vm.name.as_str(), "db");
    assert_eq!(vm.identity.ports.len(), 2);
    assert!(vm.unknown.is_empty());
    // A spec gets new fields, so only what is read counts.
    assert_eq!(BackedUpVm::parse(&vm.to_json().unwrap()), Ok(vm));
}

#[test]
fn the_definition_of_an_ephemeral_vm_matches_its_fixture() {
    let vm = BackedUpVm::parse(EPHEMERAL_JSON).unwrap();
    assert_eq!(vm.spec.persistent, Some(false));
    assert_eq!(vm.spec.delete_after_seconds, Some(7_200));
    assert!(vm.unknown.is_empty());
    let written = vm.to_json().unwrap();
    assert_eq!(str::from_utf8(&written), str::from_utf8(EPHEMERAL_JSON));
}

/// Everything else may only be read as the backup says it.
#[test]
fn a_vm_from_an_old_backup_lives_as_long_as_it_did() {
    let project = json!({ "from": "project" });
    for (words, origins, meant, from) in [
        (
            json!({}),
            json!({}),
            json!({ "persistent": true }),
            json!({}),
        ),
        (
            json!({ "onExpire": "stop" }),
            json!({ "onExpire": project }),
            json!({ "persistent": true }),
            json!({ "persistent": project }),
        ),
        (
            json!({ "onExpire": "stop", "ttlSeconds": 60 }),
            json!({}),
            json!({ "persistent": true, "onExpire": "stop", "ttlSeconds": 60 }),
            json!({}),
        ),
        (
            json!({ "onExpire": "delete", "ttlSeconds": 60 }),
            json!({ "ttlSeconds": project }),
            json!({ "persistent": false, "deleteAfterSeconds": 60 }),
            json!({ "deleteAfterSeconds": project }),
        ),
        (
            json!({ "persistent": false, "deleteAfterSeconds": 60 }),
            json!({}),
            json!({ "persistent": false, "deleteAfterSeconds": 60 }),
            json!({}),
        ),
    ] {
        let mut old: Value = serde_json::from_slice(DEFINITION_JSON).unwrap();
        let mut expected = old["spec"].clone();
        for (spec, words) in [(&mut old["spec"], words), (&mut expected, meant)] {
            let spec = spec.as_object_mut().unwrap();
            spec.extend(words.as_object().unwrap().clone());
        }
        old["origins"] = origins;
        let vm = BackedUpVm::parse(old.to_string().as_bytes()).unwrap();
        assert_eq!(vm.spec, serde_json::from_value(expected).unwrap());
        assert_eq!(vm.origins, serde_json::from_value(from).unwrap());
    }
}

#[test]
fn the_series_key_identifies_its_owner() {
    let label = KeyLabel {
        series: manifest().series_dir(),
        project: "lab".parse().unwrap(),
        vm: "db".parse().unwrap(),
    };
    assert_eq!(label.with_key("KEY").as_str(), SERIES_KEY);
    assert_eq!(KeyLabel::of_key(SERIES_KEY), Ok(label));
    for wrong in ["", "KEY\n", "# created: today\nKEY\n"] {
        assert!(KeyLabel::of_key(wrong).is_err(), "{wrong}");
    }
}

#[test]
fn the_receipt_matches_its_fixture() {
    let received = Received {
        number: 3,
        at: UnixMillis(1_798_165_900_000),
        stays_until: UnixMillis(1_799_375_500_000),
        bytes: 28_311_552,
    };
    assert_eq!(serde_json::to_vec(&received).unwrap(), RECEIVED);
    assert_eq!(
        serde_json::from_slice::<Received>(RECEIVED).unwrap(),
        received
    );
}

#[test]
fn a_change_of_anything_is_noticed() {
    let text = str::from_utf8(MANIFEST).unwrap();
    let changed = text.replace("\"stopped\"", "\"powerCut\"");
    assert_eq!(
        Manifest::open(changed.as_bytes(), SIGNATURE),
        Err(ManifestError::BadSignature)
    );
    // Another node cannot sign in the name of this one.
    let other = SoftwareKey::from_secret(&[8; 32]).unwrap();
    let (bytes, signature) = manifest().sign(&other).unwrap();
    assert_eq!(
        Manifest::open(&bytes, &signature),
        Err(ManifestError::BadSignature)
    );
    let forged = Manifest {
        signer: other.public(),
        ..manifest()
    };
    let (bytes, signature) = forged.sign(&other).unwrap();
    assert_eq!(
        Manifest::open(&bytes, &signature),
        Err(ManifestError::BadSignature)
    );

    let manifest = manifest();
    let swapped = str::from_utf8(LIST).unwrap().replace("20479", "20478");
    assert_eq!(
        manifest.list("root", swapped.as_bytes()),
        Err(ManifestError::Changed("root.list".to_owned()))
    );
    assert_eq!(
        manifest.list("data", LIST),
        Err(ManifestError::Unlisted("data.list".to_owned()))
    );
    let elsewhere = Manifest {
        vm: VmId::new(UnixMillis(1), [9; 10]),
        ..manifest.clone()
    };
    let backup = BackupDir::new(manifest.backup, manifest.taken_at);
    assert_eq!(
        manifest.check_place(&manifest.series_dir(), &backup),
        Ok(())
    );
    assert_eq!(
        manifest.check_place(&elsewhere.series_dir(), &backup),
        Err(ManifestError::WrongPlace)
    );
}

#[test]
fn fields_of_a_newer_version_are_passed_over() {
    let mut json: serde_json::Value = serde_json::from_slice(MANIFEST).unwrap();
    json["how"] = json!("quiet");
    json["cameFrom"] = json!({ "node": "n_other" });
    json["disks"]["root"]["cbt"] = json!(true);
    let bytes = serde_json::to_vec(&json).unwrap();
    let signature = node().sign(roost_backup_core::DOMAIN, &bytes).unwrap();
    let signature = roost_backup_core::signature_to_der(&signature).unwrap();
    let read = Manifest::open(&bytes, &signature).unwrap();
    assert_eq!(read.how, HowTaken::Unknown);
    assert_eq!(read.disks, manifest().disks);

    let mut json: serde_json::Value = serde_json::from_slice(DEFINITION_JSON).unwrap();
    json["later"] = json!(1);
    json["identity"]["tpm"] = json!("x");
    json["spec"]["cpu"]["turbo"] = json!(true);
    json["has"] = json!(["cpu.later"]);
    let vm = BackedUpVm::parse(json.to_string().as_bytes()).unwrap();
    assert_eq!(vm.unknown, ["cpu.turbo".to_owned()].into());
    assert_eq!(vm.has.unknown, ["cpu.later".to_owned()].into());
}
