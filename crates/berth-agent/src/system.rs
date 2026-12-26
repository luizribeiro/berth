use std::{io, os::unix::process::ExitStatusExt, path::Path, time::Duration};

use berth_agent_proto::{AgentError, AgentErrorCode};
use rustix::process::Signal;
use tokio::{
    process::Command,
    signal::unix::{SignalKind, signal},
    time::{sleep, timeout},
};

use crate::{
    login::{has_set_up, has_written_files},
    renewal::Work,
    wire::{agent_error, io_error},
};

/// How long a guest that goes down waits for the agent.
const LAST_ANSWERS: Duration = Duration::from_secs(5);

fn has_systemd() -> bool {
    Path::new("/run/systemd/system").is_dir()
}

/// For cloud-init, which may also have broken off.
const SET_UP: Duration = Duration::from_secs(5 * 60);

/// Returns once cloud-init has written the files that it was given, because they may forbid what the
/// host asks for. The agent can be installed and started before that. However long it takes, nobody
/// is served without them.
pub async fn wait_for_files() {
    let written = until(has_written_files);
    tokio::pin!(written);
    if timeout(SET_UP, written.as_mut()).await.is_err() {
        eprintln!("cloud-init has not written its files yet, and nobody is served before that");
        written.await;
    }
}

async fn until(is_done: impl Fn() -> bool) {
    while !is_done() {
        sleep(Duration::from_millis(200)).await;
    }
}

/// Returns once the guest started everything it starts at boot, also if some of it failed. A
/// system without systemd has no such moment, so it counts as booted when its agent runs and
/// cloud-init is done, which starts the agent before it has made the users.
pub async fn wait_until_booted() {
    if !has_systemd() {
        if timeout(SET_UP, until(has_set_up)).await.is_err() {
            eprintln!("cloud-init is not done yet, but nobody waits for it any longer");
        }
        return;
    }
    loop {
        let state = Command::new("systemctl")
            .args(["is-system-running", "--wait"])
            .output()
            .await;
        match state {
            Ok(state) if is_booted(&state.stdout) => return,
            Ok(_) => {}
            Err(error) => eprintln!("systemctl: {error}"),
        }
        // The system manager cannot be asked yet.
        sleep(Duration::from_secs(1)).await;
    }
}

fn is_booted(state: &[u8]) -> bool {
    matches!(
        state.trim_ascii(),
        b"running" | b"degraded" | b"maintenance"
    )
}

/// Returns when the guest has agreed to go down, not when it is down.
pub async fn shutdown(reboot: bool) -> Result<(), AgentError> {
    let verb = if reboot { "reboot" } else { "poweroff" };
    let mut command = if has_systemd() {
        let mut systemctl = Command::new("systemctl");
        // The host asks on behalf of the VM's owner, who outranks whoever is logged in.
        systemctl.args([verb, "--no-block", "--check-inhibitors=no"]);
        systemctl
    } else {
        Command::new(verb)
    };
    let output = command
        .output()
        .await
        .map_err(|error: io::Error| io_error(&format!("cannot run {verb}"), &error))?;
    // A guest that goes down ends this command too.
    let ended = output.status.signal() == Some(Signal::TERM.as_raw());
    if output.status.success() || ended {
        return Ok(());
    }
    let reason = String::from_utf8_lossy(&output.stderr);
    Err(agent_error(
        AgentErrorCode::Failed,
        format!("{verb}: {}", reason.trim()),
    ))
}

/// Returns when the guest wants the agent to end. The host may just be waiting to hear that its
/// request to shut down, which is the cause, was heard, so `answers` come first.
pub async fn wait_until_ended(answers: &Work) -> io::Result<()> {
    signal(SignalKind::terminate())?.recv().await;
    let _ = timeout(LAST_ANSWERS, answers.done()).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::pin::pin;

    use rustix::process::{getpid, kill_process};

    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn the_agent_ends_after_its_last_answer() {
        let answers = Work::new();
        let mut ended = pin!(wait_until_ended(&answers));
        let mut has_ended = async || timeout(Duration::from_millis(100), ended.as_mut()).await;
        assert!(has_ended().await.is_err());
        let answer = answers.begin();
        kill_process(getpid(), Signal::TERM).unwrap();
        assert!(has_ended().await.is_err());
        drop(answer);
        has_ended().await.unwrap().unwrap();
    }

    #[test]
    fn a_guest_with_failed_units_is_booted_and_one_that_starts_is_not() {
        for state in ["running\n", "degraded\n", "maintenance\n"] {
            assert!(is_booted(state.as_bytes()), "{state}");
        }
        for state in [
            "starting\n",
            "initializing\n",
            "offline\n",
            "stopping\n",
            "",
        ] {
            assert!(!is_booted(state.as_bytes()), "{state}");
        }
    }
}
