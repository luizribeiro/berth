use std::{fmt::Debug, time::Duration};

use anyhow::{Result, ensure};

// Both observations need the same console. Reopening it can discard the queued response.
pub fn queued_input<C>(
    console: &mut C,
    reply: &str,
    timeout: Duration,
    heard: impl Fn(&mut C, &str, Duration) -> Result<bool>,
    resume: impl FnOnce(&mut C) -> Result<()>,
) -> Result<()> {
    ensure!(
        !heard(console, reply, Duration::from_secs(1))?,
        "a paused guest answered {reply:?}"
    );
    resume(console)?;
    ensure!(
        heard(console, reply, timeout)?,
        "no answer {reply:?} to queued input after resume"
    );
    Ok(())
}

pub fn restarted<I: PartialEq + Debug, H: PartialEq + Debug>(
    (before, original): (I, H),
    (after, current): (I, H),
) -> Result<()> {
    ensure!(before != after, "restart reused incarnation {before:?}");
    ensure!(
        original == current,
        "hardware changed on restart: {original:#?} to {current:#?}"
    );
    Ok(())
}
