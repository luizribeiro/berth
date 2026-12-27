use berth_types::Millis;
use tokio::time::Instant;

/// Counts from the start of the proxy.
#[derive(Clone, Copy)]
pub struct Clock(Instant);

impl Clock {
    pub fn start() -> Self {
        Self(Instant::now())
    }

    pub fn now(self) -> Millis {
        Millis(u64::try_from(self.0.elapsed().as_millis()).unwrap_or(u64::MAX))
    }

    pub fn at(self, time: Millis) -> Instant {
        self.0 + std::time::Duration::from_millis(time.0)
    }
}
