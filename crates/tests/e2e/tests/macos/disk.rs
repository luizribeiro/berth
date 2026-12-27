use std::{
    collections::BTreeMap,
    fs::File,
    io::Read,
    os::unix::fs::{FileExt, MetadataExt},
};

use roost_types::{ARM_VIRT_FLASH_BANK_BYTES, VZ_EFI_VARIABLE_STORE_BYTES};
use rustix::fs::{Mode, OFlags, open};
use sha2::{Digest, Sha256};

use super::*;

const MIB: u64 = 1 << 20;

pub(super) fn owned_file(path: &Path, write: bool) -> File {
    let access = if write { OFlags::RDWR } else { OFlags::RDONLY };
    let flags = access | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOFOLLOW;
    let file = File::from(
        open(path, flags, Mode::empty()).unwrap_or_else(|error| panic!("open {path:?}: {error}")),
    );
    let info = file.metadata().unwrap();
    assert!(
        info.is_file() && info.nlink() == 1 && info.uid() == rustix::process::getuid().as_raw(),
        "{path:?}"
    );
    file
}

pub(super) fn read_owned(path: &Path, limit: usize) -> Vec<u8> {
    let f = owned_file(path, false);
    let mut bytes = Vec::new();
    (&f).take(limit as u64).read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes.len() as u64, f.metadata().unwrap().len(), "{path:?}");
    bytes
}

pub(super) fn digest(file: &File) -> String {
    let mut hash = Sha256::new();
    let mut buffer = vec![0; MIB as usize];
    let mut offset = 0;
    loop {
        let n = file.read_at(&mut buffer, offset).unwrap();
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
        offset += n as u64;
    }
    assert_eq!(offset, file.metadata().unwrap().len());
    roost_types::Sha256::new(hash.finalize().into()).to_string()
}

fn beneath(state: &Path, child: &Path) {
    assert_eq!(
        child.canonicalize().unwrap(),
        state
            .canonicalize()
            .unwrap()
            .join(child.strip_prefix(state).unwrap())
    );
}

pub(super) fn volume_records(state: &Path, uid: &str) -> Vec<(String, PathBuf)> {
    let volumes = state.join("pools/default/volumes");
    beneath(state, &volumes);
    let mut found = Vec::new();
    for entry in fs::read_dir(volumes).unwrap() {
        let record = entry.unwrap().path();
        if !record.extension().is_some_and(|ext| ext == "toml") {
            continue;
        }
        let bytes = read_owned(&record, 4096);
        let text = std::str::from_utf8(&bytes).unwrap();
        if !text.contains(&format!("vm = \"{uid}\"\n")) {
            continue;
        }
        for kind in ["disk", "nvram"] {
            if text
                .lines()
                .any(|line| line == format!("purpose = \"{kind}\""))
            {
                assert_eq!(
                    text,
                    format!("v = 1\nvm = \"{uid}\"\npurpose = \"{kind}\"\nformat = \"raw\"\n")
                );
                found.push((kind.to_owned(), record.with_extension("")));
            }
        }
    }
    found
}

pub(super) fn storage(
    state: &Path,
    uid: &str,
    backend: &str,
) -> BTreeMap<String, (String, String)> {
    inspect_storage(state, uid, backend, digest)
}

pub(super) fn inspect_storage<T>(
    state: &Path,
    uid: &str,
    backend: &str,
    observe: impl Fn(&File) -> T,
) -> BTreeMap<String, (String, T)> {
    let mut found = BTreeMap::new();
    for (kind, path) in volume_records(state, uid) {
        let expected = match (kind.as_str(), backend) {
            ("disk", _) => 1 << 30,
            ("nvram", "vz") => VZ_EFI_VARIABLE_STORE_BYTES,
            ("nvram", "qemu") => ARM_VIRT_FLASH_BANK_BYTES,
            _ => panic!("unexpected {kind} on {backend}"),
        };
        let file = owned_file(&path, false);
        assert_eq!(file.metadata().unwrap().len(), expected);
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        assert!(found.insert(kind, (name, observe(&file))).is_none());
    }
    assert_eq!(found.len(), 2, "expected a disk and EFI store");
    found
}

pub(super) fn check_efi(source: &File, alpine: bool) -> u64 {
    let check = |offset, expected: &[u8]| {
        let mut actual = vec![0; expected.len()];
        source.read_exact_at(&mut actual, offset).unwrap();
        assert_eq!(actual, expected, "unexpected EFI fixture");
    };
    let size = source.metadata().unwrap().len();
    if alpine {
        assert_eq!(size, 256 * MIB);
        check(512, b"EFI PART");
        check(97 * MIB + 1080, b"\x53\xef");
    } else {
        assert_eq!(size, 97 * MIB);
        check(MIB + 3, b"ROOST   ");
    }
    size
}

pub(super) fn seed_efi(state: &Path, uid: &str, image: &Path, alpine: bool) {
    assert_eq!(uuid::Uuid::parse_str(uid).unwrap().to_string(), uid);
    let path = state.join("vm").join(uid).join("lock");
    beneath(state, &path);
    // The VM must not start between checking the blank disk and syncing its boot image.
    let guard = owned_file(&path, false);
    guard.try_lock().unwrap();
    assert_eq!(guard.metadata().unwrap().nlink(), 1);
    let source = owned_file(image, false);
    let size = check_efi(&source, alpine);
    let mut disks = volume_records(state, uid)
        .into_iter()
        .filter(|(kind, _)| kind == "disk");
    let (_, file) = disks.next().unwrap();
    assert!(disks.next().is_none());
    let disk = owned_file(&file, true);
    let info = disk.metadata().unwrap();
    assert_eq!(info.len(), 1 << 30);
    assert_eq!(info.blocks(), 0);
    let mut buf = vec![0; MIB as usize];
    for offset in (0..size).step_by(buf.len()) {
        source.read_exact_at(&mut buf, offset).unwrap();
        disk.write_all_at(&buf, offset).unwrap();
    }
    disk.sync_all().unwrap();
}
