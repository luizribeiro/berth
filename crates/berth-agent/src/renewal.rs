use std::{env, io, os::unix::process::CommandExt, process, process::Command};

use tokio::{
    signal::unix::{SignalKind, signal},
    sync::watch,
};

/// Counts what the agent is busy with.
#[derive(Clone)]
pub struct Work(watch::Sender<usize>);

/// One piece of it, until it is dropped.
pub struct Task(watch::Sender<usize>);

impl Work {
    pub fn new() -> Self {
        Self(watch::Sender::new(0))
    }

    pub fn begin(&self) -> Task {
        self.0.send_modify(|open| *open += 1);
        Task(self.0.clone())
    }

    /// Returns when nothing is left.
    pub async fn done(&self) {
        // This is one of the senders, so the channel is open.
        let _ = self.0.subscribe().wait_for(|open| *open == 0).await;
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        self.0.send_modify(|open| *open -= 1);
    }
}

/// On SIGHUP, runs the program that is installed now in the place of this one, as soon as the host
/// has nothing open: the package manager that updates or removes the agent may itself be running
/// through it, and would be killed in the middle. `asked` runs at once.
pub async fn run(streams: &Work, asked: impl FnOnce()) -> io::Error {
    match renew(streams, asked, replace_program).await {
        Ok(error) | Err(error) => error,
    }
}

async fn renew<T>(
    streams: &Work,
    asked: impl FnOnce(),
    replace: impl FnOnce() -> T,
) -> io::Result<T> {
    signal(SignalKind::hangup())?.recv().await;
    asked();
    streams.done().await;
    // Nothing may wait from here on, or the host could open something new.
    Ok(replace())
}

fn replace_program() -> io::Error {
    let mut arguments = env::args_os();
    let program = arguments.next().unwrap_or_default();
    let error = Command::new(program).args(arguments).exec();
    if error.kind() == io::ErrorKind::NotFound {
        // Its package was removed.
        process::exit(0);
    }
    error
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, pin::pin, time::Duration};

    use rustix::process::{Signal, getpid, kill_process};
    use tokio::time::timeout;

    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn a_new_program_waits_until_the_host_has_nothing_open() {
        let streams = Work::new();
        let asked = Cell::new(false);
        let mut renewed = pin!(renew(&streams, || asked.set(true), || "renewed"));
        let mut is_renewed = async || timeout(Duration::from_millis(100), renewed.as_mut()).await;
        assert!(is_renewed().await.is_err());
        assert!(!asked.get());

        let (first, second) = (streams.begin(), streams.begin());
        kill_process(getpid(), Signal::HUP).unwrap();
        assert!(is_renewed().await.is_err());
        assert!(asked.get());
        drop(first);
        assert!(is_renewed().await.is_err());
        drop(second);
        assert_eq!(is_renewed().await.unwrap().unwrap(), "renewed");
    }
}
