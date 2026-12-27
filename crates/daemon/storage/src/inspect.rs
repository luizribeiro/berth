//! `berthd inspect-image`: reads an image's header in a process of its own, because the image is
//! untrusted.

use std::{
    fs::File,
    io::{self, Read},
    os::fd::AsFd,
    path::PathBuf,
    process::Stdio,
    time::Duration,
};

use async_trait::async_trait;
use berth_api::{Problem, ProblemCode};
use berth_types::ImageFormat;
#[cfg(not(target_os = "macos"))]
use rustix::process::{DumpableBehavior, Resource, Rlimit, set_dumpable_behavior, setrlimit};
use serde::{Deserialize, Serialize};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

use crate::{internal, qcow2};

/// Far more than reading one header takes, also on a busy machine.
const PATIENCE: Duration = Duration::from_secs(30);
const MAX_REPORT: u64 = 4 << 10;
#[cfg(not(target_os = "macos"))]
const MAX_MEMORY: u64 = 64 << 20;

/// The image is the standard input.
#[derive(Debug, clap::Args)]
pub struct InspectArgs {
    #[arg(long, value_parser = parse_format)]
    pub format: ImageFormat,
}

fn parse_format(text: &str) -> Result<ImageFormat, String> {
    serde_json::from_value(text.into()).map_err(|_| "must be qcow2 or raw".to_owned())
}

pub const fn format_key(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Qcow2 => "qcow2",
        ImageFormat::Raw => "raw",
    }
}

/// What the process prints.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
enum Report {
    Accepted { virtual_size: u64 },
    Refused { reason: String },
}

pub fn main(args: InspectArgs) -> anyhow::Result<()> {
    let image = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    confine()?;
    let report = inspect(&image, args.format)?;
    serde_json::to_writer(io::stdout().lock(), &report)?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn confine() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "image inspection requires Linux process isolation",
    ))
}

#[cfg(not(target_os = "macos"))]
/// From here on the process can only read what is open, compute and print.
fn confine() -> io::Result<()> {
    rustix::thread::set_no_new_privs(true)?;
    // A limit does not stop dumps that go to a program such as systemd-coredump.
    set_dumpable_behavior(DumpableBehavior::NotDumpable)?;
    for (resource, limit) in [
        (Resource::Cpu, 5),
        (Resource::Data, MAX_MEMORY),
        (Resource::Fsize, 0),
        (Resource::Nofile, 0),
        (Resource::Nproc, 0),
    ] {
        let limit = Rlimit {
            current: Some(limit),
            maximum: Some(limit),
        };
        setrlimit(resource, limit)?;
    }
    Ok(())
}

fn inspect(image: &File, format: ImageFormat) -> io::Result<Report> {
    let length = image.metadata()?.len();
    let mut start = Vec::new();
    image
        .take(qcow2::MAX_HEADER as u64)
        .read_to_end(&mut start)?;
    let checked = match format {
        ImageFormat::Qcow2 => qcow2::check(&start, length),
        ImageFormat::Raw => qcow2::check_raw(&start, length),
    };
    Ok(match checked {
        Ok(virtual_size) => Report::Accepted { virtual_size },
        Err(reason) => Report::Refused { reason },
    })
}

/// Finds out the size of the disk in an image, or why nobody should use the image.
#[async_trait]
pub trait Inspector: Send + Sync {
    fn check_available(&self) -> Result<(), Problem> {
        Ok(())
    }

    async fn inspect(&self, image: File, format: ImageFormat) -> Result<u64, Problem>;
}

/// Runs `inspect-image` of this program.
pub struct ChildInspector {
    pub program: PathBuf,
}

impl ChildInspector {
    async fn run(&self, image: File, format: ImageFormat) -> io::Result<Report> {
        let mut child = Command::new(&self.program)
            .args(["inspect-image", "--format", format_key(format)])
            .env_clear()
            .stdin(Stdio::from(image))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut printed = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            stdout.take(MAX_REPORT).read_to_end(&mut printed).await?;
        }
        let status = child.wait().await?;
        if !status.success() {
            return Err(io::Error::other(format!("it ended with {status}")));
        }
        Ok(serde_json::from_slice(&printed)?)
    }
}

#[async_trait]
impl Inspector for ChildInspector {
    fn check_available(&self) -> Result<(), Problem> {
        if cfg!(target_os = "macos") {
            return Err(Problem::not_implemented("image inspection on macOS")
                .with_hint("use a blank raw volume"));
        }
        Ok(())
    }

    async fn inspect(&self, image: File, format: ImageFormat) -> Result<u64, Problem> {
        self.check_available()?;
        let report = timeout(PATIENCE, self.run(image, format)).await;
        let report = report.unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()));
        accepted(report.map_err(|error| internal(format!("inspecting the image: {error}")))?)
    }
}

fn accepted(report: Report) -> Result<u64, Problem> {
    match report {
        Report::Accepted { virtual_size } => Ok(virtual_size),
        Report::Refused { reason } => Err(Problem::new(ProblemCode::Unprocessable, reason)),
    }
}

/// A test program has no `inspect-image`.
#[cfg(test)]
pub struct InProcess;

#[cfg(test)]
#[async_trait]
impl Inspector for InProcess {
    async fn inspect(&self, image: File, format: ImageFormat) -> Result<u64, Problem> {
        accepted(inspect(&image, format).map_err(|error| internal(error.to_string()))?)
    }
}

#[cfg(target_os = "macos")]
#[test]
fn inspection_fails_closed_without_process_isolation() {
    assert_eq!(confine().unwrap_err().kind(), io::ErrorKind::Unsupported);
}
