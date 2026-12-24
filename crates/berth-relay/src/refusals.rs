use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    path::Path,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use berth_types::UnixMillis;
use serde::Serialize;

/// Strangers cause these lines, so they may neither fill the disk nor hide each other for long.
const MAX_LOG: u64 = 1 << 20;
const LINES_PER_SECOND: u32 = 10;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Line<'a> {
    at: UnixMillis,
    endpoint: &'a str,
    reason: &'a str,
    /// Refusals before this one that were not written.
    skipped: u32,
}

/// The file that berthd copies into its audit log.
#[derive(Debug)]
pub(crate) struct Refusals(Mutex<State>);

#[derive(Debug)]
struct State {
    file: File,
    second: Instant,
    written: u32,
    skipped: u32,
}

impl Refusals {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        // The directory belongs to berthd, which creates the file for a relay of another user.
        let file = OpenOptions::new().append(true).create(true).open(path)?;
        Ok(Self(Mutex::new(State {
            file,
            second: Instant::now(),
            written: 0,
            skipped: 0,
        })))
    }

    pub(crate) fn add(&self, at: UnixMillis, endpoint: &str, reason: &str) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.second.elapsed() >= Duration::from_secs(1) {
            state.second = Instant::now();
            state.written = 0;
        }
        if state.written >= LINES_PER_SECOND {
            state.skipped = state.skipped.saturating_add(1);
            return;
        }
        let line = Line {
            at,
            endpoint,
            reason,
            skipped: state.skipped,
        };
        match write(&mut state.file, &line) {
            Ok(()) => state.skipped = 0,
            Err(error) => tracing::warn!(%error, "cannot log a refusal"),
        }
        state.written += 1;
    }
}

fn write(file: &mut File, line: &Line<'_>) -> io::Result<()> {
    if file.metadata()?.len() >= MAX_LOG {
        file.set_len(0)?;
    }
    let mut text = serde_json::to_vec(line)?;
    text.push(b'\n');
    file.write_all(&text)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn a_flood_of_refusals_is_counted_and_not_written() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("refusals.log");
        let log = Refusals::open(&path).unwrap();
        for _ in 0..1000 {
            log.add(UnixMillis(7), "abc", "a \"quoted\"\nreason");
        }
        let lines = || fs::read_to_string(&path).unwrap();
        assert!(lines().lines().count() <= 2 * LINES_PER_SECOND as usize);
        let first: serde_json::Value =
            serde_json::from_str(lines().lines().next().unwrap()).unwrap();
        assert_eq!(first["at"], 7);
        assert_eq!(first["reason"], "a \"quoted\"\nreason");

        std::thread::sleep(Duration::from_millis(1100));
        log.add(UnixMillis(8), "abc", "again");
        let last: serde_json::Value =
            serde_json::from_str(lines().lines().last().unwrap()).unwrap();
        assert!(last["skipped"].as_u64().unwrap() >= 900, "{last}");
    }

    #[test]
    fn the_log_starts_again_when_it_is_full() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("refusals.log");
        fs::write(&path, vec![b'x'; MAX_LOG as usize]).unwrap();
        Refusals::open(&path)
            .unwrap()
            .add(UnixMillis(1), "abc", "no");
        assert!(fs::metadata(&path).unwrap().len() < 200);
    }
}
