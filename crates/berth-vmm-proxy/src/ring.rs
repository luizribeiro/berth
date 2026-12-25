use std::{
    fs::{File, OpenOptions},
    io,
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::Path,
};

use berth_types::Incarnation;
use rustix::fs::{FallocateFlags, OFlags, fallocate};

/// The most output that a new reader can ask for.
pub const REPLAY: u64 = 1 << 20;
/// The most that one [`Ring::append`] takes.
pub const PIECE: usize = 64 << 10;

/// A reader of the whole replay may still fall behind by this much.
const SLACK: u64 = 256 << 10;
const WINDOW: u64 = REPLAY + SLACK;
/// While a piece is written, it covers nothing that a reader may ask for.
const CAPACITY: u64 = WINDOW + PIECE as u64;
/// The incarnation as text, and how much was written in all.
const HEADER: usize = 64;
const TOTAL: usize = 56;

/// The last output of a console, in a file, so that it outlives a crash of the proxy. The file is on
/// a tmpfs. It belongs to the VM's account, so a VMM that was taken over can write anything into it.
pub struct Ring {
    file: File,
    written: u64,
}

impl Ring {
    /// Goes on where an earlier proxy of the same incarnation stopped.
    pub fn open(path: &Path, incarnation: Incarnation) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(OFlags::NOFOLLOW.bits() as i32)
            .open(path)?;
        // Now, so that no later write can find the disk full.
        fallocate(&file, FallocateFlags::empty(), 0, HEADER as u64 + CAPACITY)?;
        let mut owner = [0; TOTAL];
        let name = incarnation.to_string();
        owner[..name.len()].copy_from_slice(name.as_bytes());
        let mut header = [0; HEADER];
        file.read_exact_at(&mut header, 0)?;
        let (known, total) = header.split_at(TOTAL);
        let mut written = 0;
        if known == owner {
            written = total
                .iter()
                .fold(0, |total, byte| total << 8 | u64::from(*byte));
        } else {
            header[..TOTAL].copy_from_slice(&owner);
            header[TOTAL..].fill(0);
            file.write_all_at(&header, 0)?;
        }
        Ok(Self { file, written })
    }

    /// How much was written in all, which is where the next output goes.
    pub const fn end(&self) -> u64 {
        self.written
    }

    /// The oldest position that can still be read.
    pub const fn start(&self) -> u64 {
        self.written.saturating_sub(WINDOW)
    }

    /// Where a reader begins that wants this much of the past.
    pub fn replay(&self, bytes: u64) -> u64 {
        self.written - bytes.min(REPLAY).min(self.written)
    }

    pub fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        debug_assert!(bytes.len() <= PIECE);
        let (first, second) = bytes.split_at(bytes.len().min(until_wrap(self.written)));
        self.file.write_all_at(first, place(self.written))?;
        self.file.write_all_at(second, HEADER as u64)?;
        self.written = self.written.wrapping_add(bytes.len() as u64);
        // Last, so that a proxy that dies in between leaves the old window as it was.
        self.file
            .write_all_at(&self.written.to_be_bytes(), TOTAL as u64)
    }

    /// What is there from this position on, as far as it fits.
    pub fn read(&self, from: u64, buffer: &mut [u8]) -> io::Result<usize> {
        let there = usize::try_from(self.written.saturating_sub(from)).unwrap_or(usize::MAX);
        let count = there.min(buffer.len()).min(until_wrap(from));
        self.file.read_exact_at(&mut buffer[..count], place(from))?;
        Ok(count)
    }
}

fn place(position: u64) -> u64 {
    HEADER as u64 + position % CAPACITY
}

fn until_wrap(position: u64) -> usize {
    usize::try_from(CAPACITY - position % CAPACITY).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use berth_types::UnixMillis;
    use proptest::{collection::vec, prelude::*};

    use super::*;

    fn incarnation(seed: u8) -> Incarnation {
        Incarnation::new(UnixMillis(1), [seed; 10])
    }

    fn all(ring: &Ring, mut from: u64) -> Vec<u8> {
        let mut output = Vec::new();
        let mut buffer = [0; 1000];
        while from < ring.end() {
            let count = ring.read(from, &mut buffer).unwrap();
            output.extend(&buffer[..count]);
            from += count as u64;
        }
        output
    }

    #[test]
    fn output_outlives_the_process_but_not_the_vmm() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ring");
        let mut ring = Ring::open(&path, incarnation(1)).unwrap();
        ring.append(b"login: ").unwrap();
        let mut ring = Ring::open(&path, incarnation(1)).unwrap();
        ring.append(b"root").unwrap();
        assert_eq!(all(&ring, ring.replay(REPLAY)), b"login: root");
        assert_eq!(all(&ring, ring.replay(4)), b"root");
        assert_eq!(all(&ring, ring.replay(0)), b"");

        let ring = Ring::open(&path, incarnation(2)).unwrap();
        assert_eq!((ring.start(), ring.end()), (0, 0));
    }

    #[test]
    fn a_link_is_not_followed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ring");
        std::os::unix::fs::symlink(directory.path().join("elsewhere"), &path).unwrap();
        assert!(Ring::open(&path, incarnation(1)).is_err());
    }

    /// The account of the VM can write there.
    #[test]
    fn a_forged_file_breaks_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ring");
        drop(Ring::open(&path, incarnation(1)).unwrap());
        for total in [u64::MAX, u64::MAX - 10, CAPACITY, WINDOW + 1] {
            let file = OpenOptions::new().write(true).open(&path).unwrap();
            file.write_all_at(&total.to_be_bytes(), TOTAL as u64)
                .unwrap();
            let mut ring = Ring::open(&path, incarnation(1)).unwrap();
            assert_eq!(ring.end(), total);
            ring.read(ring.start(), &mut [0; 100]).unwrap();
            ring.append(&[1; PIECE]).unwrap();
            ring.read(ring.replay(REPLAY), &mut [0; 100]).unwrap();
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn the_window_holds_the_last_output(
            sizes in vec(0..=PIECE, 1..80),
            reopen in any::<prop::sample::Index>(),
        ) {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("ring");
            let mut ring = Ring::open(&path, incarnation(1)).unwrap();
            let reopen = reopen.index(sizes.len());
            let mut everything = Vec::new();
            for (index, size) in sizes.into_iter().enumerate() {
                if index == reopen {
                    ring = Ring::open(&path, incarnation(1)).unwrap();
                }
                let start = everything.len();
                everything.extend((start..start + size).map(|at| (at % 251) as u8));
                ring.append(&everything[start..]).unwrap();
            }
            prop_assert_eq!(ring.end(), everything.len() as u64);
            for from in [ring.start(), ring.replay(REPLAY), ring.replay(100)] {
                prop_assert!(all(&ring, from) == everything[from as usize..]);
            }
        }
    }
}
