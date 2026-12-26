//! Whoever creates a VM and at once wants something of its guest waits until the guest is there.

use std::time::Duration;

use berth_api::ProblemCode;
use berth_client::ClientError;
use tokio::time::{Instant, sleep};

use crate::{app::App, output};

pub const PAUSE: Duration = Duration::from_secs(1);
/// Each try is one more entry in the audit log of the node, so they get rarer after this many.
const QUICK: u32 = 10;
const LATER: u32 = 5;

#[derive(Clone, Copy, Debug, Default, clap::Args)]
pub struct Wait {
    /// Fail at once if the guest is still starting.
    #[arg(long)]
    pub no_wait: bool,
}

impl Wait {
    /// For how long, if at all.
    pub fn limit(self, app: &App) -> Option<Duration> {
        (!self.no_wait).then(|| app.patience(Duration::ZERO))
    }
}

/// The patience of whoever wants one thing.
pub struct Patience {
    until: Option<Instant>,
    tries: u32,
}

impl Patience {
    pub fn new(limit: Option<Duration>) -> Self {
        Self {
            until: limit.map(|limit| Instant::now() + limit),
            tries: 0,
        }
    }

    /// `time`, or what is left if that is less.
    pub fn at_most(&self, time: Duration) -> Duration {
        let left = self.until.map(|until| until.duration_since(Instant::now()));
        left.map_or(time, |left| left.min(time))
    }

    /// Waits a moment before the next try, and says once for `what`. False if it is over.
    pub async fn lasts(&mut self, what: &str) -> bool {
        if self.until.is_none_or(|until| Instant::now() >= until) {
            return false;
        }
        if self.tries == 0 {
            output::note(format!("berth: waiting for {what}"));
        }
        self.tries += 1;
        sleep(if self.tries > QUICK {
            PAUSE * LATER
        } else {
            PAUSE
        })
        .await;
        true
    }

    /// Waits before the next try if the guest is still starting. Any other error stays one.
    pub async fn forgives(&mut self, error: ClientError) -> Result<(), ClientError> {
        if is_starting(&error) && self.lasts(AGENT).await {
            Ok(())
        } else {
            Err(error)
        }
    }
}

pub const AGENT: &str = "the guest agent, because the guest is still starting";

pub fn is_starting(error: &ClientError) -> bool {
    has_code(error, ProblemCode::GuestStarting)
}

pub fn has_code(error: &ClientError, code: ProblemCode) -> bool {
    error.problem().is_some_and(|problem| problem.code == code)
}
