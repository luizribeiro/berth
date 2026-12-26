use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
};

use anyhow::{Context, anyhow, bail, ensure};
use berth_backend_qemu::{QemuFacts, QemuLower};
use berth_caps::{CpuFacts, HostFacts, PlatformFacts};
use berth_hostfx::{Bundle, Executor, MemoryUnits, Paths, prepare_user};
use berth_lower::Lower;
use berth_privd_proto::{
    AdmitImage, BundleProgram, CoreRequest, HostMode, HostReply, HostRequest, PoolId,
    StorageRequest, VolumeOp,
};
use berth_spec::ResolvedVmSpec;
use berth_types::{ImageFormat, Name, Sha256, VmId};
use tempfile::TempDir;

const PREFIX: &str = "berth-test-";

/// An instance of berth without a daemon, in directories of its own.
pub struct Host {
    executor: Executor<MemoryUnits>,
    log: PathBuf,
    state: TempDir,
    _runtime: Option<TempDir>,
}

fn temporary() -> tempfile::Builder<'static, 'static> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(PREFIX);
    builder
}

fn required(name: &str) -> anyhow::Result<PathBuf> {
    let value = std::env::var_os(name).with_context(|| format!("{name} is not set"))?;
    Ok(value.into())
}

impl Host {
    pub fn new() -> anyhow::Result<Self> {
        let state = temporary().tempdir()?;
        // Socket paths must be short, and a temporary directory need not be.
        let runtime = temporary().tempdir_in(required("XDG_RUNTIME_DIR")?)?;
        let env: BTreeMap<String, String> = [
            ("XDG_STATE_HOME", state.path()),
            ("XDG_RUNTIME_DIR", runtime.path()),
        ]
        .map(|(name, path)| (name.to_owned(), path.display().to_string()))
        .into();
        let instance = "t".parse()?;
        let paths = Paths::new(HostMode::User, Some(&instance), &env)?;
        prepare_user(&paths)?;
        Self::with(paths, state, Some(runtime))
    }

    /// Only for a namespace where this is root and `/var/lib` and `/run` are empty.
    pub fn in_system_mode() -> anyhow::Result<Self> {
        let paths = Paths::new(HostMode::System, None, &BTreeMap::new())?;
        fs::create_dir_all(paths.daemon())?;
        Self::with(paths, temporary().tempdir()?, None)
    }

    fn with(paths: Paths, state: TempDir, runtime: Option<TempDir>) -> anyhow::Result<Self> {
        // A bundle in the Nix store would get a garbage collector root for every case.
        let bundle = state.path().join("bundle.toml");
        fs::copy(required("BERTH_BUNDLE")?, &bundle)?;
        let bundle = Bundle::load(&bundle)?;
        Ok(Self {
            executor: Executor::new(paths, bundle, MemoryUnits::default()),
            log: state.path().join("log"),
            state,
            _runtime: runtime,
        })
    }

    pub fn log(&self) -> &Path {
        &self.log
    }

    /// A directory that goes away with this host.
    pub fn directory(&self) -> &Path {
        self.state.path()
    }

    pub fn bundle(&self) -> &Bundle {
        self.executor.bundle()
    }

    pub fn paths(&self) -> &Paths {
        self.executor.paths()
    }

    pub fn ask(&self, request: impl Into<HostRequest>) -> anyhow::Result<HostReply> {
        let reply = self.executor.handle(request.into());
        reply.map_err(|refusal| anyhow!("the host refused: {}", refusal.message))
    }

    pub fn facts(&self) -> anyhow::Result<PlatformFacts<QemuFacts>> {
        static PROBE: OnceLock<Vec<u8>> = OnceLock::new();
        let HostReply::Facts(raw) = self.ask(CoreRequest::Facts)? else {
            bail!("these are not facts");
        };
        let probe = match PROBE.get() {
            Some(probe) => probe,
            None => PROBE.get_or_init({
                let probe = self.probe()?;
                || probe
            }),
        };
        let host = HostFacts {
            arch: raw.arch,
            kernel: raw.kernel,
            kvm: raw.kvm,
            virtual_machine: raw.virtual_machine,
            nesting: raw.nesting,
            weighs_cpus: raw.weighs_cpus,
            cpu: CpuFacts {
                vendor: raw.cpu_vendor,
                name: raw.cpu_name,
                features: raw.cpu_features,
                threads: raw.cpu_threads,
            },
            memory: raw.memory,
        };
        Ok(QemuLower::interpret(&host, probe)?)
    }

    pub fn program(&self, program: BundleProgram) -> anyhow::Result<&Path> {
        let path = self.bundle().program(program);
        path.with_context(|| format!("the bundle has no {program:?}"))
    }

    fn probe(&self) -> anyhow::Result<Vec<u8>> {
        let probe = QemuLower::PROBE.context("QEMU has no probe")?;
        let mut qemu = Command::new(self.program(probe.program)?)
            .args(probe.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = qemu.stdin.take().context("no way to ask QEMU")?;
        (&input).write_all(probe.input.as_bytes())?;
        let output = qemu.wait_with_output()?;
        ensure!(output.status.success(), "the probe failed");
        Ok(output.stdout)
    }

    pub fn admit(
        &self,
        pool: &PoolId,
        image: &[u8],
        format: ImageFormat,
    ) -> anyhow::Result<Sha256> {
        let raw = self.state.path().join("guest.raw");
        fs::write(&raw, image)?;
        let staging = self.paths().staging(pool);
        fs::create_dir_all(&staging)?;
        let staged: Name = "guest".parse()?;
        let target = staging.join(staged.as_str());
        match format {
            ImageFormat::Raw => fs::copy(&raw, &target).map(|_| ())?,
            ImageFormat::Qcow2 => {
                // berth takes such images, and QEMU reads them only if it was built with zstd.
                let status = Command::new("qemu-img")
                    .args(["convert", "-f", "raw", "-O", "qcow2"])
                    .args(["-c", "-o", "compression_type=zstd"])
                    .args([&raw, &target])
                    .status()?;
                ensure!(status.success(), "qemu-img failed");
            }
        }
        let sha256 = Sha256::of(&fs::read(&target)?);
        self.ask(StorageRequest::AdmitImage(AdmitImage {
            pool: pool.clone(),
            staged,
            sha256,
            format,
            virtual_size: image.len() as u64,
        }))?;
        Ok(sha256)
    }

    pub fn create_volumes(&self, pool: &PoolId, spec: &ResolvedVmSpec) -> anyhow::Result<()> {
        let vm = spec.vm;
        self.ask(VolumeOp::CreateNvram {
            id: spec.nvram,
            vm,
            pool: pool.clone(),
        })?;
        if let Some(id) = spec.seed {
            let (pool, iso) = (pool.clone(), vec![0; 64 << 10]);
            self.ask(VolumeOp::WriteSeed { id, vm, pool, iso })?;
        }
        for disk in &spec.disks {
            let (id, size, pool) = (disk.volume, disk.size, pool.clone());
            self.ask(match disk.base {
                Some((base, _)) => VolumeOp::CreateOverlay {
                    id,
                    vm,
                    pool,
                    base,
                    size,
                },
                None => VolumeOp::CreateBlank {
                    id,
                    vm: Some(vm),
                    pool,
                    size,
                },
            })?;
        }
        Ok(())
    }

    pub fn launcher(&self, role: &str, vm: &VmId) -> anyhow::Result<Command> {
        let mut command = Command::new(required("BERTH_BIN_DIR")?.join("berth-launch"));
        command
            .args(["--role", role, &vm.to_string()])
            .envs(self.paths().environment().iter().cloned());
        Ok(command)
    }

    /// `command` with nothing to read, and with what it prints in the log.
    pub fn logged<'a>(&self, command: &'a mut Command) -> anyhow::Result<&'a mut Command> {
        let log = File::options().create(true).append(true).open(&self.log)?;
        Ok(command
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log))
    }
}
