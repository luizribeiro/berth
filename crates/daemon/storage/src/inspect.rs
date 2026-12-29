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
use roost_api::{Problem, ProblemCode};
use roost_image_codec::{
    MAX_HEADER, inspect_prefix,
    worker_v1::{self, Policy, REFUSED, RESOURCE, Report},
};
use roost_sandbox::{
    InterpreterLimits, ManagedWorker, MemoryLimit, Requirements, RunError, Sandbox, WorkerCommand,
    WorkerLimits, WorkerMode, WorkerRun, enter_worker,
};
use roost_types::{ImageFormat, Sha256};
use tokio::time::timeout;

use crate::{internal, qcow2, service::COPIES, staging::Staged};

/// A Mac cannot confine the native decoder.
const INTERPRETED: bool = cfg!(target_os = "macos");
/// On a Mac `roostd user up` stops a node that has not answered within five seconds.
const PROBE_TIME: Duration = Duration::from_secs(if INTERPRETED { 3 } else { 10 });
const MAX_REPORT: u64 = 4 << 10;
// An inspection needs a slot even when every conversion is using one.
const WORKERS: NonZeroUsize = NonZeroUsize::new(COPIES + 1).expect("at least one worker");

/// The image is the standard input.
#[derive(Debug, clap::Args)]
pub struct InspectArgs {
    #[arg(long)]
    pub format: ImageFormat,
    #[arg(long, requires = "raw_size")]
    pub expand: Option<Sha256>,
    #[arg(long, requires = "expand")]
    raw_size: Option<u64>,
    #[arg(long = "sandbox-worker", hide = true)]
    sandbox_worker: Option<ManagedWorker>,
}

fn worker_limits(policy: &Policy, interpreted: bool) -> WorkerLimits {
    let (memory, interpreter) = if interpreted {
        (
            MemoryLimit::AddressSpaceHeadroom(policy.native_address_space_headroom.get()),
            Some(InterpreterLimits {
                linear_memory_pages: policy.linear_memory_pages,
                fuel: policy.fuel,
            }),
        )
    } else {
        (MemoryLimit::DataBytes(policy.linux_data_bytes.get()), None)
    };
    WorkerLimits {
        cpu_seconds: policy.cpu_seconds.get(),
        memory,
        interpreter,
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
    let expansion = args.expand.zip(args.raw_size);
    // A Mac must refuse these limits, because this decoder is native on every host.
    let limits = worker_limits(&worker_v1::policy(expansion.is_some()), false);
    // SAFETY: the executable dispatches here before starting the daemon or opening files.
    let input = unsafe { enter_worker(mode, limits) }?;
    if let Some((digest, size)) = expansion {
        anyhow::ensure!(args.format == ImageFormat::Qcow2, "expected a qcow2 image");
        let mut output = io::stdout().lock();
        let raw = match qcow2::expand(input.file(), input.length(), digest, size, &mut output) {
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
    image.take(MAX_HEADER as u64).read_to_end(&mut start)?;
    Ok(match inspect_prefix(&start, length, format) {
        Ok(virtual_size) => Report::Accepted { virtual_size },
        Err(error) => Report::Refused {
            reason: error.to_string(),
        },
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
        let prepare = async {
            let program =
                program.map_err(|error| internal(format!("the path of roostd: {error}")))?;
            #[cfg(target_os = "macos")]
            let program = tokio::task::spawn_blocking(move || packaged_helper(&program))
                .await
                .map_err(|error| internal(format!("resolving the image worker: {error}")))?
                .map_err(|error| internal(format!("opening the packaged image worker: {error}")))?;
            let inspector = ChildInspector {
                program,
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
        timeout(worker_v1::policy(true).wall_time, async {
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

#[derive(Clone, Copy)]
struct ExpansionRequest {
    digest: Sha256,
    size: u64,
}

impl ChildInspector {
    async fn start(
        &self,
        image: File,
        format: ImageFormat,
        expand: Option<ExpansionRequest>,
        max_stdout: u64,
    ) -> Result<WorkerRun, Problem> {
        let expanding = expand.is_some();
        let mut args = Vec::new();
        if !INTERPRETED {
            args.push("inspect-image".to_owned());
        }
        args.extend(["--format".to_owned(), format.as_str().to_owned()]);
        if let Some(ExpansionRequest { digest, size }) = expand {
            args.extend([
                "--expand".to_owned(),
                digest.to_string(),
                "--raw-size".to_owned(),
                size.to_string(),
            ]);
        }
        let action = if expanding { "expanding" } else { "inspecting" };
        let command = WorkerCommand::new(&self.program, args)
            .map_err(|error| worker_problem(action, error))?;
        let policy = worker_v1::policy(expanding);
        self.sandbox
            .start(
                &command,
                image,
                Requirements {
                    worker: worker_limits(&policy, INTERPRETED),
                    wall_time: policy.wall_time,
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
            return Err(resource_failure(status).unwrap_or_else(|| {
                internal(format!("inspecting the image: worker ended with {status}"))
            }));
        }
        serde_json::from_slice(&printed)
            .map_err(|error| internal(format!("reading the image inspection report: {error}")))
    }

    async fn expand(&self, image: File, digest: Sha256, size: u64) -> Result<WorkerRun, Problem> {
        let expand = ExpansionRequest { digest, size };
        let budget = expand
            .size
            .checked_add(32)
            .ok_or_else(|| internal("expanded image size overflows"))?;
        self.start(image, ImageFormat::Qcow2, Some(expand), budget)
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

#[cfg(any(target_os = "macos", test))]
fn packaged_helper(program: &std::path::Path) -> io::Result<PathBuf> {
    let helper = program.canonicalize()?.with_file_name("roost-image-worker");
    if helper.canonicalize()? != helper || !helper.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected the packaged sibling image worker",
        ));
    }
    Ok(helper)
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
    resource_failure(status).unwrap_or_else(|| {
        internal(format!(
            "expanding the image: incomplete output or worker exited with {status}"
        ))
    })
}

fn resource_failure(status: ExitStatus) -> Option<Problem> {
    (status.code() == Some(i32::from(RESOURCE))).then(|| Problem {
        title: "Image exceeds this node's sandbox budget".into(),
        ..Problem::new(
            ProblemCode::NoCapacity,
            "the image worker exhausted its resource budget",
        )
        .with_hint("import a verified RAW image or convert it on another capable node")
    })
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
                Expansion::Stage(staged) => staged.write_expanded_raw(bytes).await?,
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
        let raw =
            qcow2::expand(&image, length, digest, size, &mut bytes).map_err(|_| cannot_expand())?;
        assert_eq!(size, bytes.len() as u64);
        staged.write_expanded_raw(&bytes).await?;
        Ok(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[ignore = "requires ROOST_PACKAGED_DAEMON with its image worker; shows image.inspect image.expand on any"]
    async fn the_packaged_interpreter_passes_the_startup_probe() {
        let daemon = std::env::var_os("ROOST_PACKAGED_DAEMON")
            .expect("set ROOST_PACKAGED_DAEMON to the packaged roostd executable");
        let inspector = ImageInspector::probe(Ok(daemon.into())).await;
        assert!(inspector.available(), "{:?}", inspector.check_available());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_hung_interpreter_leaves_the_node_time_to_answer() {
        use std::{os::unix::fs::PermissionsExt as _, time::Instant};

        let package = tempfile::tempdir().unwrap();
        let daemon = package.path().join("roostd");
        fs::write(&daemon, []).unwrap();
        let helper = package.path().join("roost-image-worker");
        fs::write(&helper, "#!/bin/sh\nexec /bin/sleep 60\n").unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();

        let started = Instant::now();
        let inspector = ImageInspector::probe(Ok(daemon)).await;
        assert!(!inspector.available());
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(5));
        let release = std::process::Command::new("/usr/bin/uname")
            .arg("-r")
            .output()
            .unwrap();
        if release.stdout.starts_with(b"27.") {
            assert!(
                elapsed >= PROBE_TIME,
                "the worker failed before the timeout"
            );
        }
    }

    #[test]
    fn expansion_keeps_resource_and_codec_failures_distinct() {
        use roost_image_codec::worker_v1::FAILED;
        use std::os::unix::process::ExitStatusExt;

        for (exit, code) in [
            (REFUSED, ProblemCode::Unprocessable),
            (RESOURCE, ProblemCode::NoCapacity),
            (FAILED, ProblemCode::Internal),
        ] {
            let status = ExitStatus::from_raw(i32::from(exit) << 8);
            let problem = expansion_failed(status);
            assert_eq!(problem.code, code);
            if exit == RESOURCE {
                assert_eq!(problem.status, 503);
                assert_eq!(problem.title, "Image exceeds this node's sandbox budget");
                assert_eq!(
                    problem.hint.as_deref(),
                    Some("import a verified RAW image or convert it on another capable node")
                );
            }
        }
    }

    #[test]
    fn the_worker_is_told_the_format_by_name() {
        use clap::Parser as _;

        #[derive(clap::Parser)]
        struct Command {
            #[command(flatten)]
            args: InspectArgs,
        }

        let parse = |name| Command::try_parse_from(["inspect-image", "--format", name]);
        for format in [ImageFormat::Qcow2, ImageFormat::Raw] {
            assert_eq!(parse(format.as_str()).unwrap().args.format, format);
        }
        for other in ["RAW", "iso", ""] {
            assert!(parse(other).is_err());
        }
    }

    #[test]
    fn the_interpreter_must_be_a_canonical_sibling_of_the_daemon() {
        let location = tempfile::tempdir().unwrap();
        let package = location.path().join("package");
        fs::create_dir(&package).unwrap();
        let daemon = package.join("roostd");
        fs::write(&daemon, []).unwrap();
        let alias = location.path().join("roostd");
        symlink(&daemon, &alias).unwrap();

        assert_eq!(
            packaged_helper(&alias).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let helper = package.join("roost-image-worker");
        fs::write(&helper, []).unwrap();
        assert_eq!(
            packaged_helper(&alias).unwrap(),
            helper.canonicalize().unwrap()
        );

        fs::remove_file(&helper).unwrap();
        symlink(&alias, &helper).unwrap();
        assert_eq!(
            packaged_helper(&alias).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
