use berth_types::Millis;
use serde::{Deserialize, Serialize};

const REQUEST: u64 = 1000;

/// How much one guest may ask of the API, so that it cannot keep others from using it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestBudget {
    pub requests_per_second: u32,
    pub burst: u32,
    /// Requests that may run at the same time.
    pub concurrent: u32,
}

impl Default for GuestBudget {
    fn default() -> Self {
        Self {
            requests_per_second: 20,
            burst: 40,
            concurrent: 8,
        }
    }
}

/// A token bucket and a count of running requests. The proxy keeps one per VM and berthd one per
/// principal, because a compromised proxy would not count.
#[derive(Clone, Debug)]
pub struct BudgetMeter {
    budget: GuestBudget,
    /// In thousandths of a request, which makes the refill per millisecond a whole number.
    tokens: u64,
    refilled: Millis,
    running: u32,
}

impl BudgetMeter {
    pub fn new(budget: GuestBudget, now: Millis) -> Self {
        Self {
            budget,
            tokens: u64::from(budget.burst) * REQUEST,
            refilled: now,
            running: 0,
        }
    }

    /// Whether a request may start now. Call [`Self::finish`] once for every `true`.
    #[must_use]
    pub fn start(&mut self, now: Millis) -> bool {
        if self.running >= self.budget.concurrent || !self.spend(now, 1) {
            return false;
        }
        self.running += 1;
        true
    }

    /// Whether the budget has room for this many requests that take no time, such as messages or
    /// their bytes. They are taken from it only then.
    #[must_use]
    pub fn spend(&mut self, now: Millis, count: u32) -> bool {
        let elapsed = now.saturating_sub(self.refilled).0;
        self.refilled = self.refilled.max(now);
        self.tokens = elapsed
            .saturating_mul(u64::from(self.budget.requests_per_second))
            .saturating_add(self.tokens)
            .min(u64::from(self.budget.burst) * REQUEST);
        let Some(left) = self.tokens.checked_sub(u64::from(count) * REQUEST) else {
            return false;
        };
        self.tokens = left;
        true
    }

    pub const fn finish(&mut self) {
        self.running = self.running.saturating_sub(1);
    }
}

#[cfg(test)]
mod tests {
    use proptest::{collection::vec, prelude::*};

    use super::*;

    #[test]
    fn a_burst_is_followed_by_the_steady_rate() {
        let mut meter = BudgetMeter::new(GuestBudget::default(), Millis(0));
        let mut run = |now| {
            let started = meter.start(Millis(now));
            if started {
                meter.finish();
            }
            started
        };
        assert_eq!((0..100).filter(|_| run(0)).count(), 40);
        assert!(!run(49));
        assert!(run(50));
        assert!(!run(50));
        assert_eq!((0..100).filter(|_| run(1050)).count(), 20);
    }

    #[test]
    fn running_requests_are_limited() {
        let mut meter = BudgetMeter::new(GuestBudget::default(), Millis(0));
        assert_eq!((0..20).filter(|_| meter.start(Millis(0))).count(), 8);
        meter.finish();
        assert!(meter.start(Millis(0)));
    }

    #[test]
    fn what_does_not_fit_costs_nothing() {
        let mut meter = BudgetMeter::new(GuestBudget::default(), Millis(0));
        assert!(!meter.spend(Millis(0), 41));
        assert!(meter.spend(Millis(0), 40));
        assert!(!meter.spend(Millis(0), 1));
        assert!(meter.spend(Millis(100), 2));
        assert!(!meter.spend(Millis(100), u32::MAX));
    }

    proptest! {
        #[test]
        fn no_pattern_of_requests_gets_more_than_the_budget(
            per_second in 0u32..1000,
            burst in 0u32..100,
            pauses in vec(0u64..500, 1..200),
        ) {
            let budget = GuestBudget { requests_per_second: per_second, burst, concurrent: 1 };
            let mut meter = BudgetMeter::new(budget, Millis(0));
            let (mut now, mut started) = (0, 0u64);
            for pause in pauses {
                now += pause;
                if meter.start(Millis(now)) {
                    started += 1;
                    meter.finish();
                }
            }
            prop_assert!(started <= u64::from(burst) + now * u64::from(per_second) / 1000);
        }

        #[test]
        fn a_clock_that_jumps_never_panics(times in vec(any::<u64>(), 0..20)) {
            let budget = GuestBudget { requests_per_second: u32::MAX, burst: u32::MAX, concurrent: 3 };
            let mut meter = BudgetMeter::new(budget, Millis(0));
            for now in times {
                let _ = meter.start(Millis(now));
            }
        }
    }
}
