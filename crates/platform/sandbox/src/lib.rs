//! Run a trusted, cooperating executable on a single read-only regular file.
//!
//! The application chooses an immutable executable and constructs its arguments.
//! Its worker dispatch must call [`enter_worker`] or [`enter_interpreted`] before
//! reading or interpreting input. A successful run only establishes framing and
//! exit status. The caller still validates any output before using it.
//!
//! Linux accepts only native workers. Apple silicon Macs accept only a trusted
//! interpreter, because Darwin confinement is limited to rlimits, closed
//! descriptors and the interpreter's import table. Other hosts refuse both.

use std::{
    ffi::OsString,
    fs::File,
    io,
    num::{NonZeroU32, NonZeroU64},
    path::PathBuf,
    process::Command,
    str::FromStr,
    time::Duration,
};

pub use run::{RunError, Sandbox, WorkerRun};
use rustix::fs::{FileType, OFlags, fcntl_getfl, fstat};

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
    all(target_os = "macos", target_arch = "aarch64"),
    path = "darwin_interpreted.rs"
)]
#[cfg_attr(
    not(any(
        all(
            target_os = "linux",
            target_pointer_width = "64",
            target_endian = "little",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(target_os = "macos", target_arch = "aarch64")
    )),
    path = "unsupported.rs"
)]
mod platform;
mod run;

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

    fn command(&self, limits: WorkerLimits) -> io::Result<Command> {
        use std::process::Stdio;

        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .arg(format!("--sandbox-worker={}", limits.encode()))
            .env_clear()
            .current_dir("/")
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        platform::configure_launch(&mut command)?;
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

/// Limits the trusted interpreter enforces on its guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InterpreterLimits {
    pub linear_memory_pages: NonZeroU32,
    pub fuel: NonZeroU64,
}

/// Process limits, with the guest limits if the worker is a trusted interpreter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkerLimits {
    pub cpu_seconds: u64,
    pub memory: MemoryLimit,
    pub interpreter: Option<InterpreterLimits>,
}

impl WorkerLimits {
    fn check_bounds(self) -> Result<(), SetupError> {
        let (MemoryLimit::DataBytes(bytes) | MemoryLimit::AddressSpaceHeadroom(bytes)) =
            self.memory;
        if matches!(self.cpu_seconds, 0 | u64::MAX)
            || matches!(bytes, 0 | u64::MAX)
            || self.interpreter.is_some_and(|guest| {
                guest.linear_memory_pages.get() > 65_536 || guest.fuel.get() == u64::MAX
            })
        {
            return Err(SetupError::InvalidLimits);
        }
        Ok(())
    }

    fn validate(self) -> Result<(), SetupError> {
        self.check_bounds()?;
        platform::validate(self)
    }

    fn encode(self) -> String {
        let (kind, bytes) = match self.memory {
            MemoryLimit::DataBytes(bytes) => ("data", bytes),
            MemoryLimit::AddressSpaceHeadroom(bytes) => ("as-headroom", bytes),
        };
        let process = format!("{VERSION}:{}:{kind}:{bytes}", self.cpu_seconds);
        match self.interpreter {
            Some(guest) => format!("{process}:{}:{}", guest.linear_memory_pages, guest.fuel),
            None => process,
        }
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
        fn number<T: FromStr>(text: &str) -> Result<T, SetupError> {
            text.parse().map_err(|_| SetupError::InvalidLimits)
        }

        let fields = Vec::from_iter(text.split(':'));
        let (cpu, kind, bytes, interpreter) = match fields[..] {
            [VERSION, cpu, kind, bytes] => (cpu, kind, bytes, None),
            [VERSION, cpu, kind, bytes, pages, fuel] => (cpu, kind, bytes, Some((pages, fuel))),
            _ => return Err(SetupError::Protocol),
        };
        let memory: fn(u64) -> MemoryLimit = match kind {
            "data" => MemoryLimit::DataBytes,
            "as-headroom" => MemoryLimit::AddressSpaceHeadroom,
            _ => return Err(SetupError::Protocol),
        };
        let interpreter = match interpreter {
            Some((pages, fuel)) => Some(InterpreterLimits {
                linear_memory_pages: number(pages)?,
                fuel: number(fuel)?,
            }),
            None => None,
        };
        let limits = WorkerLimits {
            cpu_seconds: number(cpu)?,
            memory: memory(number(bytes)?),
            interpreter,
        };
        limits.check_bounds()?;
        Ok(Self(limits))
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

const VERSION: &str = "1";
const MAGIC: [u8; 4] = *b"BRW\x01";
const PREFIX_LEN: usize = 9;

impl SetupError {
    fn prefix<T>(result: &Result<T, Self>) -> [u8; PREFIX_LEN] {
        let (kind, errno) = match result {
            Ok(_) => (0, 0),
            Err(Self::Unsupported) => (1, 0),
            Err(Self::InvalidLimits) => (2, 0),
            Err(Self::InvalidInput) => (3, 0),
            Err(Self::System(error)) => (4, error.raw_os_error().unwrap_or(0)),
            Err(_) => (5, 0),
        };
        let mut prefix = [0; PREFIX_LEN];
        prefix[..4].copy_from_slice(&MAGIC);
        prefix[4] = kind;
        prefix[5..].copy_from_slice(&errno.to_be_bytes());
        prefix
    }

    fn check_prefix(prefix: [u8; PREFIX_LEN]) -> Result<(), Self> {
        let [a, b, c, version, kind, e0, e1, e2, e3] = prefix;
        if [a, b, c, version] != MAGIC {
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

/// Applies the requested limits after checking them against the compiled-in ones.
///
/// # Safety
///
/// The contract is that of [`enter_worker`].
#[allow(unsafe_code)]
unsafe fn enter(
    requested: Option<WorkerLimits>,
    limits: WorkerLimits,
    interpreted: bool,
) -> Result<WorkerInput, SetupError> {
    if requested.is_some_and(|requested| requested != limits) {
        return Err(SetupError::InvalidLimits);
    }
    if limits.interpreter.is_some() != interpreted {
        return Err(SetupError::Unsupported);
    }
    limits.validate()?;
    // SAFETY: descriptor ownership and process startup are the caller's contract.
    unsafe { platform::enter(limits, requested.is_some()) }
}

fn acknowledge<T>(result: Result<T, SetupError>) -> Result<T, SetupError> {
    use std::io::Write as _;

    let mut output = io::stdout().lock();
    output.write_all(&SetupError::prefix(&result))?;
    output.flush()?;
    result
}

/// Applies confinement in the single-threaded worker before any input is read.
/// Managed callers receive a setup prefix before the worker starts writing output.
/// Interpreter limits are refused, because only [`enter_interpreted`] can honor them.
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
    match mode {
        // SAFETY: the caller upholds the same contract.
        WorkerMode::Managed(ManagedWorker(requested)) => {
            acknowledge(unsafe { enter(Some(requested), limits, false) })
        }
        // SAFETY: the caller upholds the same contract.
        WorkerMode::Direct => unsafe { enter(None, limits, false) },
    }
}

/// Sets up the worker and acknowledges only after the trusted interpreter is ready.
///
/// `prepare` installs the guest limits and validates and instantiates the bundled module.
/// The input descriptor is withheld until it returns successfully. Native limits are refused.
///
/// # Safety
///
/// Call only once during trusted single-threaded process startup. The process must have
/// valid standard descriptors, no other owner of stdin, no live owners or borrows of
/// descriptors above stderr, and no signal handlers that use them. Setup may take stdin,
/// close inherited descriptors, and lower process-wide limits. `prepare` must honor
/// `limits` and must not read untrusted input. Exit on any setup error.
#[allow(unsafe_code)]
pub unsafe fn enter_interpreted<T>(
    managed: ManagedWorker,
    limits: WorkerLimits,
    prepare: impl FnOnce() -> Result<T, SetupError>,
) -> Result<(WorkerInput, T), SetupError> {
    // SAFETY: the caller owns the trusted bootstrap and descriptor table.
    let input = unsafe { enter(Some(managed.0), limits, true) };
    acknowledge(input.and_then(|input| Ok((input, prepare()?))))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NATIVE: &str = "1:5:data:67108864";
    const INTERPRETER: &str = "1:5:as-headroom:134217728:256:16000000";

    fn limits(spec: &str) -> WorkerLimits {
        spec.parse::<ManagedWorker>().unwrap().0
    }

    #[test]
    fn specs_round_trip_without_aliasing() {
        let native = WorkerLimits {
            cpu_seconds: 5,
            memory: MemoryLimit::DataBytes(64 << 20),
            interpreter: None,
        };
        let interpreter = WorkerLimits {
            memory: MemoryLimit::AddressSpaceHeadroom(128 << 20),
            interpreter: Some(InterpreterLimits {
                linear_memory_pages: NonZeroU32::new(256).unwrap(),
                fuel: NonZeroU64::new(16_000_000).unwrap(),
            }),
            ..native
        };
        assert_eq!(limits(NATIVE), native);
        assert_eq!(limits(INTERPRETER), interpreter);

        let specs = [
            NATIVE,
            "1:5:as-headroom:67108864",
            "1:5:data:67108864:256:16000000",
            "1:5:as-headroom:67108864:256:16000000",
            INTERPRETER,
        ];
        for (index, spec) in specs.iter().enumerate() {
            assert_eq!(limits(spec).encode(), *spec);
            for other in &specs[index + 1..] {
                assert_ne!(limits(spec), limits(other));
            }
        }
    }

    #[test]
    fn other_versions_kinds_and_field_counts_are_protocol_errors() {
        for spec in [
            "",
            "2:5:data:67108864",
            "01:5:data:67108864",
            "1:5:other:67108864",
            "1:5:67108864",
            "1:5:data:67108864:256",
            "2:5:data:67108864:256:16000000",
            "1:5:other:67108864:256:16000000",
            "1:5:67108864:256:16000000",
            "1:5:data:67108864:256:16000000:extra",
        ] {
            assert!(matches!(
                spec.parse::<ManagedWorker>(),
                Err(SetupError::Protocol)
            ));
        }
    }

    #[test]
    fn limits_must_be_numbers_within_bounds() {
        for spec in [
            "1:x:data:67108864",
            "1:0:data:67108864",
            "1:18446744073709551615:data:67108864",
            "1:5:data:",
            "1:5:data:0",
            "1:5:data:18446744073709551615",
            "1:5:data:18446744073709551616",
            "1:0:data:67108864:256:16000000",
            "1:5:data:67108864:0:16000000",
            "1:5:data:67108864:65537:16000000",
            "1:5:data:67108864:256:0",
            "1:5:data:67108864:256:18446744073709551615",
        ] {
            assert!(matches!(
                spec.parse::<ManagedWorker>(),
                Err(SetupError::InvalidLimits)
            ));
        }
        let zero = WorkerLimits {
            cpu_seconds: 0,
            ..limits(NATIVE)
        };
        assert!(matches!(zero.validate(), Err(SetupError::InvalidLimits)));
    }

    #[test]
    #[allow(unsafe_code)]
    fn an_entry_point_refuses_other_limits_and_the_other_kind() {
        let (native, interpreter) = (limits(NATIVE), limits(INTERPRETER));
        for (requested, expected, interpreted) in [
            (None, interpreter, false),
            (Some(interpreter), interpreter, false),
            (Some(native), native, true),
        ] {
            // SAFETY: the request is refused before the platform changes this process.
            let result = unsafe { enter(requested, expected, interpreted) };
            assert!(matches!(result, Err(SetupError::Unsupported)));
        }
        for (requested, expected) in [(native, interpreter), (interpreter, native)] {
            let interpreted = expected.interpreter.is_some();
            // SAFETY: the request is refused before the platform changes this process.
            let result = unsafe { enter(Some(requested), expected, interpreted) };
            assert!(matches!(result, Err(SetupError::InvalidLimits)));
        }
    }

    #[test]
    fn readiness_requires_the_exact_prefix() {
        let ready = SetupError::prefix(&Ok(()));
        assert_eq!(&ready[..4], b"BRW\x01");
        SetupError::check_prefix(ready).unwrap();
        let mut other = ready;
        other[2] = b'I';
        assert!(matches!(
            SetupError::check_prefix(other),
            Err(SetupError::Protocol)
        ));
        let refused = SetupError::prefix(&Err::<(), _>(SetupError::Unsupported));
        assert!(matches!(
            SetupError::check_prefix(refused),
            Err(SetupError::Unsupported)
        ));
    }
}
