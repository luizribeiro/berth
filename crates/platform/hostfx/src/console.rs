use std::{
    fs::{File, OpenOptions},
    io,
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::Path,
    str,
};

use roost_privd_proto::ConsoleLog;
use roost_types::{Incarnation, VmId};
use rustix::fs::{FallocateFlags, OFlags, fallocate};

use crate::{
    HostError, Paths,
    accounts::{Ownership, vm_owner},
    error::Context,
    files::{Access, open_beneath},
};

/// A reader of the whole replay may still fall behind by this much.
const SLACK: u64 = 256 << 10;
const WINDOW: u64 = Ring::REPLAY + SLACK;
/// While a piece is written, it covers nothing that a reader may ask for.
const CAPACITY: u64 = WINDOW + Ring::PIECE as u64;
/// The incarnation as text, and how much was written in all.
const HEADER: usize = 64;
const TOTAL: usize = 56;

const CURRENT: &str = "console.ring";
/// What the run before wrote. A VM that crashed may already run again when somebody looks.
const BEFORE: &str = "console.before";
/// How often to begin again when the VM starts while somebody reads.
const ATTEMPTS: usize = 3;

/// The last output of a console, in a file, so that it outlives the proxy and the VMM. The file is on
/// a tmpfs. It belongs to the VM's account, so a VMM that was taken over can write anything into it.
pub struct Ring {
    file: File,
    written: u64,
}

impl Ring {
    /// The most output that a new reader can ask for.
    pub const REPLAY: u64 = 1 << 20;
    /// The most that one [`Ring::append`] takes.
    pub const PIECE: usize = 64 << 10;

    /// In the directory that only the VM's account may enter. Goes on where an earlier proxy of the
    /// same incarnation stopped.
    pub fn open(directory: &Path, incarnation: Incarnation) -> io::Result<Self> {
        let path = directory.join(CURRENT);
        if let Some((known, ring)) = Self::opened(&path)? {
            if known == owner(incarnation) {
                return Ok(ring);
            }
            // A run without any output, such as one that never began, tells nobody anything.
            if ring.written > 0 {
                // Of a short run, this frees most of the memory.
                if ring.written < CAPACITY {
                    ring.file.set_len(HEADER as u64 + ring.written)?;
                }
                std::fs::rename(&path, directory.join(BEFORE))?;
            } else {
                std::fs::remove_file(&path)?;
            }
        }
        let file = options().create_new(true).mode(0o600).open(&path)?;
        // Now, so that no later write can find the disk full.
        fallocate(&file, FallocateFlags::empty(), 0, HEADER as u64 + CAPACITY)?;
        file.write_all_at(&owner(incarnation), 0)?;
        Ok(Self { file, written: 0 })
    }

    /// One that is there, with the header of the run that wrote it.
    fn opened(path: &Path) -> io::Result<Option<([u8; TOTAL], Self)>> {
        let file = match options().open(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            file => file?,
        };
        // A crash may have come before the file had its size.
        if file.metadata()?.len() < HEADER as u64 {
            return Ok(Some(([0; TOTAL], Self { file, written: 0 })));
        }
        let (owner, ring) = Self::of_file(file)?;
        Ok(Some((owner, ring)))
    }

    fn of_file(file: File) -> io::Result<([u8; TOTAL], Self)> {
        let mut owner = [0; TOTAL];
        let mut total = [0; HEADER - TOTAL];
        let mut header = [0; HEADER];
        file.read_exact_at(&mut header, 0)?;
        owner.copy_from_slice(&header[..TOTAL]);
        total.copy_from_slice(&header[TOTAL..]);
        let written = u64::from_be_bytes(total);
        Ok((owner, Self { file, written }))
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
        self.written - bytes.min(Ring::REPLAY).min(self.written)
    }

    pub fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        debug_assert!(bytes.len() <= Ring::PIECE);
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

/// Works for a VM that is stopped, and disturbs none that runs. `None` if there is no output: a VM has
/// none before its first start since the host booted.
pub(crate) fn log(
    paths: &Paths,
    ownership: &Ownership,
    vm: &VmId,
    before: bool,
) -> Result<Option<ConsoleLog>, HostError> {
    let directory = paths.vm_private(vm);
    let name = if before { BEFORE } else { CURRENT };
    let path = directory.join(name);
    let damaged = || HostError::Invalid(format!("{} is damaged", path.display()));
    for _ in 0..ATTEMPTS {
        let file = match open_beneath(&directory, name, Access::Read) {
            Err(HostError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            file => file?,
        };
        let metadata = file.metadata().context("reading", path.display())?;
        // Or a hard link could make the caller read a file of somebody else.
        if !metadata.is_file() || !ownership.is_owner(vm_owner(paths, vm)?, &metadata) {
            return Err(damaged());
        }
        let Some((owner, output)) = last_output(file).context("reading", path.display())? else {
            continue;
        };
        let name = str::from_utf8(&owner).map_err(|_| damaged())?;
        let incarnation = name.trim_end_matches('\0').parse().map_err(|_| damaged())?;
        return Ok((!output.is_empty()).then_some(ConsoleLog {
            incarnation,
            output,
        }));
    }
    Err(HostError::Invalid(format!(
        "VM {vm} starts again and again while its console is read"
    )))
}

/// `None` if the file became another one's in between.
fn last_output(file: File) -> io::Result<Option<([u8; TOTAL], Vec<u8>)>> {
    let (owner, ring) = Ring::of_file(file)?;
    let first = ring.replay(Ring::REPLAY);
    let mut output = vec![0; usize::try_from(ring.end() - first).unwrap_or_default()];
    let mut done = 0;
    while done < output.len() {
        done += ring.read(first + done as u64, &mut output[done..])?;
    }
    let (now, ring) = Ring::of_file(ring.file)?;
    // The proxy goes on writing, and may have come round to where this began.
    let lost = usize::try_from(ring.start().saturating_sub(first)).unwrap_or(usize::MAX);
    output.drain(..lost.min(output.len()));
    Ok((now == owner).then_some((owner, output)))
}

fn options() -> OpenOptions {
    let mut options = OpenOptions::new();
    let flags = OFlags::NOFOLLOW.bits() as i32;
    options.read(true).write(true).custom_flags(flags);
    options
}

fn owner(incarnation: Incarnation) -> [u8; TOTAL] {
    let mut owner = [0; TOTAL];
    let name = incarnation.to_string();
    owner[..name.len()].copy_from_slice(name.as_bytes());
    owner
}

fn place(position: u64) -> u64 {
    HEADER as u64 + position % CAPACITY
}

fn until_wrap(position: u64) -> usize {
    usize::try_from(CAPACITY - position % CAPACITY).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use proptest::{collection::vec, prelude::*};
    use roost_types::UnixMillis;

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
        let mut ring = Ring::open(directory.path(), incarnation(1)).unwrap();
        ring.append(b"login: ").unwrap();
        let mut ring = Ring::open(directory.path(), incarnation(1)).unwrap();
        ring.append(b"root").unwrap();
        assert_eq!(all(&ring, ring.replay(Ring::REPLAY)), b"login: root");
        assert_eq!(all(&ring, ring.replay(4)), b"root");
        assert_eq!(all(&ring, ring.replay(0)), b"");

        let ring = Ring::open(directory.path(), incarnation(2)).unwrap();
        assert_eq!((ring.start(), ring.end()), (0, 0));
    }

    fn read(directory: &Path, name: &str) -> Option<(String, Vec<u8>)> {
        let file = File::open(directory.join(name)).ok()?;
        let (owner, output) = last_output(file).unwrap().unwrap();
        let owner = String::from_utf8(owner.to_vec()).unwrap();
        Some((owner.trim_end_matches('\0').to_owned(), output))
    }

    #[test]
    fn the_output_of_the_run_before_stays_unless_there_was_none() {
        let directory = tempfile::tempdir().unwrap();
        let directory = directory.path();
        let wrote = |seed, output: &[u8]| Some((incarnation(seed).to_string(), output.to_vec()));
        let run = |seed, output: &[u8]| {
            let mut ring = Ring::open(directory, incarnation(seed)).unwrap();
            ring.append(output).unwrap();
        };
        run(1, b"panic");
        assert_eq!(read(directory, CURRENT), wrote(1, b"panic"));
        assert_eq!(read(directory, BEFORE), None);
        run(2, b"");
        run(3, b"login: ");
        assert_eq!(read(directory, CURRENT), wrote(3, b"login: "));
        assert_eq!(read(directory, BEFORE), wrote(1, b"panic"));
        let kept = std::fs::metadata(directory.join(BEFORE)).unwrap().len();
        assert_eq!(kept, HEADER as u64 + 5, "it is memory of the host");
        run(4, b"");
        assert_eq!(read(directory, BEFORE), wrote(3, b"login: "));
    }

    #[test]
    fn a_ring_that_was_only_begun_is_made_again() {
        let directory = tempfile::tempdir().unwrap();
        for length in [0, 10, HEADER, HEADER + 100] {
            std::fs::write(directory.path().join(CURRENT), vec![0; length]).unwrap();
            let mut ring = Ring::open(directory.path(), incarnation(1)).unwrap();
            ring.append(b"login: ").unwrap();
            assert_eq!(all(&ring, 0), b"login: ");
        }
    }

    #[test]
    fn a_reader_gets_no_mixture_while_the_vm_writes() {
        let directory = tempfile::tempdir().unwrap();
        let mut ring = Ring::open(directory.path(), incarnation(1)).unwrap();
        let mut append = || {
            let from = ring.end();
            let piece: Vec<_> = (from..from + Ring::PIECE as u64)
                .map(|at| (at % 251) as u8)
                .collect();
            ring.append(&piece).unwrap();
        };
        (0..40).for_each(|_| append());
        let (_, output) = read(directory.path(), CURRENT).unwrap();
        assert_eq!(output.len() as u64, Ring::REPLAY);
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| (0..2000).for_each(|_| append()));
            while !writer.is_finished() {
                let (_, output) = read(directory.path(), CURRENT).unwrap();
                let goes_on = |pair: &[u8]| (u32::from(pair[0]) + 1) % 251 == u32::from(pair[1]);
                assert!(output.windows(2).all(goes_on));
            }
        });
    }

    #[test]
    fn a_link_is_not_followed() {
        let directory = tempfile::tempdir().unwrap();
        let elsewhere = directory.path().join("elsewhere");
        std::fs::write(&elsewhere, [0; 100]).unwrap();
        std::os::unix::fs::symlink(&elsewhere, directory.path().join(CURRENT)).unwrap();
        assert!(Ring::open(directory.path(), incarnation(1)).is_err());
        assert_eq!(std::fs::read(&elsewhere).unwrap(), [0; 100]);
    }

    /// The account of the VM can write there.
    #[test]
    fn a_forged_file_breaks_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let directory = directory.path();
        drop(Ring::open(directory, incarnation(1)).unwrap());
        for total in [u64::MAX, u64::MAX - 10, CAPACITY, WINDOW + 1] {
            let file = options().open(directory.join(CURRENT)).unwrap();
            file.write_all_at(&total.to_be_bytes(), TOTAL as u64)
                .unwrap();
            let mut ring = Ring::open(directory, incarnation(1)).unwrap();
            assert_eq!(ring.end(), total);
            ring.read(ring.start(), &mut [0; 100]).unwrap();
            assert_eq!(
                read(directory, CURRENT).unwrap().1.len() as u64,
                Ring::REPLAY
            );
            ring.append(&[1; Ring::PIECE]).unwrap();
            ring.read(ring.replay(Ring::REPLAY), &mut [0; 100]).unwrap();
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn the_window_holds_the_last_output(
            sizes in vec(0..=Ring::PIECE, 1..80),
            reopen in any::<prop::sample::Index>(),
        ) {
            let directory = tempfile::tempdir().unwrap();
            let mut ring = Ring::open(directory.path(), incarnation(1)).unwrap();
            let reopen = reopen.index(sizes.len());
            let mut everything = Vec::new();
            for (index, size) in sizes.into_iter().enumerate() {
                if index == reopen {
                    ring = Ring::open(directory.path(), incarnation(1)).unwrap();
                }
                let start = everything.len();
                everything.extend((start..start + size).map(|at| (at % 251) as u8));
                ring.append(&everything[start..]).unwrap();
            }
            prop_assert_eq!(ring.end(), everything.len() as u64);
            for from in [ring.start(), ring.replay(Ring::REPLAY), ring.replay(100)] {
                prop_assert!(all(&ring, from) == everything[from as usize..]);
            }
        }
    }
}
