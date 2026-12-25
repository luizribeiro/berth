use std::{io, path::Path, time::Duration};

use berth_agent_proto::{AgentError, AgentErrorCode};
use tokio::{process::Command, time::sleep};

use crate::wire::{agent_error, io_error};

fn has_systemd() -> bool {
    Path::new("/run/systemd/system").is_dir()
}

/// Returns once the guest started everything it starts at boot, also if some of it failed. A
/// system without systemd has no such moment, so it counts as booted when its agent runs.
pub async fn wait_until_booted() {
    if !has_systemd() {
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
    if output.status.success() {
        return Ok(());
    }
    let reason = String::from_utf8_lossy(&output.stderr);
    Err(agent_error(
        AgentErrorCode::Failed,
        format!("{verb}: {}", reason.trim()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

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
