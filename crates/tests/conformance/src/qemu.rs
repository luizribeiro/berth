//! QEMU as roost starts it: state written by `roost_hostfx`, processes started by `roost-launch`.

mod cases;
mod host;
mod monitor;
mod process;

use std::{
    cell::Cell,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, anyhow, bail};
use roost_backend_qemu::{QemuArgv, QemuEndpoint, QemuFacts, QemuLower, QemuTranslate};
use roost_caps::{Cap, PlatformFacts};
use roost_hostfx::{find_volume, read_start};
use roost_lower::{LaunchPlan, Lower, LowerInput, RuntimeView, SocketFile, native_plan, props};
use roost_privd_proto::{
    BundleProgram, CoreRequest, LaunchResourceKind, PoolId, StorageRequest, VolumeFormat,
};
use roost_spec::{GuestAbi, ResolvedVmSpec};
use roost_translate::{EndpointInfo, InProcess, campaign::Campaign};
use roost_types::{
    Arch, Epoch, ImageFormat, Incarnation, Millis, Name, PciAddr, Sha256, UnixMillis, VmId,
};
use roost_vmm_proto::Hosting;

pub use self::{cases::catalogue, process::Running};
use self::{host::Host, process::Process};
use crate::{
    bench::{Bench, Disk, GUEST_ARCH, Shape, World},
    guest,
    namespace::namespace,
};

thread_local! {
    static TRANSCRIPT: Cell<Option<PathBuf>> = const { Cell::new(None) };
}

/// Writes down what the endpoint and the next VMM of this thread say to each other.
pub fn record(path: PathBuf) {
    TRANSCRIPT.set(Some(path));
}

pub struct QemuBench {
    host: Rc<Host>,
    vm: VmId,
    plan: LaunchPlan<QemuArgv>,
    facts: PlatformFacts<QemuFacts>,
    last: Option<Incarnation>,
    /// Whether the next VMM finds no space for its first disk.
    full: bool,
}

/// Moves a disk to a file system of its own, and fills that.
const FULL_POOL: &str = r#"
set -e
mount -t tmpfs -o size=4M none "$1"
cp "$2" "$1/disk"
mount --bind "$1/disk" "$2"
cat /dev/zero >"$1/ballast" 2>/dev/null || true
shift 2
exec "$@"
"#;

fn lower(
    spec: &ResolvedVmSpec,
    facts: &PlatformFacts<QemuFacts>,
) -> anyhow::Result<LaunchPlan<QemuArgv>> {
    QemuLower::lower(&LowerInput { spec, facts })
        .map_err(|rejections| anyhow!("rejected: {rejections}"))
}

fn address(abi: &GuestAbi, slot: &str) -> anyhow::Result<PciAddr> {
    let device = abi.pci.iter().find(|device| device.slot.as_str() == slot);
    Ok(device.with_context(|| format!("no device {slot}"))?.addr)
}

fn now() -> UnixMillis {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let millis = now.unwrap_or_default().as_millis();
    UnixMillis(millis.try_into().unwrap_or_default())
}

impl QemuBench {
    fn new_vm() -> anyhow::Result<VmId> {
        let mut random = [0; 10];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        Ok(VmId::new(now(), random))
    }

    fn on(host: Host, shape: &Shape) -> anyhow::Result<Self> {
        let facts = host.facts()?;
        Self::made_for(host, shape, facts)
    }

    /// `facts` can say more than the host has, as if that had been there when the VM was made.
    fn made_for(
        host: Host,
        shape: &Shape,
        facts: PlatformFacts<QemuFacts>,
    ) -> anyhow::Result<Self> {
        let vm = Self::new_vm()?;
        let pool = PoolId(Name::default_storage());
        host.ask(StorageRequest::PutPool {
            pool: pool.clone(),
            path: None,
        })?;
        host.ask(CoreRequest::AllocateUid { vm })?;

        // The guest has to know where its devices are, and the image does not move them.
        let offer = QemuLower::offer(&facts);
        let resolve = |image| shape.resolve(vm, image, &offer);
        let abi = lower(&resolve(Sha256::of(b"")), &facts)?.abi;
        let bridge = address(&abi, "port-2")?;
        let image = guest::image(address(&abi, "pvpanic")?, bridge);
        let mut digest = Sha256::of(b"");
        for disk in &shape.disks {
            match disk {
                Disk::Guest(format) => digest = host.admit(&pool, &image, *format)?,
                Disk::Stranger => {
                    host.admit(&pool, &guest::stranger(), ImageFormat::Raw)?;
                }
                Disk::Blank | Disk::ReadOnly => {}
            }
        }
        let spec = resolve(digest);
        host.create_volumes(&pool, &spec)?;

        let plan = lower(&spec, &facts)?;
        let mut context = props::context(&spec);
        context.runtime = host.bundle().id();
        let launch = Box::new(plan.render(&context)?);
        host.ask(CoreRequest::Apply {
            launch,
            autostart: None,
        })?;
        Ok(Self {
            host: Rc::new(host),
            vm,
            plan,
            facts,
            last: None,
            full: false,
        })
    }

    pub fn program(&self, program: BundleProgram) -> anyhow::Result<&Path> {
        self.host.program(program)
    }

    pub fn socket(&self, socket: SocketFile) -> PathBuf {
        self.host.paths().vm_socket(&self.vm, socket)
    }

    pub fn port_use(&self) -> PathBuf {
        self.host.paths().vm_port_use(&self.vm)
    }

    pub fn launcher(&self, role: &str) -> anyhow::Result<Command> {
        self.host.launcher(role, &self.vm)
    }

    fn overlay(&self) -> anyhow::Result<PathBuf> {
        let kinds = self.plan.resources.iter().map(|resource| &resource.kind);
        let volume = kinds.into_iter().find_map(|kind| match kind {
            LaunchResourceKind::Volume {
                volume,
                format: VolumeFormat::Overlay { .. },
                ..
            } => Some(volume),
            _ => None,
        });
        let volume = volume.context("no overlay")?;
        let found = find_volume(self.host.paths(), volume)?;
        Ok(found.context("the overlay is gone")?.0)
    }

    fn full_pool(&self) -> PathBuf {
        self.host.directory().join("full")
    }

    fn vmm(&self) -> anyhow::Result<Command> {
        let launcher = self.launcher("vmm")?;
        if !self.full {
            return Ok(launcher);
        }
        let (pool, overlay) = (self.full_pool(), self.overlay()?);
        fs::create_dir_all(&pool)?;
        let args = [pool.as_os_str(), overlay.as_os_str()];
        Ok(namespace(&["--mount"], FULL_POOL, &args, &launcher))
    }

    fn refused(&self) -> anyhow::Result<(Option<i32>, String)> {
        let mut launcher = self.launcher("vmm")?;
        let mut launcher = self.host.logged(&mut launcher)?.spawn()?;
        let start = Instant::now();
        while launcher.try_wait()?.is_none() && start.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(20));
        }
        // It became a VMM if it still runs, and that would wait for ever.
        launcher.kill()?;
        let code = launcher.wait()?.code();
        Ok((code, fs::read_to_string(self.host.log())?))
    }
}

impl Bench for QemuBench {
    type T = QemuTranslate;
    type W = Process;

    const ARCH: Arch = GUEST_ARCH;
    const HOST_OS: &'static str = "linux";

    const SHOWN_ELSEWHERE: &'static [(Cap, &'static str)] = &[
        (
            Cap::VsockChannel,
            "`just e2e console` has a guest with a driver",
        ),
        (
            Cap::CpuWeight,
            "`just e2e cpu_weight` has units of systemd, and guests that need all of a CPU",
        ),
    ];

    fn facts() -> anyhow::Result<PlatformFacts<QemuFacts>> {
        Host::new()?.facts()
    }

    fn new(shape: &Shape) -> anyhow::Result<Self> {
        Self::on(Host::new()?, shape)
    }

    fn abi(&self) -> &GuestAbi {
        &self.plan.abi
    }

    fn start(&mut self) -> anyhow::Result<Campaign<QemuTranslate, Process>> {
        let (host, vm) = (&self.host, self.vm);
        let paths = host.paths();
        // The proxy knows the VM only from this file.
        let launch = roost_hostfx::current_launch(paths, &vm)?.context("nothing was applied")?;
        let plan = native_plan::<QemuLower>(&launch)?;
        let net = match &launch.net {
            Some(_) => {
                let mut launcher = self.launcher("net")?;
                Some(Running::start(host.logged(&mut launcher)?)?)
            }
            None => None,
        };
        let transcript = TRANSCRIPT.take().map(File::create).transpose()?;
        let mut vmm = self.vmm()?;
        let mut world = Process::start(host, vm, host.logged(&mut vmm)?, net, transcript)?;
        let start = loop {
            match read_start(paths, &vm)? {
                Some(start) if Some(start.incarnation) != self.last => break start,
                _ if world.has_ended()? => {
                    bail!("the launcher ended early:\n{}", world.output())
                }
                _ => std::thread::sleep(Duration::from_millis(2)),
            }
        };
        self.last = Some(start.incarnation);
        let runtime = RuntimeView {
            vm,
            generation: start.generation,
            incarnation: start.incarnation,
            epoch: Epoch(now().0),
        };
        let info = EndpointInfo {
            name: "conformance".into(),
            hosting: Hosting::InProcess,
        };
        let endpoint = QemuEndpoint::new(&plan, &runtime, info, []);
        let machine = InProcess::new(Millis(0), endpoint, world);
        Ok(Campaign::new(machine, &QemuLower::declared(&self.facts)))
    }
}
