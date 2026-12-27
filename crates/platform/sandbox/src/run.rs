use std::{
    fs::File,
    future::pending,
    io,
    num::NonZeroUsize,
    process::{Child, ChildStdout, ExitStatus},
    sync::Arc,
    time::Duration,
};

use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use tokio::{
    io::{Interest, unix::AsyncFd},
    sync::{Semaphore, oneshot, watch},
    task::JoinHandle,
    time::{Instant, sleep, sleep_until, timeout_at},
};

#[cfg(feature = "wasmi-image-worker")]
use crate::InterpretedRequirements;
use crate::{PREFIX_LEN, Requirements, SetupError, WorkerCommand, WorkerProfile, input_length};

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("a worker executable must have an absolute path")]
    RelativeProgram,
    #[error(transparent)]
    Setup(#[from] SetupError),
    #[error("starting the worker: {0}")]
    Spawn(#[source] io::Error),
    #[error("reading the worker: {0}")]
    Output(#[source] io::Error),
    #[error("worker stdout exceeded its limit")]
    OutputLimit,
    #[error("worker stdout must reach EOF before finishing")]
    OutputNotDrained,
    #[error("worker timed out")]
    Timeout,
    #[error("worker was cancelled")]
    Cancelled,
    #[error("reaping the worker: {0}")]
    Cleanup(#[source] io::Error),
    #[error("worker supervision ended unexpectedly: {0}")]
    Supervisor(#[from] tokio::task::JoinError),
}

/// Owns the concurrency budget shared by its cooperating workers.
#[derive(Clone)]
pub struct Sandbox(Arc<Semaphore>);

#[derive(Clone, Copy)]
struct Launch {
    worker: WorkerProfile,
    wall_time: Duration,
    max_stdout: u64,
}

impl Sandbox {
    pub fn new(concurrency: NonZeroUsize) -> Self {
        Self(Arc::new(Semaphore::new(concurrency.get())))
    }

    /// Starts a worker and waits for its confinement acknowledgement.
    /// The Tokio runtime must have I/O and time enabled.
    pub async fn start(
        &self,
        command: &WorkerCommand,
        input: File,
        requirements: Requirements,
    ) -> Result<WorkerRun, RunError> {
        self.start_command(
            command,
            input,
            Launch {
                worker: WorkerProfile::Native(requirements.worker),
                wall_time: requirements.wall_time,
                max_stdout: requirements.max_stdout,
            },
        )
        .await
    }

    /// Starts a cooperating interpreter worker and waits for its runtime setup acknowledgement.
    /// The guest budget is separate from the native process controls of the host.
    #[cfg(feature = "wasmi-image-worker")]
    pub async fn start_interpreted(
        &self,
        command: &WorkerCommand,
        input: File,
        requirements: InterpretedRequirements,
    ) -> Result<WorkerRun, RunError> {
        self.start_command(
            command,
            input,
            Launch {
                worker: WorkerProfile::Interpreted(requirements.worker),
                wall_time: requirements.wall_time,
                max_stdout: requirements.max_stdout,
            },
        )
        .await
    }

    async fn start_command(
        &self,
        command: &WorkerCommand,
        input: File,
        requirements: Launch,
    ) -> Result<WorkerRun, RunError> {
        let command = command.clone();
        self.start_with(requirements, move |deadline, output| {
            check_launch(deadline, output)?;
            input_length(&input, true)?;
            check_launch(deadline, output)?;
            command
                .command(requirements.worker)
                .and_then(|mut command| command.stdin(input).spawn())
                .map_err(RunError::Spawn)
        })
        .await
    }

    async fn start_with(
        &self,
        requirements: Launch,
        launch: impl FnOnce(Instant, &oneshot::Sender<Pipe>) -> Result<Child, RunError> + Send + 'static,
    ) -> Result<WorkerRun, RunError> {
        let deadline = Instant::now()
            .checked_add(requirements.wall_time)
            .filter(|_| !requirements.wall_time.is_zero())
            .ok_or(SetupError::InvalidLimits)?;
        requirements.worker.validate()?;
        let permit = timeout_at(deadline, self.0.clone().acquire_owned())
            .await
            .map_err(|_| RunError::Timeout)?
            .map_err(|_| RunError::Cancelled)?;
        if Instant::now() >= deadline {
            return Err(RunError::Timeout);
        }
        let (output, output_rx) = oneshot::channel();
        let (cancel, cancelled) = oneshot::channel();
        let (drained, drained_rx) = oneshot::channel();
        let (abort, aborted) = watch::channel(false);
        let owner = tokio::spawn(async move {
            let _permit = permit;
            let launch = tokio::task::spawn_blocking(move || {
                launch(deadline, &output).map(|child| (ChildOwner(child), output))
            });
            supervise(launch, deadline, cancelled, drained_rx, abort).await
        });
        let mut run = WorkerRun {
            cancel: Some(cancel),
            owner,
            drained: Some(drained),
            stdout: None,
            remaining: requirements.max_stdout,
            aborted,
        };
        run.stdout = match timeout_at(deadline, output_rx).await {
            Ok(Ok(output)) => Some(output),
            Ok(Err(_)) => {
                let result = timeout_at(deadline, &mut run.owner)
                    .await
                    .map_err(|_| RunError::Timeout)?;
                result??;
                return Err(SetupError::BeforeReady.into());
            }
            Err(_) => return Err(RunError::Timeout),
        };
        run.ready(requirements.worker.magic()).await?;
        Ok(run)
    }
}

struct Pipe(AsyncFd<ChildStdout>);

fn check_launch(deadline: Instant, output: &oneshot::Sender<Pipe>) -> Result<(), RunError> {
    if Instant::now() >= deadline {
        Err(RunError::Timeout)
    } else if output.is_closed() {
        Err(RunError::Cancelled)
    } else {
        Ok(())
    }
}

impl Pipe {
    fn register(stdout: ChildStdout) -> io::Result<Self> {
        let flags = fcntl_getfl(&stdout)?;
        fcntl_setfl(&stdout, flags | OFlags::NONBLOCK)?;
        // SAFETY: the pipe owns a stable descriptor and never replaces it while registered.
        #[allow(unsafe_code)]
        let registered = unsafe { AsyncFd::register_with_interest(stdout, Interest::READABLE) };
        registered.map(Self).map_err(|error| error.into_parts().1)
    }

    async fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut ready = self.0.readable().await?;
            if let Ok(result) =
                ready.try_io(|fd| rustix::io::read(fd.get_ref(), &mut *buffer).map_err(Into::into))
            {
                return result;
            }
        }
    }
}

/// Dropping a run signals its task to kill and reap the child.
pub struct WorkerRun {
    cancel: Option<oneshot::Sender<()>>,
    owner: JoinHandle<Result<ExitStatus, RunError>>,
    drained: Option<oneshot::Sender<()>>,
    stdout: Option<Pipe>,
    remaining: u64,
    aborted: watch::Receiver<bool>,
}

impl WorkerRun {
    async fn ready(&mut self, magic: [u8; 4]) -> Result<(), RunError> {
        let mut prefix = [0; PREFIX_LEN];
        let mut filled = 0;
        while filled < PREFIX_LEN {
            let read = self.read_pipe(&mut prefix[filled..]).await?;
            if read == 0 {
                return Err(SetupError::BeforeReady.into());
            }
            filled += read;
        }
        SetupError::check_prefix(magic, prefix).map_err(Into::into)
    }

    async fn read_pipe(&mut self, buffer: &mut [u8]) -> Result<usize, RunError> {
        let stdout = self.stdout.as_ref().ok_or(RunError::Cancelled)?;
        tokio::select! {
            biased;
            () = timed_out(&mut self.aborted) => Err(RunError::Timeout),
            result = stdout.read(buffer) => result.map_err(RunError::Output),
        }
    }

    /// Reads bounded payload bytes. At the limit, a further read validates EOF.
    pub async fn read(&mut self, buffer: &mut [u8]) -> Result<usize, RunError> {
        if self.cancel.is_none() {
            return Err(RunError::Cancelled);
        }
        if self.drained.is_none() || buffer.is_empty() {
            return Ok(0);
        }
        let result = if self.remaining == 0 {
            match self.read_pipe(&mut [0]).await {
                Ok(0) => Ok(0),
                Ok(_) => Err(RunError::OutputLimit),
                Err(error) => Err(error),
            }
        } else {
            let max = self.remaining.min(buffer.len() as u64) as usize;
            self.read_pipe(&mut buffer[..max]).await
        };
        match result {
            Ok(0) => {
                drop(self.stdout.take());
                if let Some(drained) = self.drained.take() {
                    let _ = drained.send(());
                }
            }
            Ok(count) => self.remaining -= count as u64,
            Err(_) => {
                drop(self.stdout.take());
                drop(self.cancel.take());
            }
        }
        result
    }

    /// Returns the exit status after bounded stdout reaches EOF.
    pub async fn finish(mut self) -> Result<ExitStatus, RunError> {
        if self.drained.is_some() {
            return Err(RunError::OutputNotDrained);
        }
        tokio::select! {
            biased;
            () = timed_out(&mut self.aborted) => Err(RunError::Timeout),
            result = &mut self.owner => result?,
        }
    }

    /// Cancels an active run and waits for the owner task to reap it.
    pub async fn cancel_and_wait(self) -> Result<(), RunError> {
        drop(self.cancel);
        drop(self.stdout);
        match self.owner.await? {
            Ok(_) | Err(RunError::Cancelled | RunError::Timeout) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

async fn timed_out(aborted: &mut watch::Receiver<bool>) {
    if aborted.wait_for(|value| *value).await.is_err() {
        pending().await
    }
}

/// Keeps responsibility for the child even if creating its async reader fails.
struct ChildOwner(Child);

impl ChildOwner {
    async fn wait(&mut self) -> io::Result<ExitStatus> {
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            // The number of children is bounded. WNOHANG keeps a stalled reap off the executor.
            sleep(Duration::from_millis(10)).await;
        }
    }

    async fn terminate(&mut self) -> Result<(), RunError> {
        if self.0.try_wait().map_err(RunError::Cleanup)?.is_none() {
            let kill = self.0.kill();
            let reap = self.wait().await;
            kill.and(reap.map(|_| ())).map_err(RunError::Cleanup)?;
        }
        Ok(())
    }
}

impl Drop for ChildOwner {
    fn drop(&mut self) {
        // Runtime teardown may interrupt the normal asynchronous kill and reap.
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.try_wait();
        }
    }
}

async fn supervise(
    mut launch: JoinHandle<Result<(ChildOwner, oneshot::Sender<Pipe>), RunError>>,
    deadline: Instant,
    mut cancelled: oneshot::Receiver<()>,
    drained: oneshot::Receiver<()>,
    abort: watch::Sender<bool>,
) -> Result<ExitStatus, RunError> {
    let launched = tokio::select! {
        biased;
        _ = &mut cancelled => Err(RunError::Cancelled),
        () = sleep_until(deadline) => Err(RunError::Timeout),
        result = &mut launch => Ok(result),
    };
    let (mut child, output) = match launched {
        Ok(result) => result??,
        Err(error) => {
            // A running blocking task may still return a child after the caller has left.
            launch.abort();
            if let Ok(Ok((mut child, _))) = launch.await {
                child.terminate().await?;
            }
            return Err(error);
        }
    };

    let pipe = child
        .0
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing stdout pipe"))
        .and_then(Pipe::register);
    match pipe {
        Ok(pipe) => {
            if output.send(pipe).is_err() {
                child.terminate().await?;
                return Err(RunError::Cancelled);
            }
        }
        Err(error) => {
            child.terminate().await?;
            return Err(RunError::Output(error));
        }
    }

    let outcome = tokio::select! {
        biased;
        _ = cancelled => Err(RunError::Cancelled),
        () = sleep_until(deadline) => {
            let _ = abort.send(true);
            Err(RunError::Timeout)
        }
        result = async {
            let exit = child.wait().await.map_err(RunError::Cleanup)?;
            drained.await.map_err(|_| RunError::Cancelled)?;
            Ok(exit)
        } => result,
    };
    if outcome.is_err() {
        child.terminate().await?;
    }
    outcome
}

#[cfg(all(
    test,
    target_os = "linux",
    target_endian = "little",
    target_pointer_width = "64",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod tests {
    use super::*;
    use crate::{MemoryLimit, WorkerLimits};
    use std::{
        path::Path,
        process::{Command, Stdio},
        sync::mpsc,
    };

    #[test]
    #[ignore = "only started as the late child"]
    fn late_child() {
        std::thread::sleep(Duration::from_secs(30));
    }

    fn lingering_child(stdout: Stdio) -> Result<Child, RunError> {
        Command::new(std::env::current_exe().map_err(RunError::Spawn)?)
            .args(["--ignored", "--exact", "run::tests::late_child"])
            .stdout(stdout)
            .spawn()
            .map_err(RunError::Spawn)
    }

    const REQUIREMENTS: Launch = Launch {
        worker: WorkerProfile::Native(WorkerLimits {
            cpu_seconds: 1,
            memory: MemoryLimit::DataBytes(64 << 20),
        }),
        wall_time: Duration::from_secs(2),
        max_stdout: 1,
    };

    #[tokio::test]
    async fn a_late_spawn_keeps_its_permit_until_reaped() {
        let sandbox = Sandbox::new(NonZeroUsize::MIN);
        let launcher = sandbox.clone();
        let (begun, begun_rx) = oneshot::channel();
        let (release, release_rx) = mpsc::channel();
        let (pid, pid_rx) = oneshot::channel();
        let caller = tokio::spawn(async move {
            launcher
                .start_with(REQUIREMENTS, move |_, _| {
                    let _ = begun.send(());
                    release_rx
                        .recv_timeout(REQUIREMENTS.wall_time * 4)
                        .map_err(|_| RunError::Cancelled)?;
                    let child = lingering_child(Stdio::piped())?;
                    let _ = pid.send(child.id());
                    Ok(child)
                })
                .await
        });
        begun_rx.await.unwrap();
        assert!(matches!(caller.await.unwrap(), Err(RunError::Timeout)));
        assert_eq!(sandbox.0.available_permits(), 0);
        release.send(()).unwrap();
        let pid = pid_rx.await.unwrap();
        let _permit = tokio::time::timeout(Duration::from_secs(5), sandbox.0.acquire())
            .await
            .unwrap()
            .unwrap();
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }

    #[tokio::test]
    async fn a_missing_stdout_pipe_does_not_orphan_the_child() {
        let sandbox = Sandbox::new(NonZeroUsize::MIN);
        let (pid, pid_rx) = oneshot::channel();
        let result = sandbox
            .start_with(REQUIREMENTS, move |_, _| {
                let child = lingering_child(Stdio::null())?;
                let _ = pid.send(child.id());
                Ok(child)
            })
            .await;
        assert!(matches!(result, Err(RunError::Output(_))));
        let pid = pid_rx.await.unwrap();
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
        assert_eq!(sandbox.0.available_permits(), 1);
    }
}
