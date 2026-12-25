use std::os::fd::OwnedFd;

use anyhow::Context;
use berth_types::Millis;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal},
};

/// How long to listen to the proxy before the next look at the process. The proxy learns that the
/// VMM has ended a little later than the kernel, or never when it is itself in trouble.
pub const GLANCE: Millis = Millis(200);

pub struct Process(OwnedFd);

impl Process {
    /// The one that systemd runs this program for, or `None` when that has ended.
    pub fn from_systemd() -> anyhow::Result<Option<Self>> {
        let Some(pid) = std::env::var("MAINPID").ok() else {
            return Ok(None);
        };
        let pid: i32 = pid.parse().context("reading MAINPID")?;
        Self::open(pid)
    }

    fn open(pid: i32) -> anyhow::Result<Option<Self>> {
        let pid = Pid::from_raw(pid).context("MAINPID is zero")?;
        Ok(pidfd_open(pid, PidfdFlags::empty()).ok().map(Self))
    }

    pub fn is_gone(&self) -> bool {
        let now = Timespec::default();
        // Readable once the process has ended.
        poll(&mut [PollFd::new(&self.0, PollFlags::IN)], Some(&now)).is_ok_and(|ready| ready > 0)
    }

    pub fn kill(&self) {
        if let Err(error) = pidfd_send_signal(&self.0, Signal::KILL) {
            eprintln!("cannot kill the VMM: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn it_is_gone_once_it_has_ended() {
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        let process = Process::open(pid).unwrap().unwrap();
        assert!(!process.is_gone());
        process.kill();
        child.wait().unwrap();
        assert!(process.is_gone());
        assert!(Process::open(pid).unwrap().is_none());
        assert!(Process::open(0).is_err());
    }
}
