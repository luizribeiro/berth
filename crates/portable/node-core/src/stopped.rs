use roost_types::{Incarnation, Millis};

use crate::idle::MOST_PER_LOOK;

/// Counts for how long a VM has been stopped. Only time between two looks that both found it so counts,
/// because nobody could do anything about its end while the node or the host was not there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoppedCounter {
    /// The one that the VM has been stopped since. `None` if it has never run.
    run: Option<Incarnation>,
    stopped: Millis,
    /// When the last look was, if that found the VM stopped.
    seen_at: Option<Millis>,
}

impl StoppedCounter {
    /// Goes on with what an earlier roostd has counted.
    pub fn resume(run: Option<Incarnation>, stopped: Millis) -> Self {
        Self {
            run,
            stopped,
            seen_at: None,
        }
    }

    /// For how long the VM has been stopped, all in all since the end of its last run or since somebody
    /// changed it.
    pub fn stopped(&self) -> Millis {
        self.stopped
    }

    pub fn run(&self) -> Option<Incarnation> {
        self.run
    }

    pub fn look(&mut self, run: Option<Incarnation>, is_stopped: bool, now: Millis) {
        if run != self.run {
            *self = Self::resume(run, Millis(0));
        }
        let since = self.seen_at.take();
        if is_stopped {
            let passed = now.saturating_sub(since.unwrap_or(now));
            self.stopped = self.stopped.saturating_add(passed.min(MOST_PER_LOOK));
            self.seen_at = Some(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use roost_types::UnixMillis;

    use super::*;

    fn run(n: u8) -> Option<Incarnation> {
        Some(Incarnation::new(UnixMillis(1), [n; 10]))
    }

    #[test]
    fn only_time_that_the_node_has_watched_counts() {
        let mut counter = StoppedCounter::default();
        let mut look = |is_stopped, now| {
            counter.look(run(1), is_stopped, Millis(now));
            counter.stopped().0
        };
        assert_eq!(look(true, 100_000), 0);
        assert_eq!(look(true, 102_000), 2_000);
        // The host slept, or the node hung.
        assert_eq!(look(true, 900_000), 7_000);
        // Nobody knows for how much of that it was still stopped.
        assert_eq!(look(false, 902_000), 7_000);
        assert_eq!(look(true, 904_000), 7_000);
        assert_eq!(look(true, 906_000), 9_000);
        // The clock of the host never goes back, and if it did, nothing would come of it.
        assert_eq!(look(true, 1_000), 9_000);
        assert_eq!(look(true, 3_000), 11_000);
    }

    #[test]
    fn it_belongs_to_the_last_run() {
        let mut counter = StoppedCounter::resume(run(1), Millis(50_000));
        // What happened before the first look, this node has not seen.
        counter.look(run(1), true, Millis(1_000_000));
        assert_eq!(counter.stopped(), Millis(50_000));
        counter.look(run(1), true, Millis(1_002_000));
        assert_eq!(counter.stopped(), Millis(52_000));
        counter.look(run(2), true, Millis(1_004_000));
        assert_eq!((counter.stopped(), counter.run()), (Millis(0), run(2)));
        counter.look(run(2), true, Millis(1_006_000));
        assert_eq!(counter.stopped(), Millis(2_000));

        // It has never run.
        let mut counter = StoppedCounter::resume(run(1), Millis(50_000));
        counter.look(None, true, Millis(0));
        counter.look(None, true, Millis(2_000));
        assert_eq!((counter.stopped(), counter.run()), (Millis(2_000), None));
    }
}
