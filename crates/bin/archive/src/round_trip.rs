//! What is read comes back the same, and nothing else does.

use std::{
    collections::BTreeMap,
    fs::File,
    io::Write as _,
    os::{fd::IntoRawFd as _, unix::net::UnixStream},
    path::Path,
    thread,
};

use berth_age::{Key, Recipients};
use berth_backup_core::{
    piece_size,
    wire::{self, Content, FromArchive, Secret, ToArchive},
};
use berth_types::Blake3;

use crate::{DiskFiles, Site, Work, serve};

const MIB: usize = 1 << 20;

/// By disk and part.
type Pieces = BTreeMap<(u32, u64), Vec<u8>>;

fn site(files: Vec<File>) -> Site {
    Site {
        directory: "/nonexistent".into(),
        qemu: "/nonexistent".into(),
        disks: files
            .into_iter()
            .map(|file| DiskFiles::Raw(file.into_raw_fd()))
            .collect(),
    }
}

struct Taken {
    sizes: Vec<u64>,
    pieces: Pieces,
    digests: BTreeMap<(u32, u64), Blake3>,
    same: Vec<(u32, u64)>,
}

fn take(paths: &[&Path], key: &Key, known: &BTreeMap<(u32, u64), Blake3>) -> Taken {
    let files = paths.iter().map(|path| File::open(path).unwrap());
    let site = site(files.collect());
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    let reader = thread::spawn(move || {
        serve(Work::Read, &site, &theirs).unwrap();
    });
    for (&(disk, part), &digest) in known {
        let parts = vec![(part, digest)];
        wire::send(&mut ours, &ToArchive::Known { disk, parts }, &[]).unwrap();
    }
    let (recipient, digest_key) = (key.recipient(), [3; 32]);
    let job = ToArchive::Read {
        recipient,
        digest_key,
    };
    wire::send(&mut ours, &job, &[]).unwrap();
    let mut taken = Taken {
        sizes: Vec::new(),
        pieces: Pieces::new(),
        digests: BTreeMap::new(),
        same: Vec::new(),
    };
    loop {
        match wire::receive(&mut ours).unwrap() {
            (FromArchive::Disk { size, .. }, _) => taken.sizes.push(size),
            (FromArchive::Same { disk, part }, _) => taken.same.push((disk, part)),
            (FromArchive::Piece { disk, part, digest }, sealed) => {
                taken.digests.insert((disk, part), digest);
                taken.pieces.insert((disk, part), sealed);
            }
            (FromArchive::End, _) => break,
            (FromArchive::Failed(reason), _) => panic!("{reason}"),
        }
    }
    reader.join().unwrap();
    taken
}

fn put(paths: &[&Path], key: &Key, sizes: &[u64], pieces: &Pieces) -> anyhow::Result<()> {
    restore(paths, key, sizes, pieces, false)
}

fn restore(
    paths: &[&Path],
    key: &Key,
    sizes: &[u64],
    pieces: &Pieces,
    efi: bool,
) -> anyhow::Result<()> {
    let files = paths.iter().map(|path| {
        let options = File::options().read(true).write(true).open(path);
        options.unwrap()
    });
    let site = site(files.collect());
    let door = Key::generate();
    let recipient = door.recipient();
    let sealed = Recipients::parse([recipient.as_str()]).unwrap();
    let job = ToArchive::Write {
        door: Secret(door.secret().to_string()),
        series: sealed.seal(key.secret().as_bytes()).unwrap(),
        disks: sizes
            .iter()
            .enumerate()
            .map(|(i, size)| Content {
                size: *size,
                chunk: piece_size(*size),
                same_size: efi && i + 1 == sizes.len(),
            })
            .collect(),
    };
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    thread::scope(|scope| {
        let writer = scope.spawn(move || serve(Work::Write, &site, &theirs));
        // The other side may hang up as soon as something is wrong.
        let sent = wire::send(&mut ours, &job, &[]).and_then(|()| {
            for (&(disk, part), piece) in pieces {
                wire::send(&mut ours, &ToArchive::Piece { disk, part }, piece)?;
            }
            wire::send(&mut ours, &ToArchive::End, &[])
        });
        let written = writer.join().unwrap();
        written.and(sent.map_err(Into::into))
    })
}

#[test]
fn efi_size_mismatch_preserves_the_firmware_and_on_mac_refuses_the_whole_restore() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("root");
    let vars = directory.path().join("vars");
    std::fs::write(&root, [7; 4096]).unwrap();
    std::fs::write(&vars, [9; 4096]).unwrap();
    for size in [2048, 8192] {
        let result = restore(
            &[&root, &vars],
            &Key::generate(),
            &[4096, size],
            &Pieces::new(),
            true,
        );
        if cfg!(target_os = "macos") {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("backup EFI format")
            );
            assert_eq!(std::fs::read(&root).unwrap(), [7; 4096]);
        } else {
            result.unwrap();
            assert_eq!(std::fs::read(&root).unwrap(), [0; 4096]);
        }
        assert_eq!(std::fs::read(&vars).unwrap(), [9; 4096]);
    }
}

#[test]
fn disks_come_back_as_they_were() {
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name);
    let (root, vars) = (path("root"), path("vars"));
    // Data, a hole, zeros that were written, and an end that is not at the end of a piece.
    let mut content: Vec<u8> = (0..2 * MIB).map(|at| (at / 7 % 251) as u8).collect();
    content.resize(9 * MIB, 0);
    content.extend(vec![5; 12_345]);
    let mut file = File::create(&root).unwrap();
    file.write_all(&content[..2 * MIB]).unwrap();
    file.write_all(&vec![0; MIB]).unwrap();
    file.set_len(9 * MIB as u64).unwrap();
    std::io::Seek::seek(&mut file, std::io::SeekFrom::End(0)).unwrap();
    file.write_all(&content[9 * MIB..]).unwrap();
    std::fs::write(&vars, [1; 540_672]).unwrap();

    let key = Key::generate();
    let taken = take(&[&root, &vars], &key, &BTreeMap::new());
    assert_eq!(taken.sizes, [content.len() as u64, 540_672]);
    let parts: Vec<_> = taken.pieces.keys().copied().collect();
    assert_eq!(parts, [(0, 0), (0, 1), (0, 9), (1, 0)]);
    let stored: usize = taken.pieces.values().map(Vec::len).sum();
    assert!(stored < MIB, "{stored}");

    // The target is larger, and has something on it.
    let (new_root, new_vars) = (path("new-root"), path("new-vars"));
    std::fs::write(&new_root, vec![9; 12 * MIB]).unwrap();
    std::fs::write(&new_vars, [9; 540_672]).unwrap();
    put(&[&new_root, &new_vars], &key, &taken.sizes, &taken.pieces).unwrap();
    let mut expected = content.clone();
    expected.resize(12 * MIB, 0);
    assert!(std::fs::read(&new_root).unwrap() == expected);
    assert!(std::fs::read(&new_vars).unwrap() == [1; 540_672]);

    // Only what changed is sent again.
    file.set_len(content.len() as u64 - 1).unwrap();
    let again = take(&[&root, &vars], &key, &taken.digests);
    let parts: Vec<_> = again.pieces.keys().copied().collect();
    assert_eq!(parts, [(0, 9)]);
    let mut same = again.same;
    same.sort_unstable();
    assert_eq!(same, [(0, 0), (0, 1), (1, 0)]);
}

#[test]
fn a_piece_that_is_not_right_ends_a_restore() {
    let directory = tempfile::tempdir().unwrap();
    let (from, to) = (directory.path().join("from"), directory.path().join("to"));
    std::fs::write(&from, vec![5; 3 * MIB]).unwrap();
    std::fs::write(&to, vec![0; 3 * MIB]).unwrap();
    let key = Key::generate();
    let taken = take(&[&from], &key, &BTreeMap::new());
    let write = |key: &Key, sizes: &[u64], change: &dyn Fn(&mut Pieces)| {
        let mut pieces = taken.pieces.clone();
        change(&mut pieces);
        put(&[&to], key, sizes, &pieces)
    };
    write(&key, &taken.sizes, &|_| {}).unwrap();
    write(&key, &[4 * MIB as u64], &|_| {}).unwrap_err();
    write(&Key::generate(), &taken.sizes, &|_| {}).unwrap_err();
    write(&key, &taken.sizes, &|pieces| {
        let piece = pieces.get_mut(&(0, 1)).unwrap();
        *piece.last_mut().unwrap() ^= 1;
    })
    .unwrap_err();
    write(&key, &taken.sizes, &|pieces| {
        let piece = pieces[&(0, 1)].clone();
        pieces.insert((0, 3), piece);
    })
    .unwrap_err();
    // Shorter than its place.
    write(&key, &taken.sizes, &|pieces| {
        let recipient = key.recipient();
        let packed = zstd::bulk::compress(b"short", 3).unwrap();
        let sealed = Recipients::parse([recipient.as_str()])
            .unwrap()
            .seal(&packed);
        pieces.insert((0, 1), sealed.unwrap());
    })
    .unwrap_err();
}

#[test]
fn pieces_that_are_ready_at_once_stay_apart() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("root");
    // Hardly smaller when compressed, so each is more than a socket takes at a time.
    let mut state = 1_u64;
    let content: Vec<u8> = std::iter::repeat_with(|| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        state.to_be_bytes()[0]
    })
    .take(24 * MIB)
    .collect();
    std::fs::write(&root, &content).unwrap();
    let key = Key::generate();
    let taken = take(&[&root], &key, &BTreeMap::new());
    assert_eq!(taken.pieces.len(), 24);
    let target = directory.path().join("target");
    File::create(&target).unwrap().set_len(24 << 20).unwrap();
    put(&[&target], &key, &taken.sizes, &taken.pieces).unwrap();
    assert!(std::fs::read(&target).unwrap() == content);
}
