//! Content that nobody has verified yet.

use std::{
    fs::File,
    io::SeekFrom,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use berth_api::{ImageState, Problem, ProblemCode};
use berth_types::{GiB, Name, Sha256};
use sha2::Digest as _;
use tokio::{
    io::{AsyncSeekExt, AsyncWriteExt},
    time::Instant,
};

use crate::internal;

/// Room that stays free for the VMs of the node.
const RESERVE: u64 = 1 << 30;
const CHECK_SPACE_EVERY: u64 = 64 << 20;
/// A sender of nothing is given up on after this time.
pub const STALLED: Duration = Duration::from_secs(60);
/// Only so many images arrive at a time, so nobody may hold a place with a trickle of bytes.
const PACE_EVERY: Duration = Duration::from_secs(60);
const LEAST_PACE: u64 = 1 << 20;
const LONGEST: Duration = Duration::from_secs(24 * 3600);
const PREFIX: &str = "incoming-";

/// What others may know about content that is on its way.
#[derive(Default)]
pub struct Transfer {
    received: AtomicU64,
    arrived: AtomicBool,
}

impl Transfer {
    pub fn state(&self) -> ImageState {
        if self.arrived.load(Ordering::Relaxed) {
            ImageState::Verifying
        } else {
            ImageState::Downloading {
                received: self.received.load(Ordering::Relaxed),
            }
        }
    }
}

/// A file in the staging directory of a pool, removed when dropped.
pub struct Staged {
    path: StagingPath,
    file: tokio::fs::File,
    hash: sha2::Sha256,
    transfer: Arc<Transfer>,
    size: u64,
    written_end: u64,
    most: GiB,
    space_checked_at: u64,
    began: Instant,
    /// When the pace was looked at last, and the size then.
    paced: (Instant, u64),
}

/// A verified staging file whose writer has been closed.
pub struct VerifiedStage {
    path: StagingPath,
    pub size: u64,
}

struct StagingPath {
    directory: PathBuf,
    name: Name,
}

impl Staged {
    pub async fn create(
        directory: PathBuf,
        transfer: Arc<Transfer>,
        most: GiB,
    ) -> Result<Self, Problem> {
        let name = format!("{PREFIX}{:016x}", rand::random::<u64>());
        let name: Name = name
            .parse()
            .map_err(|_| internal("a staged file has no valid name"))?;
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        let file = options.open(directory.join(name.as_str())).await;
        let now = Instant::now();
        let staged = Self {
            file: file.map_err(unwritable)?,
            path: StagingPath { directory, name },
            hash: sha2::Sha256::new(),
            transfer,
            size: 0,
            written_end: 0,
            most,
            space_checked_at: 0,
            began: now,
            paced: (now, 0),
        };
        staged.check_space(0)?;
        Ok(staged)
    }

    /// Reserve space for both logical copies even when a filesystem stores holes.
    fn check_space(&self, expected: u64) -> Result<(), Problem> {
        let stat =
            rustix::fs::statvfs(&self.path.directory).map_err(|error| unwritable(error.into()))?;
        let free = stat.f_bavail.saturating_mul(stat.f_frsize);
        let total = expected.max(self.size);
        let needed = (total - self.size)
            .saturating_add(total)
            .saturating_add(RESERVE);
        if free < needed {
            let detail = "the storage pool has too little space for the image";
            return Err(Problem::new(ProblemCode::NoCapacity, detail));
        }
        Ok(())
    }

    fn check_size(&self, size: u64) -> Result<(), Problem> {
        if size > self.most.0.saturating_mul(1 << 30) {
            let detail = format!("an image may take {} GiB on this node", self.most);
            return Err(Problem::new(ProblemCode::TooLarge, detail));
        }
        Ok(())
    }

    /// Fails early if the content cannot fit.
    pub fn expect(&self, size: u64) -> Result<(), Problem> {
        self.check_size(size)?;
        self.check_space(size)
    }

    fn check_pace(&mut self) -> Result<(), Problem> {
        let (last, size) = self.paced;
        if last.elapsed() < PACE_EVERY {
            return Ok(());
        }
        if self.size - size < LEAST_PACE || self.began.elapsed() > LONGEST {
            let detail = "the image arrives too slowly";
            return Err(Problem::new(ProblemCode::Timeout, detail));
        }
        self.paced = (Instant::now(), self.size);
        Ok(())
    }

    /// A bounded local conversion can spend minutes between writes verifying its source
    /// or scanning holes. Its output rate says nothing about its progress.
    pub async fn write_local(&mut self, bytes: &[u8]) -> Result<(), Problem> {
        self.append(bytes, false, false).await
    }

    pub async fn write_expanded_raw(&mut self, bytes: &[u8]) -> Result<(), Problem> {
        let zero = bytes.iter().all(|&byte| byte == 0);
        self.append(bytes, false, zero).await
    }

    pub async fn write(&mut self, bytes: &[u8]) -> Result<(), Problem> {
        self.append(bytes, true, false).await
    }

    async fn append(&mut self, bytes: &[u8], check_pace: bool, hole: bool) -> Result<(), Problem> {
        let start = self.size;
        self.size = self.size.saturating_add(bytes.len() as u64);
        self.check_size(self.size)?;
        if check_pace {
            self.check_pace()?;
        }
        if self.size - self.space_checked_at >= CHECK_SPACE_EVERY {
            self.space_checked_at = self.size;
            self.check_space(self.size)?;
        }
        self.hash.update(bytes);
        if !hole && !bytes.is_empty() {
            // Consecutive zero buffers need only one seek when data resumes.
            if start != self.written_end {
                self.file
                    .seek(SeekFrom::Start(start))
                    .await
                    .map_err(unwritable)?;
            }
            self.file.write_all(bytes).await.map_err(unwritable)?;
            self.written_end = self.size;
        }
        self.transfer.received.store(self.size, Ordering::Relaxed);
        Ok(())
    }

    pub fn digest(&self) -> Sha256 {
        Sha256::new(self.hash.clone().finalize().into())
    }

    pub async fn finish(mut self, expected: &Sha256) -> Result<VerifiedStage, Problem> {
        self.transfer.arrived.store(true, Ordering::Relaxed);
        self.file.flush().await.map_err(unwritable)?;
        let digest = Sha256::new(self.hash.finalize().into());
        if digest != *expected {
            let detail = format!("the content has the digest {digest} and not {expected}");
            return Err(Problem::new(ProblemCode::Unprocessable, detail));
        }
        if self.written_end != self.size {
            self.file.set_len(self.size).await.map_err(unwritable)?;
        }
        // Inspection and host admission must see the same bytes that were hashed.
        drop(self.file);
        Ok(VerifiedStage {
            path: self.path,
            size: self.size,
        })
    }
}

impl VerifiedStage {
    pub fn name(&self) -> &Name {
        &self.path.name
    }

    pub fn open(&self) -> Result<File, Problem> {
        File::open(self.path.file()).map_err(unwritable)
    }
}

impl StagingPath {
    fn file(&self) -> PathBuf {
        self.directory.join(self.name.as_str())
    }
}

impl Drop for StagingPath {
    fn drop(&mut self) {
        // Whoever admits the file removes it already.
        let _ = std::fs::remove_file(self.file());
    }
}

/// Removes what a crash left behind. Nothing may be staged here at the same time.
pub fn clean(directory: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(PREFIX) {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

fn unwritable(error: std::io::Error) -> Problem {
    use std::io::ErrorKind::{QuotaExceeded, StorageFull};
    let code = match error.kind() {
        StorageFull | QuotaExceeded => ProblemCode::NoCapacity,
        _ => ProblemCode::Internal,
    };
    Problem::new(code, format!("staging an image: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn staged(directory: &Path) -> Staged {
        let transfer = Arc::default();
        Staged::create(directory.to_owned(), transfer, GiB(1))
            .await
            .unwrap()
    }

    fn count(directory: &Path) -> usize {
        std::fs::read_dir(directory).unwrap().count()
    }

    #[tokio::test]
    async fn only_the_expected_content_is_accepted() {
        let directory = tempfile::tempdir().unwrap();
        let mut image = staged(directory.path()).await;
        image.write(b"one").await.unwrap();
        image.write(b"two").await.unwrap();
        let arriving = ImageState::Downloading { received: 6 };
        assert_eq!(image.transfer.state(), arriving);
        let transfer = Arc::clone(&image.transfer);
        let verified = image.finish(&Sha256::of(b"onetwo")).await.unwrap();
        assert_eq!(verified.size, 6);
        assert_eq!(transfer.state(), ImageState::Verifying);
        let input = verified.open().unwrap();
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut &input, &mut bytes).unwrap();
        assert_eq!(bytes, b"onetwo");
        let flags = rustix::fs::fcntl_getfl(&input).unwrap();
        assert_eq!(
            flags & rustix::fs::OFlags::ACCMODE,
            rustix::fs::OFlags::RDONLY
        );
        assert_eq!(count(directory.path()), 1);
        drop(verified);
        assert_eq!(count(directory.path()), 0);

        let mut image = staged(directory.path()).await;
        image.write(b"one").await.unwrap();
        let problem = image.finish(&Sha256::of(b"onetwo")).await.err().unwrap();
        assert_eq!(problem.status, 422);
    }

    #[tokio::test]
    async fn nothing_stays_behind() {
        let directory = tempfile::tempdir().unwrap();
        let mut image = staged(directory.path()).await;
        image.write(b"one").await.unwrap();
        assert_eq!(count(directory.path()), 1);
        drop(image);
        assert_eq!(count(directory.path()), 0);

        std::mem::forget(staged(directory.path()).await);
        std::fs::write(directory.path().join("other"), "").unwrap();
        clean(directory.path()).unwrap();
        assert_eq!(count(directory.path()), 1);
    }

    #[tokio::test]
    async fn verifying_a_local_source_and_skipping_holes_need_not_emit_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let mut image = staged(directory.path()).await;
        tokio::time::pause();
        tokio::time::advance(2 * PACE_EVERY).await;
        image.write_local(b"one").await.unwrap();
        tokio::time::advance(PACE_EVERY).await;
        image.write_local(b"two").await.unwrap();
        assert_eq!(image.finish(&Sha256::of(b"onetwo")).await.unwrap().size, 6);
    }

    #[tokio::test]
    async fn expanded_raw_holes_keep_the_logical_bytes_and_progress() {
        use std::{io::Read, os::unix::fs::MetadataExt};

        const CHUNK: usize = 64 << 10;
        // Some filesystems allocate across short gaps between writes.
        const SPAN: usize = 17 << 20;
        let directory = tempfile::tempdir().unwrap();
        let hole = tempfile::tempfile_in(directory.path()).unwrap();
        let len = 8 * CHUNK + 512;
        hole.set_len(len as u64).unwrap();
        let supports_sparse = hole.metadata().unwrap().blocks() * 512 < len as u64 / 2;

        let empty = vec![0; len];
        let mut mixed = vec![0; 2 * SPAN + 512];
        mixed[2 * CHUNK - 2..2 * CHUNK + 2].copy_from_slice(b"edge");
        mixed[SPAN + 17..SPAN + 21].copy_from_slice(b"data");
        for (kind, expected) in [("zero", empty), ("mixed", mixed)] {
            let mut image = staged(directory.path()).await;
            let mut size = 0;
            for chunk in expected.chunks(CHUNK) {
                image.write_expanded_raw(chunk).await.unwrap();
                size += chunk.len() as u64;
                assert_eq!(
                    image.transfer.state(),
                    ImageState::Downloading { received: size }
                );
            }
            image.write_local(&[]).await.unwrap();
            let digest = Sha256::of(&expected);
            assert_eq!(image.digest(), digest);
            let image = image.finish(&digest).await.unwrap();
            assert_eq!(image.size, expected.len() as u64);
            let mut input = image.open().unwrap();
            let metadata = input.metadata().unwrap();
            let mut read = Vec::new();
            input.read_to_end(&mut read).unwrap();
            assert_eq!(read, expected);
            assert_eq!(Sha256::of(&read), digest);
            assert_eq!(metadata.len(), size);
            let allocated = metadata.blocks() * 512;
            if supports_sparse {
                assert!(allocated < size / 2);
            }
            eprintln!("staged {kind} RAW: {size} logical bytes, {allocated} allocated bytes");
        }
        assert_eq!(count(directory.path()), 0);
    }

    #[tokio::test]
    async fn expanded_raw_holes_obey_quota_and_failed_verification_cleans_up() {
        let directory = tempfile::tempdir().unwrap();
        let mut image = Staged::create(directory.path().to_owned(), Arc::default(), GiB(0))
            .await
            .unwrap();
        assert_eq!(
            image.write_expanded_raw(&[0; 512]).await.unwrap_err().code,
            ProblemCode::TooLarge
        );
        drop(image);

        let mut image = staged(directory.path()).await;
        image.write_expanded_raw(&[0; 512]).await.unwrap();
        let problem = image.finish(&Sha256::of(b"wrong")).await.err().unwrap();
        assert_eq!(problem.code, ProblemCode::Unprocessable);
        assert_eq!(count(directory.path()), 0);
    }

    #[tokio::test]
    async fn a_trickle_is_given_up_on() {
        let directory = tempfile::tempdir().unwrap();
        let mut image = staged(directory.path()).await;
        tokio::time::pause();
        for _ in 0..3 {
            image.write(&[0; LEAST_PACE as usize]).await.unwrap();
            tokio::time::advance(PACE_EVERY).await;
        }
        let problem = image.write(b"one").await.unwrap_err();
        assert_eq!(problem.code, ProblemCode::Timeout);
    }

    #[tokio::test]
    async fn what_cannot_fit_is_refused_before_it_arrives() {
        let directory = tempfile::tempdir().unwrap();
        let image = staged(directory.path()).await;
        let code = |size| image.expect(size).unwrap_err().code;
        assert_eq!(code((1 << 30) + 1), ProblemCode::TooLarge);
        assert_eq!(
            image.check_space(u64::MAX).unwrap_err().code,
            ProblemCode::NoCapacity
        );
    }
}
