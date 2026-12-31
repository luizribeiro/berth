use roost_types::{Incarnation, Millis};

use crate::idle::MOST_PER_LOOK;

/// Counts for how long a VM has been stopped. Only time between two looks that both found it so counts,
/// because nobody could do anything about its end while the node or the host was not there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoppedCounter {
    /// The one that the VM has been stopped since. `None` if it has never run.
    run: Option<Incarnation>,
    end_was_wanted: bool,
    /// Whether somebody wants the run to go on. Nobody can want its end as well before the next stop.
    is_to_go_on: bool,
    /// For how many seconds whoever ended the run could expect the VM to be kept, if that is too brief
    /// to think again. The most that it was since then.
    expected: Option<u64>,
    stopped: Millis,
    /// When the last look was, if that found the VM stopped.
    seen_at: Option<Millis>,
}

impl StoppedCounter {
    /// Goes on with what an earlier roostd has counted.
    pub fn resume(
        run: Option<Incarnation>,
        end_was_wanted: bool,
        is_to_go_on: bool,
        expected: Option<u64>,
        stopped: Millis,
    ) -> Self {
        Self {
            run,
            end_was_wanted,
            is_to_go_on,
            expected,
            stopped,
            seen_at: None,
        }
    }

    /// What the node knows of another run says nothing about this one.
    fn follow(&mut self, run: Option<Incarnation>) {
        if run != self.run {
            *self = Self::resume(run, false, false, None, Millis(0));
        }
    }

    /// For how long the VM has been stopped, all in all since the end of its last run or since somebody
    /// changed it.
    pub fn stopped(&self) -> Millis {
        self.stopped
    }

    /// When that will have been for so long, if nobody starts or changes the VM. `None` if the last look
    /// did not find it stopped.
    pub fn reaches(&self, stopped: Millis) -> Option<Millis> {
        let left = stopped.saturating_sub(self.stopped);
        Some(self.seen_at?.saturating_add(left))
    }

    pub fn run(&self) -> Option<Incarnation> {
        self.run
    }

    /// Whether the node has seen that somebody wanted the end of the run.
    pub fn end_was_wanted(&self) -> bool {
        self.end_was_wanted
    }

    pub fn is_to_go_on(&self) -> bool {
        self.is_to_go_on
    }

    pub fn expected(&self) -> Option<u64> {
        self.expected
    }

    /// The run ended the way that somebody wanted, unless somebody else wants it to go on.
    pub fn ends(&mut self, run: Incarnation) {
        self.follow(Some(run));
        if !self.is_to_go_on {
            self.end_was_wanted = true;
            self.start_over();
        }
    }

    /// Somebody wants the run to go on, also if it is about to end or has ended by now.
    pub fn goes_on(&mut self, run: Option<Incarnation>) {
        self.follow(run);
        self.is_missed();
        self.is_to_go_on = true;
    }

    /// Whatever somebody wanted before, now it is that the run ends.
    pub fn stop_begins(&mut self, run: Option<Incarnation>, brief: Option<u64>) {
        self.expect(run, brief);
        self.is_to_go_on = false;
    }

    /// Whoever ends a run from now on knows for how long the VM is kept then. `brief` is for how many
    /// seconds, if that is too brief to think again.
    pub fn expect(&mut self, run: Option<Incarnation>, brief: Option<u64>) {
        self.follow(run);
        self.expected = brief;
    }

    /// For how long the VM is kept by now, which whoever ended the run may not have heard of. If that
    /// is longer than they knew, any shorter time is news to them.
    pub fn lasts(&mut self, brief: Option<u64>) {
        self.expected = (self.expected.zip(brief)).map(|(known, now)| known.max(now));
    }

    /// Somebody would miss the VM now, however the run ended.
    pub fn is_missed(&mut self) {
        self.end_was_wanted = false;
        self.start_over();
    }

    /// Somebody changed the VM, and that says nothing of how its last run ended.
    pub fn start_over(&mut self) {
        (self.stopped, self.seen_at) = (Millis(0), None);
    }

    pub fn look(&mut self, run: Option<Incarnation>, is_stopped: bool, now: Millis) {
        self.follow(run);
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
        let mut counter = StoppedCounter::resume(run(1), false, false, None, Millis(50_000));
        // What happened before the first look, this node has not seen.
        counter.look(run(1), true, Millis(1_000_000));
        assert_eq!(counter.stopped(), Millis(50_000));
        counter.look(run(1), true, Millis(1_002_000));
        assert_eq!(counter.stopped(), Millis(52_000));
        counter.look(run(2), true, Millis(1_004_000));
        assert_eq!((counter.stopped(), counter.run()), (Millis(0), run(2)));
        counter.look(run(2), true, Millis(1_006_000));
        assert_eq!(counter.stopped(), Millis(2_000));
    }

    #[test]
    fn so_does_what_the_node_knows_of_its_end() {
        let mut counter = StoppedCounter::resume(run(1), true, false, Some(60), Millis(50_000));
        counter.look(run(1), true, Millis(0));
        counter.start_over();
        let known = StoppedCounter::resume(run(1), true, false, Some(60), Millis(0));
        assert_eq!(counter, known);
        // Nothing before the next look counts.
        counter.look(run(1), true, Millis(2_000));
        assert_eq!(counter.stopped(), Millis(0));
        assert!(counter.end_was_wanted());
        counter.look(run(2), true, Millis(4_000));
        assert_eq!(
            (counter.end_was_wanted(), counter.expected()),
            (false, None)
        );
    }

    #[test]
    fn whoever_ends_a_run_knows_only_what_was_said_before() {
        let mut counter = StoppedCounter::default();
        let ended = Incarnation::new(UnixMillis(1), [1; 10]);
        counter.expect(run(1), Some(60));
        counter.ends(ended);
        assert!(counter.end_was_wanted());
        let mut then = |brief| {
            counter.lasts(brief);
            counter.expected()
        };
        assert_eq!(then(Some(10)), Some(60));
        assert_eq!(then(Some(600)), Some(600));
        assert_eq!(then(Some(60)), Some(600));
        // For an hour or more, or for good.
        assert_eq!(then(None), None);
        assert_eq!(then(Some(60)), None);
        counter.expect(run(2), Some(60));
        // The node has not heard of this run before.
        counter.ends(ended);
        assert_eq!((counter.end_was_wanted(), counter.expected()), (true, None));
    }

    #[test]
    fn nobody_wants_the_end_of_a_run_that_somebody_else_wants_to_go_on() {
        let first = Incarnation::new(UnixMillis(1), [1; 10]);
        let mut counter = StoppedCounter::resume(run(1), true, false, Some(60), Millis(50_000));
        counter.goes_on(run(1));
        let known = StoppedCounter::resume(run(1), false, true, Some(60), Millis(0));
        assert_eq!(counter, known);
        counter.ends(first);
        assert_eq!(counter, known);
        // Such as because the node tries to start it by itself.
        counter.is_missed();
        assert_eq!(counter, known);
        counter.stop_begins(run(1), None);
        counter.ends(first);
        assert!(counter.end_was_wanted());

        counter.goes_on(run(2));
        assert!(counter.is_to_go_on());
        // That says nothing of any other run.
        counter.ends(first);
        assert!(counter.end_was_wanted() && !counter.is_to_go_on());
    }

    #[test]
    fn a_vm_that_has_never_run_has_a_count_too() {
        let mut counter = StoppedCounter::resume(run(1), false, false, None, Millis(50_000));
        counter.look(None, true, Millis(0));
        counter.look(None, true, Millis(2_000));
        assert_eq!((counter.stopped(), counter.run()), (Millis(2_000), None));
    }
}
