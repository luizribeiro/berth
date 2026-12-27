//! It runs as the account of the VM and gets its files from roost-launch, so it can do no more than
//! the VM's own VMM. roostd also starts it to make keys and to encrypt.

#[cfg(target_os = "macos")]
mod darwin;

use std::{
    ffi::OsString,
    io::Write as _,
    os::{
        fd::{FromRawFd, OwnedFd, RawFd},
        unix::net::UnixListener,
    },
    process::ExitCode,
    time::Duration,
};

use anyhow::{Context, anyhow, bail};
use roost_archive::{DiskFiles, KeyTask, Site, Work, serve};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use sd_notify::NotifyState;

const USAGE: &str = "usage: roost-archive read|write <directory> <qemu> <disk>...
       roost-archive new-key | new-series <recipient>... | seal <recipient>";

/// The socket on which roostd connects.
const LISTENER: RawFd = 3;
/// How long to wait for roostd, which starts this program and connects at once.
const PATIENCE: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq)]
enum Task {
    Disks(Work, Site),
    Keys(KeyTask),
}

fn main() -> ExitCode {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("roost-archive: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn parse(args: &[OsString]) -> Option<Task> {
    let args = args.iter().map(|arg| arg.to_str());
    let args = args.collect::<Option<Vec<_>>>()?;
    match args.split_first()? {
        (&"read", rest) => disks(Work::Read, rest),
        (&"write", rest) => disks(Work::Write, rest),
        _ => KeyTask::parse(&args).map(Task::Keys),
    }
}

fn disks(work: Work, args: &[&str]) -> Option<Task> {
    let [directory, qemu, disks @ ..] = args else {
        return None;
    };
    let mut next = LISTENER + 1;
    let disks = disks.iter().map(|disk| {
        let disk = DiskFiles::parse(disk, next)?;
        next += disk.count();
        Some(disk)
    });
    let site = Site {
        directory: directory.into(),
        qemu: qemu.into(),
        disks: disks.collect::<Option<_>>()?,
    };
    Some(Task::Disks(work, site))
}

fn run(args: &[OsString]) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    darwin::forbid_core()?;
    #[cfg(target_os = "macos")]
    if let [action, vm] = args
        && let Some("darwin-read" | "darwin-write") = action.to_str()
    {
        let work = if action == "darwin-read" {
            Work::Read
        } else {
            Work::Write
        };
        return darwin::run(work, vm.to_str().context("invalid VM id")?.parse()?);
    }
    match parse(args).ok_or_else(|| anyhow!(USAGE))? {
        Task::Disks(work, site) => wait_and_serve(work, &site),
        Task::Keys(task) => {
            let mut output = std::io::stdout().lock();
            output.write_all(&task.run(&mut std::io::stdin())?)?;
            output.flush().context("writing the result")
        }
    }
}

/// Works for the one who connects. The end of that is also the end of this program, so a roostd that
/// is killed leaves nothing behind.
fn wait_and_serve(work: Work, site: &Site) -> anyhow::Result<()> {
    // SAFETY: roost-launch puts the listener there, and nothing else in this program uses the number.
    #[allow(unsafe_code)]
    let listener = UnixListener::from(unsafe { OwnedFd::from_raw_fd(LISTENER) });
    sd_notify::notify(&[NotifyState::Ready]).context("telling systemd that this is ready")?;
    let patience = Timespec::try_from(PATIENCE)?;
    let mut polled = [PollFd::new(&listener, PollFlags::IN)];
    if poll(&mut polled, Some(&patience)).context("waiting for roostd")? == 0 {
        bail!("nobody connected");
    }
    let (stream, _) = listener.accept().context("waiting for roostd")?;
    serve(work, site, &stream)
}

#[cfg(test)]
mod tests {
    use roost_archive::Format;

    use super::*;

    #[test]
    fn arguments_name_the_disks_in_the_order_of_their_descriptors() {
        let args = |args: &[&str]| args.iter().map(Into::into).collect::<Vec<OsString>>();
        let parsed = parse(&args(&[
            "read",
            "/run/x",
            "/bin/qemu",
            "raw",
            "qcow2:raw",
            "raw",
        ]));
        let site = Site {
            directory: "/run/x".into(),
            qemu: "/bin/qemu".into(),
            disks: vec![
                DiskFiles::Raw(4),
                DiskFiles::Overlay {
                    top: 5,
                    base: 6,
                    base_format: Format::Raw,
                },
                DiskFiles::Raw(7),
            ],
        };
        assert_eq!(parsed, Some(Task::Disks(Work::Read, site)));
        assert_eq!(
            parse(&args(&["new-key"])),
            Some(Task::Keys(KeyTask::NewKey))
        );
        for wrong in [
            &[][..],
            &["read"],
            &["read", "/run/x", "/bin/qemu", "vmdk"],
            &["new-key", "x"],
            &["new-series"],
            &["seal"],
            &["seal", "a", "b"],
        ] {
            assert_eq!(parse(&args(wrong)), None, "{wrong:?}");
        }
    }
}
