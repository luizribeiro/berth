//! Space that is kept back. Guests share a disk with the store by default, and when they have filled
//! it, only berth can make room again: by stopping a VM or by deleting one, which it writes down
//! first.

use std::{
    cell::Cell,
    fs::{self, File},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use rustix::fs::{FallocateFlags, fallocate, statvfs};

const SIZE: u64 = 8 << 20;
/// Many times what one write needs. The guests can take whatever the reserve gives up, so it is no
/// more at once.
const PART: u64 = 512 << 10;
/// So much that the reserve does not come and go while the disk is filled.
const PLENTY: u64 = 64 << 20;

pub struct Reserve {
    path: PathBuf,
    /// In whole parts.
    kept: Cell<u64>,
    /// Some file systems promise no space to a file.
    is_possible: Cell<bool>,
}

impl Reserve {
    pub fn beside(database: &Path) -> Self {
        let path = database.with_extension("reserve");
        // A berthd that was killed while it made the file may have left one that holds nothing.
        let holds = |file: fs::Metadata| file.blocks().saturating_mul(512).min(file.len());
        let kept = path.metadata().map_or(0, holds).min(SIZE);
        Self {
            path,
            kept: Cell::new(kept - kept % PART),
            is_possible: true.into(),
        }
    }

    /// Takes back what was given up, as soon as nobody misses it.
    pub fn refill(&self) {
        if self.kept.get() < SIZE && self.is_possible.get() {
            self.refill_from(self.free());
        }
    }

    /// Makes sure that the next write has room, for as long as there is something left.
    pub fn give(&self) {
        if self.kept.get() > 0 {
            self.give_to(self.free());
        }
    }

    fn free(&self) -> Option<u64> {
        let stat = statvfs(self.path.parent().unwrap_or(&self.path)).ok()?;
        Some(stat.f_bavail.saturating_mul(stat.f_frsize))
    }

    fn refill_from(&self, free: Option<u64>) {
        if free.is_none_or(|free| free <= PLENTY) {
            return;
        }
        let Err(error) = self.make() else {
            return;
        };
        tracing::debug!(%error, "there is no whole reserve for a full disk");
        if error.kind() == io::ErrorKind::Unsupported {
            let _ = fs::remove_file(&self.path);
            self.kept.set(0);
            self.is_possible.set(false);
        }
    }

    fn give_to(&self, free: Option<u64>) {
        if free.is_none_or(|free| free >= PART) {
            return;
        }
        let kept = self.kept.get() - PART;
        let shrunk = File::options()
            .write(true)
            .open(&self.path)
            .and_then(|file| file.set_len(kept));
        match shrunk {
            Ok(()) => tracing::warn!(left = kept, "the disk is full; berth uses its reserve"),
            Err(error) => tracing::warn!(%error, "the disk is full; berth cannot use its reserve"),
        }
        self.kept.set(kept);
    }

    fn make(&self) -> io::Result<()> {
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&self.path)?;
        while self.kept.get() < SIZE {
            let kept = self.kept.get();
            // One by one, because btrfs frees nothing of what it was asked for at once until all of it
            // is given up.
            fallocate(&file, FallocateFlags::empty(), kept, PART)?;
            self.kept.set(kept + PART);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_disk_gets_the_reserve_in_parts_and_gives_it_back() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("berth.reserve");
        let kept = || (path.metadata()).map_or(0, |file| file.blocks() * 512 / PART);
        let reserve = Reserve::beside(&directory.path().join("berth.db"));
        reserve.refill_from(Some(PLENTY));
        assert_eq!(kept(), 0, "berth does not take the last of a disk");
        reserve.refill_from(Some(PLENTY + 1));
        assert_eq!(kept(), 16);
        reserve.give_to(Some(PART));
        assert_eq!(kept(), 16);
        for left in [15, 14] {
            reserve.give_to(Some(PART - 1));
            assert_eq!(kept(), left);
        }

        // Another berthd finds what the last one kept.
        let reserve = Reserve::beside(&directory.path().join("berth.db"));
        for left in (0..14).rev() {
            reserve.give_to(Some(0));
            assert_eq!(kept(), left);
        }
        reserve.give();
        reserve.refill_from(Some(PLENTY + 1));
        assert_eq!(kept(), 16);
    }

    #[test]
    fn a_reserve_that_cannot_be_made_now_is_made_later() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("berth.reserve");
        let reserve = Reserve::beside(&directory.path().join("berth.db"));
        fs::create_dir(&path).unwrap();
        reserve.refill_from(Some(PLENTY + 1));
        assert_eq!(reserve.kept.get(), 0);
        fs::remove_dir(&path).unwrap();
        reserve.refill_from(Some(PLENTY + 1));
        assert_eq!(reserve.kept.get(), SIZE);
    }

    #[test]
    fn a_file_that_holds_nothing_is_no_reserve() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("berth.reserve");
        File::create(&path).unwrap().set_len(SIZE).unwrap();
        let reserve = Reserve::beside(&directory.path().join("berth.db"));
        assert_eq!(reserve.kept.get(), 0);
        reserve.refill_from(Some(PLENTY + 1));
        assert!(path.metadata().unwrap().blocks() * 512 >= SIZE);
    }
}
