use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use berth_types::Incarnation;
use berth_vmm_proto::Hint;
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};

const MAX_HINTS: usize = 64;
/// Hints have short texts.
const MAX_SIZE: u64 = 1 << 20;

/// What was seen of the VMM so far, for the next proxy to explain its end with.
pub struct HintLog {
    path: PathBuf,
    log: Log,
}

#[derive(Serialize, Deserialize)]
struct Log {
    incarnation: Incarnation,
    hints: VecDeque<Hint>,
}

impl HintLog {
    /// Empty when there is none of this incarnation.
    pub fn open(path: PathBuf, incarnation: Incarnation) -> Self {
        let log = read(&path)
            .ok()
            .filter(|log| log.incarnation == incarnation)
            .unwrap_or_else(|| Log {
                incarnation,
                hints: VecDeque::new(),
            });
        Self { path, log }
    }

    pub fn hints(&self) -> impl Iterator<Item = Hint> {
        self.log.hints.iter().cloned()
    }

    pub fn append(&mut self, hint: Hint) -> io::Result<()> {
        if self.log.hints.len() >= MAX_HINTS {
            self.log.hints.pop_front();
        }
        self.log.hints.push_back(hint);
        let new = self.path.with_extension("new");
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(OFlags::NOFOLLOW.bits() as i32)
            .open(&new)?;
        file.write_all(&serde_json::to_vec(&self.log)?)?;
        fs::rename(new, &self.path)
    }
}

fn read(path: &Path) -> io::Result<Log> {
    let mut bytes = Vec::new();
    File::open(path)?.take(MAX_SIZE).read_to_end(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(test)]
mod tests {
    use berth_types::UnixMillis;

    use super::*;

    #[test]
    fn hints_outlive_the_proxy_and_belong_to_one_run() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("hints.json");
        let first = Incarnation::new(UnixMillis(1), [1; 10]);
        let mut log = HintLog::open(path.clone(), first);
        for _ in 0..MAX_HINTS {
            log.append(Hint::Watchdog).unwrap();
        }
        let last = Hint::GuestPanicked { info: None };
        log.append(last.clone()).unwrap();

        let log = HintLog::open(path.clone(), first);
        assert_eq!(log.hints().count(), MAX_HINTS);
        assert_eq!(log.hints().last(), Some(last));

        let second = Incarnation::new(UnixMillis(2), [2; 10]);
        assert_eq!(HintLog::open(path.clone(), second).hints().count(), 0);
        fs::write(&path, "{").unwrap();
        assert_eq!(HintLog::open(path, first).hints().count(), 0);
    }
}
