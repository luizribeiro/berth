//! Image headers and qcow2 data are read in a confined worker.

use std::{
    fs::File,
    io::{self, Read, Write},
    num::NonZeroUsize,
    path::PathBuf,
    process::{ExitCode, ExitStatus},
    time::Duration,
};

use async_trait::async_trait;
use berth_api::{Problem, ProblemCode};
use berth_sandbox::{
    ManagedWorker, MemoryLimit, Requirements, RunError, Sandbox, WorkerCommand, WorkerLimits,
    WorkerMode, WorkerRun, enter_worker,
};
use berth_types::{ImageFormat, Sha256};
use serde::{Deserialize, Serialize};
use tokio::time::timeout;

use crate::{internal, qcow2, service::COPIES, staging::Staged};

const PATIENCE: Duration = Duration::from_secs(30);
const EXPANSION: Duration = Duration::from_secs(1800);
const PROBE_TIME: Duration = Duration::from_secs(10);
const MAX_REPORT: u64 = 4 << 10;
const MAX_MEMORY: u64 = 64 << 20;
const REFUSED: u8 = 3;
// An inspection needs a slot even when every conversion is using one.
const WORKERS: NonZeroUsize = NonZeroUsize::new(COPIES + 1).expect("at least one worker");

/// The image is the standard input.
#[derive(Debug, clap::Args)]
pub struct InspectArgs {
    #[arg(long, value_parser = parse_format)]
    pub format: ImageFormat,
    #[arg(long)]
    pub expand: Option<Sha256>,
    #[arg(long = "sandbox-worker", hide = true)]
    sandbox_worker: Option<ManagedWorker>,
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

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
enum Report {
    Accepted { virtual_size: u64 },
    Refused { reason: String },
}

const fn worker_limits(expand: bool) -> WorkerLimits {
    WorkerLimits {
        cpu_seconds: if expand { EXPANSION.as_secs() } else { 5 },
        memory: MemoryLimit::DataBytes(MAX_MEMORY),
    }
}

/// Runs the cooperating image worker.
///
/// # Safety
///
/// Only call from the single-threaded worker entry point before opening or taking
/// ownership of descriptors other than stdio. See the sandbox startup contract.
#[allow(unsafe_code)]
pub unsafe fn main(args: InspectArgs) -> anyhow::Result<ExitCode> {
    let mode = args
        .sandbox_worker
        .map_or(WorkerMode::Direct, WorkerMode::Managed);
    // SAFETY: the executable dispatches here before starting the daemon or opening files.
    let input = unsafe { enter_worker(mode, worker_limits(args.expand.is_some())) }?;
    if let Some(digest) = args.expand {
        anyhow::ensure!(args.format == ImageFormat::Qcow2, "expected a qcow2 image");
        let mut output = io::stdout().lock();
        let raw = match qcow2::expand(input.file(), input.length(), digest, &mut output) {
            Err(error)
                if args.sandbox_worker.is_some()
                    && matches!(
                        error.kind(),
                        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
                    ) =>
            {
                return Ok(ExitCode::from(REFUSED));
            }
            other => other?,
        };
        output.write_all(raw.as_bytes())?;
        output.flush()?;
    } else {
        let report = inspect(input.file(), input.length(), args.format)?;
        serde_json::to_writer(io::stdout().lock(), &report)?;
    }
    Ok(ExitCode::SUCCESS)
}

fn inspect(image: &File, length: u64, format: ImageFormat) -> io::Result<Report> {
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

/// Startup evidence shared with the node's provisioning capability.
pub struct ImageInspector(Result<ChildInspector, Problem>);

impl ImageInspector {
    pub async fn probe(program: io::Result<PathBuf>) -> Self {
        Self(Self::prepare(program).await)
    }

    async fn prepare(program: io::Result<PathBuf>) -> Result<ChildInspector, Problem> {
        if cfg!(target_os = "macos") {
            return Err(Problem::not_implemented("image inspection on macOS")
                .with_hint("use a blank raw volume"));
        }
        let prepare = async {
            let inspector = ChildInspector {
                program: program
                    .map_err(|error| internal(format!("the path of berthd: {error}")))?,
                sandbox: Sandbox::new(WORKERS),
            };
            inspector.probe().await?;
            Ok::<_, Problem>(inspector)
        };
        match timeout(PROBE_TIME, prepare).await {
            Ok(Ok(inspector)) => Ok(inspector),
            Ok(Err(problem)) => {
                tracing::warn!(%problem, "image isolation check failed");
                Err(unavailable())
            }
            Err(_) => {
                tracing::warn!("image isolation check timed out");
                Err(unavailable())
            }
        }
    }

    pub fn available(&self) -> bool {
        self.0.is_ok()
    }

    fn worker(&self) -> Result<&ChildInspector, Problem> {
        self.0.as_ref().map_err(Clone::clone)
    }
}

#[async_trait]
impl Inspector for ImageInspector {
    fn check_available(&self) -> Result<(), Problem> {
        self.worker().map(|_| ())
    }

    async fn inspect(&self, image: File, format: ImageFormat) -> Result<u64, Problem> {
        accepted(self.worker()?.inspect(image, format).await?)
    }

    async fn expand(
        &self,
        image: File,
        digest: Sha256,
        size: u64,
        staged: &mut Staged,
    ) -> Result<Sha256, Problem> {
        timeout(EXPANSION, async {
            let run = self.worker()?.expand(image, digest, size).await?;
            expanded(run, size, Expansion::Stage(staged)).await
        })
        .await
        .map_err(|_| worker_problem("expanding", RunError::Timeout))?
    }
}

struct ChildInspector {
    program: PathBuf,
    sandbox: Sandbox,
}

impl ChildInspector {
    async fn start(
        &self,
        image: File,
        format: ImageFormat,
        expand: Option<Sha256>,
        max_stdout: u64,
    ) -> Result<WorkerRun, Problem> {
        let expanding = expand.is_some();
        let mut args = vec![
            "inspect-image".to_owned(),
            "--format".to_owned(),
            format_key(format).to_owned(),
        ];
        if let Some(digest) = expand {
            args.extend(["--expand".to_owned(), digest.to_string()]);
        }
        let action = if expanding { "expanding" } else { "inspecting" };
        let command = WorkerCommand::new(&self.program, args)
            .map_err(|error| worker_problem(action, error))?;
        self.sandbox
            .start(
                &command,
                image,
                Requirements {
                    worker: worker_limits(expanding),
                    wall_time: if expanding { EXPANSION } else { PATIENCE },
                    max_stdout,
                },
            )
            .await
            .map_err(|error| worker_problem(action, error))
    }

    async fn inspect(&self, image: File, format: ImageFormat) -> Result<Report, Problem> {
        let mut run = self.start(image, format, None, MAX_REPORT).await?;
        let mut printed = Vec::new();
        let mut buffer = [0; 1024];
        loop {
            let count = run
                .read(&mut buffer)
                .await
                .map_err(|error| worker_problem("inspecting", error))?;
            if count == 0 {
                break;
            }
            printed.extend_from_slice(&buffer[..count]);
        }
        let status = run
            .finish()
            .await
            .map_err(|error| worker_problem("inspecting", error))?;
        if !status.success() {
            return Err(internal(format!(
                "inspecting the image: worker ended with {status}"
            )));
        }
        serde_json::from_slice(&printed)
            .map_err(|error| internal(format!("reading the image inspection report: {error}")))
    }

    async fn expand(&self, image: File, digest: Sha256, size: u64) -> Result<WorkerRun, Problem> {
        let budget = size
            .checked_add(32)
            .ok_or_else(|| internal("expanded image size overflows"))?;
        self.start(image, ImageFormat::Qcow2, Some(digest), budget)
            .await
    }

    async fn probe(&self) -> Result<(), Problem> {
        const RAW: [u8; 512] = [0; 512];
        let (raw, qcow, digest) = tokio::task::spawn_blocking(|| {
            let qcow = qcow2::probe_image();
            Ok::<_, io::Error>((probe_file(&RAW)?, probe_file(&qcow)?, Sha256::of(&qcow)))
        })
        .await
        .map_err(|error| internal(format!("preparing the image isolation check: {error}")))?
        .map_err(|error| internal(format!("opening image isolation fixtures: {error}")))?;
        let size = RAW.len() as u64;
        if accepted(self.inspect(raw, ImageFormat::Raw).await?)? != size {
            return Err(internal("image isolation check reported the wrong size"));
        }
        let run = self.expand(qcow, digest, size).await?;
        let expanded_digest = expanded(run, size, Expansion::Probe).await?;
        if expanded_digest != Sha256::of(&RAW) {
            return Err(internal("image isolation check reported the wrong digest"));
        }
        Ok(())
    }
}

fn probe_file(bytes: &[u8]) -> io::Result<File> {
    let mut temporary = tempfile::NamedTempFile::new()?;
    temporary.write_all(bytes)?;
    File::open(temporary.path())
}

fn worker_problem(action: &str, error: RunError) -> Problem {
    match error {
        RunError::Timeout => Problem::new(
            ProblemCode::Timeout,
            format!("{action} the image took too long"),
        )
        .with_hint("retry or ask the node administrator to check image isolation"),
        error @ (RunError::Setup(_) | RunError::Spawn(_)) => {
            tracing::warn!(%error, action, "cannot start the image worker");
            unavailable()
        }
        error => {
            tracing::warn!(%error, action, "image worker failed");
            internal(format!("the image worker failed while {action} the image"))
                .with_hint("retry or ask the node administrator to check image isolation")
        }
    }
}

fn unavailable() -> Problem {
    Problem::new(ProblemCode::Unavailable, "image isolation is unavailable on this node")
        .with_hint("choose a node with working image isolation, use a blank volume, or ask the node administrator to check the sandbox")
}

fn expansion_failed(status: ExitStatus) -> Problem {
    if status.code() == Some(i32::from(REFUSED)) {
        return cannot_expand();
    }
    internal(format!(
        "expanding the image: incomplete output or worker exited with {status}"
    ))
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

enum Expansion<'a> {
    Stage(&'a mut Staged),
    Probe,
}

async fn expanded(
    mut run: WorkerRun,
    mut size: u64,
    mut output: Expansion<'_>,
) -> Result<Sha256, Problem> {
    // The staged bytes are checked against the trailer before admission.
    let mut buffer = vec![0; 256 << 10];
    let mut raw = [0; 32];
    let mut trailer = &mut raw[..];
    while size != 0 || !trailer.is_empty() {
        let reading_image = size != 0;
        let count = if reading_image {
            let take = size.min(buffer.len() as u64) as usize;
            run.read(&mut buffer[..take]).await
        } else {
            run.read(trailer).await
        }
        .map_err(|error| worker_problem("expanding", error))?;
        if count == 0 {
            let status = run
                .finish()
                .await
                .map_err(|error| worker_problem("expanding", error))?;
            return Err(expansion_failed(status));
        }
        if reading_image {
            let bytes = &buffer[..count];
            match &mut output {
                Expansion::Stage(staged) => staged.write_local(bytes).await?,
                Expansion::Probe if bytes.iter().any(|byte| *byte != 0) => {
                    return Err(internal("image isolation check expanded unexpected bytes"));
                }
                Expansion::Probe => {}
            }
            size -= count as u64;
        } else {
            trailer = &mut trailer[count..];
        }
    }
    if run
        .read(&mut buffer[..1])
        .await
        .map_err(|error| worker_problem("expanding", error))?
        != 0
    {
        return Err(internal("expanding the image: output beyond the digest"));
    }
    let status = run
        .finish()
        .await
        .map_err(|error| worker_problem("expanding", error))?;
    if !status.success() {
        return Err(expansion_failed(status));
    }
    Ok(Sha256::new(raw))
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
        let length = image
            .metadata()
            .map_err(|error| internal(error.to_string()))?
            .len();
        accepted(inspect(&image, length, format).map_err(|error| internal(error.to_string()))?)
    }

    async fn expand(
        &self,
        image: File,
        digest: Sha256,
        size: u64,
        staged: &mut Staged,
    ) -> Result<Sha256, Problem> {
        let mut bytes = Vec::new();
        let length = image
            .metadata()
            .map_err(|error| internal(error.to_string()))?
            .len();
        let raw = qcow2::expand(&image, length, digest, &mut bytes).map_err(|_| cannot_expand())?;
        assert_eq!(size, bytes.len() as u64);
        staged.write_local(&bytes).await?;
        Ok(raw)
    }
}
