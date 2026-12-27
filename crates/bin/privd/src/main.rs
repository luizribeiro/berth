//! The part of berth that changes the host as root. It believes nothing that berthd says about a
//! VM, a path or an account, because berthd talks to the network.

mod log;
mod server;

use std::{
    os::{
        fd::{FromRawFd, OwnedFd},
        unix::net::UnixListener,
    },
    process::ExitCode,
};

use anyhow::{bail, ensure};
use berth_hostfx::{Executor, Paths, ProcessEnv, daemon_uid, storage_roots};
use berth_privd_proto::HostMode;
use sd_notify::NotifyState;

use crate::server::{Half, Limits, Server};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("berth-privd: {error:#}");
            ExitCode::from(2)
        }
    }
}

fn run() -> anyhow::Result<()> {
    let half = half(std::env::args().skip(1))?;
    let paths = Paths::from_env(&ProcessEnv)?;
    ensure!(
        paths.mode() == HostMode::System,
        "in user mode berthd changes the host itself"
    );
    let roots = storage_roots(&paths)?;
    let client = daemon_uid(&paths)?;
    let executor = Executor::from_env(paths, &ProcessEnv)?.with_storage_roots(roots);
    let listener = inherited_listener()?;
    sd_notify::notify(&[NotifyState::Ready])?;
    Server::new(executor, half, client, Limits::default()).serve(&listener)?;
    Ok(())
}

fn half(mut args: impl Iterator<Item = String>) -> anyhow::Result<Half> {
    match (args.next().as_deref(), args.next().as_deref(), args.next()) {
        (Some("--instance"), Some("core"), None) => Ok(Half::Core),
        (Some("--instance"), Some("storage"), None) => Ok(Half::Storage),
        _ => bail!("usage: berth-privd --instance core|storage"),
    }
}

/// systemd owns the socket, so that nobody else can ever bind its name.
fn inherited_listener() -> anyhow::Result<UnixListener> {
    let mut descriptors = sd_notify::listen_fds()?;
    let (Some(fd), None) = (descriptors.next(), descriptors.next()) else {
        bail!("berth-privd is started by its socket unit, with exactly one socket");
    };
    // SAFETY: systemd opened this descriptor for us, and nothing else in this process uses it.
    #[allow(unsafe_code)]
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    Ok(UnixListener::from(fd))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_half_must_be_named() {
        let half = |args: &[&str]| half(args.iter().map(ToString::to_string));
        assert_eq!(half(&["--instance", "core"]).unwrap(), Half::Core);
        assert_eq!(half(&["--instance", "storage"]).unwrap(), Half::Storage);
        for args in [
            &[][..],
            &["--instance"],
            &["--instance", "net"],
            &["--instance", "core", "storage"],
        ] {
            half(args).unwrap_err();
        }
    }
}
