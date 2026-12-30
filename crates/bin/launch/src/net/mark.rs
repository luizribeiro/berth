//! Tells the proxy of the VM when somebody uses a forwarded port. Both programs have the account of the
//! VM, and the proxy looks at the time of a file.

use std::{
    fs::{File, OpenOptions},
    io,
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    time::{Duration, Instant, SystemTime},
};

use rustix::fs::OFlags;

/// Nobody asks how much a port is used, and a busy one must not cost more than a quiet one.
const PAUSE: Duration = Duration::from_secs(30);

#[doc(alias = "net.forward-use")]
pub struct Mark {
    path: PathBuf,
    last: Option<Instant>,
}

impl Mark {
    /// The file alone says that somebody watches the ports, so it is there before the first use.
    pub fn new(path: PathBuf) -> Self {
        let mark = Self { path, last: None };
        mark.report(mark.open().map(drop));
        mark
    }

    /// Somebody uses a port.
    pub fn renew(&mut self, now: Instant) {
        if self
            .last
            .is_some_and(|last| now.duration_since(last) < PAUSE)
        {
            return;
        }
        self.last = Some(now);
        let marked = self.open();
        self.report(marked.and_then(|file| file.set_modified(SystemTime::now())));
    }

    /// Leaves the time of a file that is there as it is. The network may start again while the VM runs,
    /// and that is no use.
    fn open(&self) -> io::Result<File> {
        // Whatever runs with the account of the VM can put something else there. A FIFO would block an
        // ordinary open for ever.
        let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .custom_flags(flags.bits() as i32)
            .open(&self.path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("it is not a file"));
        }
        Ok(file)
    }

    /// The network goes on without the file.
    fn report(&self, result: io::Result<()>) {
        if let Err(error) = result {
            let path = self.path.display();
            eprintln!("roost-launch: cannot note in {path} that a port is in use: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use rustix::fs::{CWD, Mode, mkfifoat};

    use super::*;

    const LONG_AGO: SystemTime = SystemTime::UNIX_EPOCH;

    /// Whether somebody has touched the file since the last time.
    fn is_marked(mark: &Mark) -> bool {
        let file = File::options().write(true).open(&mark.path).unwrap();
        let marked = file.metadata().unwrap().modified().unwrap() != LONG_AGO;
        file.set_modified(LONG_AGO).unwrap();
        marked
    }

    /// shows net.forward-use on any
    #[test]
    fn use_is_noted_at_once_and_then_only_now_and_then() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("mark");
        let mut mark = Mark::new(path.clone());
        assert!(path.exists(), "nobody knows that the ports are watched");
        is_marked(&mark);

        let start = Instant::now();
        for (seconds, expected) in [(0, true), (1, false), (29, false), (30, true), (59, false)] {
            mark.renew(start + Duration::from_secs(seconds));
            assert_eq!(is_marked(&mark), expected, "after {seconds} seconds");
        }
        let mark = Mark::new(path);
        assert!(!is_marked(&mark), "a new start of the network is no use");
    }

    #[test]
    fn what_is_not_a_file_neither_stops_the_network_nor_is_followed() {
        let directory = tempfile::tempdir().unwrap();
        let path = |name| directory.path().join(name);
        let (fifo, link, target) = (path("fifo"), path("link"), path("target"));
        mkfifoat(CWD, &fifo, Mode::RUSR | Mode::WUSR).unwrap();
        symlink(&target, &link).unwrap();
        let try_both = || {
            for path in [&fifo, &link] {
                let mut mark = Mark::new(path.clone());
                mark.renew(Instant::now());
                assert!(mark.open().is_err(), "{}", path.display());
            }
        };
        try_both();
        assert!(!target.exists());

        // A FIFO that somebody reads can be opened, and a link may lead to something.
        let reader = OFlags::NONBLOCK.bits() as i32;
        let mut options = File::options();
        let _reader = options.read(true).custom_flags(reader).open(&fifo).unwrap();
        let there = File::create_new(&target).unwrap();
        there.set_modified(LONG_AGO).unwrap();
        try_both();
        assert_eq!(there.metadata().unwrap().modified().unwrap(), LONG_AGO);
    }

    #[test]
    fn a_file_that_cannot_be_written_is_tried_again() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing");
        let mut mark = Mark::new(missing.join("mark"));
        let start = Instant::now();
        mark.renew(start);

        fs::create_dir(&missing).unwrap();
        mark.renew(start + PAUSE);
        assert!(is_marked(&mark));
    }
}
