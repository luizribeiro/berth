#![allow(clippy::unwrap_used)]

#[cfg(all(
    target_os = "linux",
    target_pointer_width = "64",
    target_endian = "little",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod native {
    use std::{
        fs::{self, File},
        future::Future,
        io::{self, Read as _, Write as _},
        num::{NonZeroU32, NonZeroU64, NonZeroUsize},
        os::unix::{fs::FileExt as _, process::ExitStatusExt as _},
        path::Path,
        time::Duration,
    };

    use libtest_mimic::Trial;
    use roost_sandbox::{
        InterpreterLimits, MemoryLimit, Requirements, RunError, Sandbox, SetupError, WorkerCommand,
        WorkerLimits, WorkerMode, WorkerRun, enter_worker,
    };

    const SHORT: Duration = Duration::from_millis(350);
    const BACKPRESSURE: Duration = Duration::from_secs(2);
    const LONG: Duration = Duration::from_secs(10);
    const DATA: &[u8] = b"alpha|bravo\n";
    const LIMITS: WorkerLimits = WorkerLimits {
        cpu_seconds: 3,
        memory: MemoryLimit::DataBytes(64 << 20),
        interpreter: None,
    };

    fn limits(kind: &str) -> WorkerLimits {
        let cpu_seconds = match kind {
            "cpu" => 1,
            "overflow" => 30,
            _ => LIMITS.cpu_seconds,
        };
        WorkerLimits {
            cpu_seconds,
            ..LIMITS
        }
    }

    pub fn child() {
        let mut args = std::env::args_os().skip(2);
        let kind = args.next().unwrap().into_string().unwrap();
        let path = args.next().unwrap();
        let config = args.next().unwrap().into_string().unwrap();
        assert!(args.next().is_none());
        assert!(std::env::vars_os().next().is_none());
        assert_eq!(std::env::current_dir().unwrap(), Path::new("/"));
        if kind == "before-ready" {
            std::process::exit(12);
        }
        if kind == "slow-setup" {
            std::thread::sleep(LONG * 2);
        }
        let pid = std::process::id();
        let config = config.strip_prefix("--sandbox-worker=").unwrap();
        let managed = config.parse().unwrap();
        // SAFETY: the fixture owns this single-threaded entry point and its descriptors.
        #[allow(unsafe_code)]
        let input = unsafe { enter_worker(WorkerMode::Managed(managed), limits(&kind)) };
        let input = input.unwrap_or_else(|_| std::process::exit(11));
        let mut stdout = io::stdout().lock();
        match kind.as_str() {
            "io" => {
                let mut pos = [0; 5];
                let mut seq = [0; 6];
                input.file().read_exact_at(&mut pos, 6).unwrap();
                input.file().read_exact(&mut seq).unwrap();
                assert_eq!(&pos, b"bravo");
                assert_eq!(&seq, b"alpha|");
                assert_eq!(input.length(), DATA.len() as u64);
                assert_eq!(
                    rustix::fs::fstat(input.file()).unwrap().st_size,
                    DATA.len() as i64
                );
                denied(File::open(&path).err().unwrap());
                denied(fs::metadata(&path).err().unwrap());
                denied(rustix::io::dup(input.file()).unwrap_err().into());
                denied(input.file().set_len(0).unwrap_err());
                denied(input.file().write_at(b"!", 0).unwrap_err());
                assert_denials_and_allocation();
                stdout.write_all(DATA).unwrap();
            }
            "overflow" => {
                writeln!(stdout, "{pid}").unwrap();
                stdout.write_all(&[b'x'; 64]).unwrap();
                stdout.flush().unwrap();
                loop {
                    std::hint::spin_loop();
                }
            }
            "backpressure" => loop {
                stdout.write_all(&[b'x'; 16 << 10]).unwrap();
            },
            "idle" => {
                writeln!(stdout, "{pid}").unwrap();
                loop {
                    std::hint::spin_loop();
                }
            }
            "cpu" => loop {
                std::hint::spin_loop();
            },
            _ => panic!("unexpected worker fixture mode"),
        }
        stdout.flush().unwrap();
    }

    fn denied(error: io::Error) {
        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
    }

    fn assert_denials_and_allocation() {
        // SAFETY: these calls have no borrowed buffers. clone3 has no arguments
        // and cannot create a child. Both mappings are private and anonymous.
        #[allow(unsafe_code)]
        unsafe {
            assert_eq!(
                libc::syscall(libc::SYS_clone3, std::ptr::null::<()>(), 0),
                -1
            );
            denied(io::Error::last_os_error());
            assert_eq!(libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0), -1);
            denied(io::Error::last_os_error());
            let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
            let protection = libc::PROT_READ | libc::PROT_WRITE;
            let small = libc::mmap(std::ptr::null_mut(), 4096, protection, flags, -1, 0);
            assert_ne!(small, libc::MAP_FAILED);
            assert_eq!(libc::munmap(small, 4096), 0);
            let large = libc::mmap(std::ptr::null_mut(), 128 << 20, protection, flags, -1, 0);
            assert_eq!(large, libc::MAP_FAILED);
            assert_eq!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::ENOMEM)
            );
        }
    }

    struct Case {
        file: tempfile::NamedTempFile,
        sandbox: Sandbox,
    }

    impl Case {
        fn new() -> Self {
            let mut file = tempfile::NamedTempFile::new().unwrap();
            file.write_all(DATA).unwrap();
            Self {
                file,
                sandbox: Sandbox::new(NonZeroUsize::MIN),
            }
        }

        fn command(&self, kind: &str) -> WorkerCommand {
            WorkerCommand::new(
                std::env::current_exe().unwrap(),
                [
                    std::ffi::OsStr::new("--worker-fixture"),
                    std::ffi::OsStr::new(kind),
                    self.file.path().as_os_str(),
                ],
            )
            .unwrap()
        }

        async fn start(
            &self,
            kind: &str,
            wall_time: Duration,
            max_stdout: u64,
        ) -> Result<WorkerRun, RunError> {
            self.sandbox
                .start(
                    &self.command(kind),
                    File::open(self.file.path()).unwrap(),
                    Requirements {
                        worker: limits(kind),
                        wall_time,
                        max_stdout,
                    },
                )
                .await
        }
    }

    async fn output(run: &mut WorkerRun) -> Vec<u8> {
        let mut output = Vec::new();
        let mut buffer = [0; 32];
        loop {
            let read = run.read(&mut buffer).await.unwrap();
            if read == 0 {
                return output;
            }
            output.extend_from_slice(&buffer[..read]);
        }
    }

    async fn read_pid(run: &mut WorkerRun) -> u32 {
        let mut line = Vec::new();
        loop {
            let mut byte = [0];
            assert_eq!(run.read(&mut byte).await.unwrap(), 1);
            if byte[0] == b'\n' {
                return std::str::from_utf8(&line).unwrap().parse().unwrap();
            }
            line.push(byte[0]);
            assert!(line.len() <= 10);
        }
    }

    async fn resources_and_exact_eof() {
        let case = Case::new();
        let mut run = case.start("io", LONG, DATA.len() as u64).await.unwrap();
        assert_eq!(output(&mut run).await, DATA);
        assert!(run.finish().await.unwrap().success());
        assert_eq!(fs::read(case.file.path()).unwrap(), DATA);
    }

    async fn overflow_refuses_and_reaps() {
        let case = Case::new();
        let mut run = case.start("overflow", LONG, 16).await.unwrap();
        let pid = read_pid(&mut run).await;
        let mut buffer = [0; 8];
        loop {
            match run.read(&mut buffer).await {
                Ok(count) => assert!(count > 0),
                Err(RunError::OutputLimit) => break,
                Err(error) => panic!("unexpected overflow result: {error}"),
            }
        }
        assert!(run.read(&mut buffer).await.is_err());
        let replacement = case.start("overflow", BACKPRESSURE, 4).await.unwrap();
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
        replacement.cancel_and_wait().await.unwrap();
    }

    async fn deadline_with_backpressure() {
        let case = Case::new();
        let mut run = case
            .start("backpressure", BACKPRESSURE, 1 << 20)
            .await
            .unwrap();
        tokio::time::sleep(BACKPRESSURE + SHORT).await;
        assert!(matches!(
            run.read(&mut [0; 16]).await,
            Err(RunError::Timeout)
        ));
        let replacement = case.start("overflow", LONG, 4).await.unwrap();
        replacement.cancel_and_wait().await.unwrap();
        run.cancel_and_wait().await.unwrap();
    }

    async fn cancelled_and_dropped_runs_reap() {
        let case = Case::new();
        let mut first = case.start("idle", LONG, 20).await.unwrap();
        let pid = read_pid(&mut first).await;
        assert!(matches!(
            case.start("overflow", SHORT, 4).await,
            Err(RunError::Timeout)
        ));
        first.cancel_and_wait().await.unwrap();
        assert!(!Path::new(&format!("/proc/{pid}")).exists());

        let mut second = case.start("idle", LONG, 20).await.unwrap();
        let pid = read_pid(&mut second).await;
        drop(second);
        let third = case.start("overflow", LONG, 4).await.unwrap();
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
        third.cancel_and_wait().await.unwrap();
    }

    async fn cpu_limit_kills_worker() {
        let case = Case::new();
        let mut run = case.start("cpu", LONG, 0).await.unwrap();
        assert_eq!(run.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(run.finish().await.unwrap().signal(), Some(libc::SIGKILL));
    }

    async fn setup_failures_are_distinct() {
        let case = Case::new();
        assert!(matches!(
            case.start("before-ready", LONG, 0).await,
            Err(RunError::Setup(SetupError::BeforeReady))
        ));
        assert!(matches!(
            case.start("slow-setup", SHORT, 0).await,
            Err(RunError::Timeout)
        ));
        let command = case.command("io");
        let limits = Requirements {
            worker: LIMITS,
            wall_time: LONG,
            max_stdout: 0,
        };
        assert!(matches!(
            case.sandbox
                .start(&command, case.file.reopen().unwrap(), limits)
                .await,
            Err(RunError::Setup(SetupError::InvalidInput))
        ));

        let wrong = Requirements {
            worker: WorkerLimits {
                cpu_seconds: 1,
                ..LIMITS
            },
            ..limits
        };
        let input = File::open(case.file.path()).unwrap();
        assert!(matches!(
            case.sandbox.start(&command, input, wrong).await,
            Err(RunError::Setup(SetupError::InvalidLimits))
        ));
        let infinity = Requirements {
            worker: WorkerLimits {
                cpu_seconds: u64::MAX,
                ..LIMITS
            },
            ..limits
        };
        let input = File::open(case.file.path()).unwrap();
        assert!(matches!(
            case.sandbox.start(&command, input, infinity).await,
            Err(RunError::Setup(SetupError::InvalidLimits))
        ));
        let wrong = Requirements {
            worker: WorkerLimits {
                memory: MemoryLimit::AddressSpaceHeadroom(64 << 20),
                ..LIMITS
            },
            ..limits
        };
        let input = File::open(case.file.path()).unwrap();
        assert!(matches!(
            case.sandbox.start(&command, input, wrong).await,
            Err(RunError::Setup(SetupError::Unsupported))
        ));
    }

    async fn interpreter_limits_are_refused_before_launch() {
        let case = Case::new();
        let requirements = Requirements {
            worker: WorkerLimits {
                interpreter: Some(InterpreterLimits {
                    linear_memory_pages: NonZeroU32::new(256).unwrap(),
                    fuel: NonZeroU64::new(128).unwrap(),
                }),
                ..LIMITS
            },
            wall_time: LONG,
            max_stdout: 0,
        };
        // Launching this fixture would give BeforeReady.
        let command = case.command("before-ready");
        let input = File::open(case.file.path()).unwrap();
        assert!(matches!(
            case.sandbox.start(&command, input, requirements).await,
            Err(RunError::Setup(SetupError::Unsupported))
        ));
    }

    fn trial<F: Future<Output = ()>>(
        name: &str,
        body: impl FnOnce() -> F + Send + 'static,
    ) -> Trial {
        Trial::test(name, move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(body());
            Ok(())
        })
    }

    pub fn tests() -> Vec<Trial> {
        vec![
            trial("resources_and_exact_eof", resources_and_exact_eof),
            trial("overflow_refuses_and_reaps", overflow_refuses_and_reaps),
            trial("deadline_with_backpressure", deadline_with_backpressure),
            trial(
                "cancelled_and_dropped_runs_reap",
                cancelled_and_dropped_runs_reap,
            ),
            trial("cpu_limit_kills_worker", cpu_limit_kills_worker),
            trial("setup_failures_are_distinct", setup_failures_are_distinct),
            trial(
                "interpreter_limits_are_refused_before_launch",
                interpreter_limits_are_refused_before_launch,
            ),
        ]
    }
}

#[cfg(not(all(
    target_os = "linux",
    target_pointer_width = "64",
    target_endian = "little",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
mod native {
    use std::{num::NonZeroUsize, time::Duration};

    use libtest_mimic::{Failed, Trial};
    use roost_sandbox::{
        MemoryLimit, Requirements, RunError, Sandbox, SetupError, WorkerCommand, WorkerLimits,
    };

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub use super::darwin::child;

    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    pub fn child() {
        panic!("unsupported hosts must refuse before launch");
    }

    fn unimplemented_host_refuses() -> Result<(), Failed> {
        let command = WorkerCommand::new(std::env::current_exe()?, ["--worker-fixture"])?;
        let sandbox = Sandbox::new(NonZeroUsize::MIN);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let policies = [
            MemoryLimit::DataBytes(64 << 20),
            MemoryLimit::AddressSpaceHeadroom(16 << 20),
        ];
        for memory in policies {
            let requirements = Requirements {
                worker: WorkerLimits {
                    cpu_seconds: 1,
                    memory,
                    interpreter: None,
                },
                wall_time: Duration::from_secs(1),
                max_stdout: 1,
            };
            let input = tempfile::tempfile()?;
            assert!(matches!(
                runtime.block_on(sandbox.start(&command, input, requirements)),
                Err(RunError::Setup(SetupError::Unsupported))
            ));
        }
        Ok(())
    }

    pub fn tests() -> Vec<Trial> {
        Vec::from([
            Trial::test("unimplemented_host_refuses", unimplemented_host_refuses),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Trial::test(
                "interpreter_needs_a_verified_kernel",
                super::darwin::interpreter_needs_a_verified_kernel,
            ),
        ])
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod darwin {
    use std::{
        fs::File,
        io::{self, Read as _, Write as _},
        num::{NonZeroU32, NonZeroU64, NonZeroUsize},
        process::{Command, exit},
        time::Duration,
    };

    use libtest_mimic::Failed;
    use roost_sandbox::{
        InterpreterLimits, MemoryLimit, Requirements, RunError, Sandbox, SetupError, WorkerCommand,
        WorkerLimits, WorkerMode, WorkerRun, enter_interpreted, enter_worker,
    };

    const DATA: &[u8] = b"alpha|bravo\n";
    const LIMITS: WorkerLimits = WorkerLimits {
        cpu_seconds: 3,
        memory: MemoryLimit::AddressSpaceHeadroom(128 << 20),
        interpreter: Some(InterpreterLimits {
            linear_memory_pages: NonZeroU32::new(256).unwrap(),
            fuel: NonZeroU64::new(128).unwrap(),
        }),
    };

    pub fn child() {
        let mut args = std::env::args().skip(2);
        let kind = args.next().unwrap();
        let config = args.next().unwrap();
        assert!(args.next().is_none());
        let config = config.strip_prefix("--sandbox-worker=").unwrap();
        let managed = config.parse().unwrap();
        if kind == "native-entry" {
            let native = WorkerLimits {
                interpreter: None,
                ..LIMITS
            };
            for (mode, limits) in [
                (WorkerMode::Direct, native),
                (WorkerMode::Direct, LIMITS),
                (WorkerMode::Managed(managed), LIMITS),
            ] {
                // SAFETY: the fixture is single-threaded and exits unless setup is refused.
                #[allow(unsafe_code)]
                let entered = unsafe { enter_worker(mode, limits) };
                assert!(matches!(entered, Err(SetupError::Unsupported)));
            }
            return;
        }
        // SAFETY: the fixture owns this single-threaded entry point and its descriptors.
        #[allow(unsafe_code)]
        let entered = unsafe {
            enter_interpreted(managed, LIMITS, || {
                let opened = File::open("/dev/null");
                assert_eq!(opened.err().unwrap().raw_os_error(), Some(libc::EMFILE));
                if kind == "prepare-refused" {
                    return Err(SetupError::InvalidInput);
                }
                Ok(())
            })
        };
        let (input, ()) = entered.unwrap_or_else(|_| exit(11));
        if kind == "cpu" {
            loop {
                std::hint::spin_loop();
            }
        }
        let protection = libc::PROT_READ | libc::PROT_WRITE;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANON;
        // SAFETY: the private anonymous mapping is never accessed.
        #[allow(unsafe_code)]
        let large =
            unsafe { libc::mmap(std::ptr::null_mut(), 256 << 20, protection, flags, -1, 0) };
        assert_eq!(large, libc::MAP_FAILED);
        let mut data = [0; DATA.len()];
        input.file().read_exact(&mut data).unwrap();
        let mut stdout = io::stdout().lock();
        stdout.write_all(&data).unwrap();
        stdout.flush().unwrap();
    }

    async fn start(kind: &str) -> Result<WorkerRun, RunError> {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(DATA).unwrap();
        let program = std::env::current_exe().unwrap();
        let command = WorkerCommand::new(program, ["--worker-fixture", kind])?;
        let requirements = Requirements {
            worker: LIMITS,
            wall_time: Duration::from_secs(10),
            max_stdout: DATA.len() as u64,
        };
        let input = File::open(file.path()).unwrap();
        let sandbox = Sandbox::new(NonZeroUsize::MIN);
        sandbox.start(&command, input, requirements).await
    }

    async fn worker_is_limited() {
        use std::os::unix::process::ExitStatusExt as _;

        let mut cpu = start("cpu").await.unwrap();
        assert_eq!(cpu.read(&mut [0]).await.unwrap(), 0);
        let signal = cpu.finish().await.unwrap().signal();
        assert!(
            matches!(signal, Some(libc::SIGXCPU | libc::SIGKILL)),
            "{signal:?}"
        );

        assert!(matches!(
            start("prepare-refused").await,
            Err(RunError::Setup(SetupError::InvalidInput))
        ));
        let mut run = start("io").await.unwrap();
        let mut output = Vec::new();
        let mut buffer = [0; 32];
        loop {
            let read = run.read(&mut buffer).await.unwrap();
            if read == 0 {
                break;
            }
            output.extend_from_slice(&buffer[..read]);
        }
        assert_eq!(output, DATA);
        assert!(run.finish().await.unwrap().success());
    }

    pub fn interpreter_needs_a_verified_kernel() -> Result<(), Failed> {
        let uname = Command::new("/usr/bin/uname").arg("-r").output()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            assert!(matches!(
                start("native-entry").await,
                Err(RunError::Setup(SetupError::Unsupported))
            ));
            if uname.stdout.starts_with(b"27.") {
                worker_is_limited().await;
            } else {
                assert!(matches!(
                    start("io").await,
                    Err(RunError::Setup(SetupError::Unsupported))
                ));
            }
        });
        Ok(())
    }
}

fn main() {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--worker-fixture")) {
        native::child();
        return;
    }
    libtest_mimic::run(&libtest_mimic::Arguments::from_args(), native::tests()).exit();
}
