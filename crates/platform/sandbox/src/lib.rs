//! Run a trusted, cooperating executable on a single read-only regular file.
//!
//! The application chooses an immutable executable and constructs its arguments.
//! Its worker dispatch must call [`enter_worker`] before reading or interpreting
//! input. A successful run only establishes framing and exit status. The caller
//! still validates any output before using it.

use std::{
    ffi::OsString, fs::File, io, path::PathBuf, process::Command, str::FromStr, time::Duration,
};

pub use run::{RunError, Sandbox, WorkerRun};
use rustix::fs::{FileType, OFlags, fcntl_getfl, fstat};

#[cfg(feature = "wasmi-image-worker")]
mod interpreted;
#[cfg_attr(
    all(
        target_os = "linux",
        target_pointer_width = "64",
        target_endian = "little",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    path = "linux.rs"
)]
#[cfg_attr(
    not(all(
        target_os = "linux",
        target_pointer_width = "64",
        target_endian = "little",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )),
    path = "unsupported.rs"
)]
mod platform;
mod run;

#[cfg(feature = "wasmi-image-worker")]
pub use interpreted::{
    InterpretedLimits, InterpretedRequirements, ManagedInterpreted, enter_interpreted,
};

#[derive(Clone, Copy)]
enum WorkerProfile {
    Native(WorkerLimits),
    #[cfg(feature = "wasmi-image-worker")]
    Interpreted(InterpretedLimits),
}

impl WorkerProfile {
    fn validate(self) -> Result<(), SetupError> {
        match self {
            Self::Native(limits) => limits.validate(),
            #[cfg(feature = "wasmi-image-worker")]
            Self::Interpreted(limits) => limits.validate(),
        }
    }

    fn magic(self) -> [u8; 4] {
        match self {
            Self::Native(_) => MAGIC,
            #[cfg(feature = "wasmi-image-worker")]
            Self::Interpreted(_) => interpreted::MAGIC,
        }
    }
}

/// A packaged executable with a trusted worker entry point.
#[derive(Clone)]
pub struct WorkerCommand {
    program: PathBuf,
    args: Vec<OsString>,
}

impl WorkerCommand {
    /// `program` must name a caller-trusted executable at an immutable absolute path.
    pub fn new(
        program: impl Into<PathBuf>,
        args: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> Result<Self, RunError> {
        let program = program.into();
        if !program.is_absolute() {
            return Err(RunError::RelativeProgram);
        }
        Ok(Self {
            program,
            args: args.into_iter().map(Into::into).collect(),
        })
    }

    fn command(&self, profile: WorkerProfile) -> io::Result<Command> {
        use std::process::Stdio;

        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .env_clear()
            .current_dir("/")
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        match profile {
            WorkerProfile::Native(limits) => {
                command.arg(format!("--sandbox-worker={}", limits.encode()));
                platform::configure_launch(&mut command)?;
            }
            #[cfg(feature = "wasmi-image-worker")]
            WorkerProfile::Interpreted(limits) => {
                command.arg(format!("--sandbox-interpreted={}", limits.encode()));
                interpreted::configure_launch(&mut command)?;
            }
        }
        Ok(command)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryLimit {
    /// Limit data allocations through the native data rlimit.
    DataBytes(u64),
    /// Cap virtual address space at a measured startup baseline plus these bytes.
    AddressSpaceHeadroom(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkerLimits {
    pub cpu_seconds: u64,
    pub memory: MemoryLimit,
}

impl WorkerLimits {
    fn validate(self) -> Result<(), SetupError> {
        match self.memory {
            MemoryLimit::DataBytes(0 | u64::MAX)
            | MemoryLimit::AddressSpaceHeadroom(0 | u64::MAX) => {
                return Err(SetupError::InvalidLimits);
            }
            _ => {}
        }
        if matches!(self.cpu_seconds, 0 | u64::MAX) {
            return Err(SetupError::InvalidLimits);
        }
        platform::validate(self)
    }

    fn encode(self) -> String {
        let (kind, bytes) = match self.memory {
            MemoryLimit::DataBytes(bytes) => ("data", bytes),
            MemoryLimit::AddressSpaceHeadroom(bytes) => ("as-headroom", bytes),
        };
        format!("{}:{}:{kind}:{bytes}", VERSION, self.cpu_seconds)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Requirements {
    pub worker: WorkerLimits,
    pub wall_time: Duration,
    pub max_stdout: u64,
}

/// The value of the hidden `--sandbox-worker` option on a cooperating executable.
#[derive(Clone, Copy, Debug)]
pub struct ManagedWorker(WorkerLimits);

impl FromStr for ManagedWorker {
    type Err = SetupError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut fields = text.split(':');
        let (Some(version), Some(cpu), Some(memory), Some(bytes), None) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            return Err(SetupError::Protocol);
        };
        if version.parse::<u8>().ok() != Some(VERSION) {
            return Err(SetupError::Protocol);
        }
        let cpu_seconds = cpu.parse().map_err(|_| SetupError::InvalidLimits)?;
        let bytes = bytes.parse().map_err(|_| SetupError::InvalidLimits)?;
        let memory = match memory {
            "data" => MemoryLimit::DataBytes(bytes),
            "as-headroom" => MemoryLimit::AddressSpaceHeadroom(bytes),
            _ => return Err(SetupError::Protocol),
        };
        Ok(Self(WorkerLimits {
            cpu_seconds,
            memory,
        }))
    }
}

pub enum WorkerMode {
    Managed(ManagedWorker),
    Direct,
}

pub struct WorkerInput {
    file: File,
    length: u64,
}

impl WorkerInput {
    pub fn file(&self) -> &File {
        &self.file
    }

    pub fn length(&self) -> u64 {
        self.length
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    #[error("this host cannot enforce the worker requirements")]
    Unsupported,
    #[error("worker limits must be nonzero and representable")]
    InvalidLimits,
    #[error("worker input must be a regular file with the required access mode")]
    InvalidInput,
    #[error("worker setup protocol mismatch")]
    Protocol,
    #[error("applying worker confinement: {0}")]
    System(#[from] io::Error),
    #[error("the child exited before acknowledging confinement")]
    BeforeReady,
}

const VERSION: u8 = 1;
const MAGIC: [u8; 4] = [b'B', b'R', b'W', VERSION];
const PREFIX_LEN: usize = 9;

impl SetupError {
    fn prefix<T>(magic: [u8; 4], result: &Result<T, Self>) -> [u8; PREFIX_LEN] {
        let (kind, errno) = match result {
            Ok(_) => (0, 0),
            Err(Self::Unsupported) => (1, 0),
            Err(Self::InvalidLimits) => (2, 0),
            Err(Self::InvalidInput) => (3, 0),
            Err(Self::System(error)) => (4, error.raw_os_error().unwrap_or(0)),
            Err(_) => (5, 0),
        };
        let mut prefix = [0; PREFIX_LEN];
        prefix[..4].copy_from_slice(&magic);
        prefix[4] = kind;
        prefix[5..].copy_from_slice(&errno.to_be_bytes());
        prefix
    }

    fn check_prefix(magic: [u8; 4], prefix: [u8; PREFIX_LEN]) -> Result<(), Self> {
        let [a, b, c, version, kind, e0, e1, e2, e3] = prefix;
        if [a, b, c, version] != magic {
            return Err(Self::Protocol);
        }
        match (kind, i32::from_be_bytes([e0, e1, e2, e3])) {
            (0, 0) => Ok(()),
            (1, 0) => Err(Self::Unsupported),
            (2, 0) => Err(Self::InvalidLimits),
            (3, 0) => Err(Self::InvalidInput),
            (4, 0) => Err(Self::System(io::Error::other("worker setup failed"))),
            (4, errno @ 1..) => Err(Self::System(io::Error::from_raw_os_error(errno))),
            _ => Err(Self::Protocol),
        }
    }
}

fn input_length(file: &File, read_only: bool) -> Result<u64, SetupError> {
    let stat = fstat(file).map_err(io::Error::from)?;
    let flags = fcntl_getfl(file).map_err(io::Error::from)?;
    #[cfg(target_os = "linux")]
    if flags.contains(OFlags::PATH) {
        return Err(SetupError::InvalidInput);
    }
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || (read_only && flags.intersection(OFlags::ACCMODE) != OFlags::RDONLY)
        || flags.intersection(OFlags::ACCMODE) == OFlags::WRONLY
    {
        return Err(SetupError::InvalidInput);
    }
    u64::try_from(stat.st_size).map_err(|_| SetupError::InvalidInput)
}

/// Applies confinement in the single-threaded worker before any input is read.
/// Managed callers receive a setup prefix before the worker starts writing output.
///
/// # Safety
///
/// Call only once during single-threaded startup of the cooperating executable.
/// The process must have valid standard descriptors and no other owner of stdin.
/// There must be no live owners or borrows of descriptors above stderr,
/// including in native libraries, and no signal handlers that touch descriptors
/// during setup. The platform can take ownership of stdin, close all extra
/// descriptors, and lower process-wide limits. The caller must exit on error
/// before reading any untrusted input.
#[allow(unsafe_code)]
pub unsafe fn enter_worker(
    mode: WorkerMode,
    limits: WorkerLimits,
) -> Result<WorkerInput, SetupError> {
    use std::io::Write as _;

    let result = match mode {
        WorkerMode::Managed(ManagedWorker(requested)) if requested != limits => {
            Err(SetupError::InvalidLimits)
        }
        _ => limits.validate().and_then(|()| {
            // SAFETY: descriptor ownership and process startup are the caller's contract.
            unsafe { platform::enter(limits, matches!(mode, WorkerMode::Managed(_))) }
        }),
    };
    if matches!(mode, WorkerMode::Managed(_)) {
        let mut output = io::stdout().lock();
        output.write_all(&SetupError::prefix(MAGIC, &result))?;
        output.flush()?;
    }
    result
}
