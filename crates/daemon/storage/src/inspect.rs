//! `berthd inspect-image`: reads an image's header in a process of its own, because the image is
//! untrusted.

use std::{
    fs::File,
    io::{self, Read, Write},
    os::fd::AsFd,
    path::PathBuf,
    process::Stdio,
    time::Duration,
};

use async_trait::async_trait;
use berth_api::{Problem, ProblemCode};
use berth_types::{ImageFormat, Sha256};
#[cfg(not(target_os = "macos"))]
use rustix::process::{DumpableBehavior, Resource, Rlimit, set_dumpable_behavior, setrlimit};
use serde::{Deserialize, Serialize};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

use crate::{internal, qcow2, staging::Staged};

/// Far more than reading one header takes, also on a busy machine.
const PATIENCE: Duration = Duration::from_secs(30);
const EXPANSION: Duration = Duration::from_secs(1800);
const MAX_REPORT: u64 = 4 << 10;
#[cfg(not(target_os = "macos"))]
const MAX_MEMORY: u64 = 64 << 20;

/// The image is the standard input.
#[derive(Debug, clap::Args)]
pub struct InspectArgs {
    #[arg(long, value_parser = parse_format)]
    pub format: ImageFormat,
    #[arg(long)]
    pub expand: Option<Sha256>,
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
    confine(args.expand.is_some())?;
    if let Some(digest) = args.expand {
        anyhow::ensure!(args.format == ImageFormat::Qcow2, "expected a qcow2 image");
        let mut output = io::stdout().lock();
        let raw = qcow2::expand(&image, digest, &mut output)?;
        output.write_all(raw.as_bytes())?;
        output.flush()?;
        return Ok(());
    }
    let report = inspect(&image, args.format)?;
    serde_json::to_writer(io::stdout().lock(), &report)?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn confine(_expand: bool) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "image inspection requires Linux process isolation",
    ))
}

#[cfg(not(target_os = "macos"))]
/// From here on the process can only read what is open, compute and print.
fn confine(expand: bool) -> io::Result<()> {
    rustix::thread::set_no_new_privs(true)?;
    // A limit does not stop dumps that go to a program such as systemd-coredump.
    set_dumpable_behavior(DumpableBehavior::NotDumpable)?;
    for (resource, limit) in [
        (Resource::Cpu, if expand { EXPANSION.as_secs() } else { 5 }),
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
pub(crate) trait Inspector: Send + Sync {
    fn check_available(&self) -> Result<(), Problem> {
        Ok(())
    }

    async fn inspect(&self, image: File, format: ImageFormat) -> Result<u64, Problem>;

    async fn expand(
        &self,
        _image: File,
        _digest: Sha256,
        _size: u64,
        _staged: &mut Staged,
    ) -> Result<Sha256, Problem> {
        Err(Problem::not_implemented("qcow2 expansion"))
    }
}

/// Runs `inspect-image` of this program.
pub struct ChildInspector {
    pub program: PathBuf,
}

impl ChildInspector {
    fn command(&self, image: File, format: ImageFormat) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(["inspect-image", "--format", format_key(format)])
            .env_clear()
            .stdin(Stdio::from(image))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        command
    }

    async fn run(&self, image: File, format: ImageFormat) -> io::Result<Report> {
        let mut child = self.command(image, format).spawn()?;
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

    async fn unpack(
        &self,
        image: File,
        digest: Sha256,
        size: u64,
        staged: &mut Staged,
    ) -> Result<Sha256, Problem> {
        let mut child = self
            .command(image, ImageFormat::Qcow2)
            .arg("--expand")
            .arg(digest.to_string())
            .spawn()
            .map_err(|e| internal(format!("starting the image inspector: {e}")))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| internal("no image stream"))?;
        // Both framing and digest come from outside this process. Admission checks the
        // digest independently before the bytes are ever published as a raw image.
        let mut bytes = (&mut stdout).take(size);
        let mut buffer = vec![0; 256 << 10];
        while bytes.limit() != 0 {
            let count = bytes.read(&mut buffer).await.map_err(|_| cannot_expand())?;
            if count == 0 {
                return Err(cannot_expand());
            }
            staged.write_local(&buffer[..count]).await?;
        }
        let mut raw = [0; 32];
        stdout
            .read_exact(&mut raw)
            .await
            .map_err(|_| cannot_expand())?;
        if stdout
            .read(&mut buffer)
            .await
            .map_err(|_| cannot_expand())?
            != 0
            || !child.wait().await.map_err(|_| cannot_expand())?.success()
        {
            return Err(cannot_expand());
        }
        Ok(Sha256::new(raw))
    }
}

fn cannot_expand() -> Problem {
    Problem::new(
        ProblemCode::Unprocessable,
        "cannot expand the verified qcow2 image into a raw disk",
    )
    .with_hint(
        "use a standalone, clean qcow2 v3 image with standard L2 entries and no compression or DEFLATE, or import a raw image. Zstandard expansion is unavailable",
    )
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

    async fn expand(
        &self,
        image: File,
        digest: Sha256,
        size: u64,
        staged: &mut Staged,
    ) -> Result<Sha256, Problem> {
        self.check_available()?;
        timeout(EXPANSION, self.unpack(image, digest, size, staged))
            .await
            .map_err(|_| Problem::new(ProblemCode::Timeout, "expanding the image took too long"))?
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

    async fn expand(
        &self,
        image: File,
        digest: Sha256,
        size: u64,
        staged: &mut Staged,
    ) -> Result<Sha256, Problem> {
        let mut bytes = Vec::new();
        let raw = qcow2::expand(&image, digest, &mut bytes).map_err(|_| cannot_expand())?;
        assert_eq!(size, bytes.len() as u64);
        staged.write_local(&bytes).await?;
        Ok(raw)
    }
}

#[cfg(target_os = "macos")]
#[test]
fn inspection_fails_closed_without_process_isolation() {
    assert_eq!(
        confine(false).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
}
