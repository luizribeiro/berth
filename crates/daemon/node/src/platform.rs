use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    process::Stdio,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use berth_api::{CapacityOverride, Problem};
use berth_backend_fake::FakeLower;
use berth_backend_qemu::QemuLower;
use berth_backend_vz::VzLower;
use berth_caps::{CpuFacts, CpuLabel, HostFacts, Offer, PlatformFacts};
use berth_fleet_core::{Capacity, Machine};
use berth_lower::{LaunchContext, Lower, LowerInput, Probe};
use berth_ops::host_problem;
use berth_privd_proto::{
    BundleProgram, CoreRequest, HostReply, HostRequest, PoolId, RenderedLaunch, StorageRequest,
    UnitState, VolumeOp, VolumeReply,
};
use berth_service::{Backend, Deps};
use berth_spec::{AbiPin, ResolvedVmSpec};
use berth_types::{
    Arch, Generation, GiB, MiB, Millis, Name, Overcommit, RuntimeId, UnixMillis, VmId,
};
use tokio::{
    io::AsyncWriteExt,
    process::Command,
    time::{Instant, sleep},
};

use crate::{Node, internal};

/// passt ends at once when it is told to.
const LINGER: Duration = Duration::from_secs(5);

/// What this host has, and the backend that runs its VMs.
pub struct Platform {
    pub arch: Arch,
    pub cpu: CpuLabel,
    pub virtual_machine: Option<bool>,
    pub machine: Machine,
    /// How large the storage pool `default` is.
    disk: GiB,
    /// Admission also runs on copies of the ledger. Only the host can confirm that the current
    /// budget is protected, and a daemon that just started has no such confirmation.
    pub protected_memory: AtomicU64,
    /// What VMs can have here. [`Node::check_hardware`] and placement ask it.
    pub offer: Offer,
    pub runtime: RuntimeId,
    /// The directory with what installs the guest agent, if this runtime has it.
    pub guest_agent: Option<PathBuf>,
    /// When the host was asked for all this.
    pub since: UnixMillis,
    backend: Box<dyn Launches>,
}

/// What a launch file says to the host about a VM, and the VMM never hears.
#[derive(Clone, Copy, Debug)]
pub struct ForHost {
    pub graceful: Millis,
    pub cpu_weight: u16,
}

/// A backend together with what it found out about this host.
trait Launches: Send + Sync {
    fn launch(
        &self,
        spec: &ResolvedVmSpec,
        runtime: RuntimeId,
        for_host: ForHost,
    ) -> Result<(RenderedLaunch, AbiPin), Problem>;

    fn memory_max(&self, memory: MiB, vcpus: u32) -> MiB;
}

struct On<L: Lower>(PlatformFacts<L::Facts>);

impl<L: Lower> Launches for On<L>
where
    L::Facts: Send + Sync,
{
    fn launch(
        &self,
        spec: &ResolvedVmSpec,
        runtime: RuntimeId,
        for_host: ForHost,
    ) -> Result<(RenderedLaunch, AbiPin), Problem> {
        let facts = &self.0;
        let plan = L::lower(&LowerInput { spec, facts })?;
        let context = LaunchContext {
            vm: spec.vm,
            generation: spec.generation,
            runtime,
            graceful: for_host.graceful,
            cpu_weight: for_host.cpu_weight,
        };
        let launch = plan
            .render(&context)
            .map_err(|error| internal(error.to_string()))?;
        Ok((launch, plan.pin()))
    }

    fn memory_max(&self, memory: MiB, vcpus: u32) -> MiB {
        L::memory_max(memory, vcpus)
    }
}

async fn on<L: Lower>(
    host: &HostFacts,
    programs: &BTreeMap<BundleProgram, String>,
) -> Result<(Offer, Box<dyn Launches>), Problem>
where
    L::Facts: Send + Sync,
{
    let answer = match &L::PROBE {
        Some(probe) => ask_program(probe, programs).await?,
        None => Vec::new(),
    };
    let facts = L::interpret(host, &answer).map_err(|error| internal(error.to_string()))?;
    Ok((
        L::declared(&facts).offer(&facts),
        Box::new(On::<L>(facts)) as _,
    ))
}

/// A probe ends by itself. A program that hangs must not keep berthd from starting for good.
const PROBE_TIME: Duration = Duration::from_secs(60);

async fn ask_program(
    probe: &Probe,
    programs: &BTreeMap<BundleProgram, String>,
) -> Result<Vec<u8>, Problem> {
    let program = programs
        .get(&probe.program)
        .ok_or_else(|| internal(format!("this runtime has no program {:?}", probe.program)))?;
    let failed = |error: &dyn std::fmt::Display| {
        internal(format!("cannot ask {program} what it can do: {error}"))
    };
    let mut child = Command::new(program)
        .args(probe.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| failed(&error))?;
    let input = child.stdin.take();
    let talk = async {
        if let Some(mut input) = input {
            // One that ended already says why in its status.
            let _ = input.write_all(probe.input.as_bytes()).await;
        }
        child.wait_with_output().await
    };
    let output = tokio::time::timeout(PROBE_TIME, talk)
        .await
        .map_err(|_| failed(&"no answer"))?
        .map_err(|error| failed(&error))?;
    if !output.status.success() {
        let words = String::from_utf8_lossy(&output.stderr);
        return Err(failed(&format!("{}: {}", output.status, words.trim())));
    }
    Ok(output.stdout)
}

const PASST: Probe = Probe {
    program: BundleProgram::Passt,
    args: &["--version"],
    input: "",
};

/// Before 2026_12_04, passt gives guests the services on the host's 127.0.0.1 under the address
/// `::ffff:127.0.0.1`, unless it was patched as in berth's own bundle. Distributions write the date in
/// different ways.
fn keeps_loopback_closed(version: &str) -> bool {
    let version = version.replace('_', "");
    let mut numbers = version.split(|c: char| !c.is_ascii_digit());
    let date = numbers.find(|digits| digits.len() == 8);
    version.contains("+drops-v4-mapped") || date.is_some_and(|date| date >= "20261204")
}

/// Only a warning: a distribution may have corrected an older version without saying so there.
async fn check_passt(programs: &BTreeMap<BundleProgram, String>) {
    let answer = match ask_program(&PASST, programs).await {
        Ok(answer) => answer,
        Err(problem) => return tracing::warn!(%problem, "cannot tell the version of passt"),
    };
    let answer = String::from_utf8_lossy(&answer);
    let version = answer.lines().next().unwrap_or_default();
    if !keeps_loopback_closed(version) {
        tracing::warn!(
            version,
            "guests may reach services on this host's 127.0.0.1 through this passt; \
             use 2026_12_04 or newer, or the one of berth's own bundle"
        );
    }
}

/// Memory that VMs do not get unless somebody says otherwise, so the host itself and its page cache
/// keep working.
fn host_reserve(memory: MiB) -> MiB {
    MiB((memory.0 / 16).clamp(256, 4096))
}

/// What all VMs together can really use. One alone never gets more, because it could not use it.
fn memory_for_vms(machine: Machine, settings: &CapacityOverride) -> MiB {
    let reserve = settings.host_reserve_mib;
    let reserve = reserve.unwrap_or_else(|| host_reserve(machine.memory));
    machine.memory.saturating_sub(reserve)
}

/// What the VMs of a host may have together. They can have no more than what it gives out, whatever
/// its owner says.
fn offered(machine: Machine, disk: GiB, settings: &CapacityOverride) -> Capacity {
    let CapacityOverride {
        vcpus,
        cpu_overcommit,
        memory,
        memory_overcommit,
        host_reserve_mib: _,
        disk: disk_wanted,
    } = *settings;
    let threads = u64::from(machine.cpu_threads);
    let all = cpu_overcommit.unwrap_or(Overcommit::CPU).of(threads);
    let all = u32::try_from(all).unwrap_or(u32::MAX);
    let times = memory_overcommit.unwrap_or(Overcommit::NONE);
    let all_memory = MiB(times.of(memory_for_vms(machine, settings).0));
    Capacity {
        vcpus: vcpus.map_or(all, |most| most.min(all)),
        memory: memory.map_or(all_memory, |most| most.min(all_memory)),
        disk: disk_wanted.map_or(disk, |most| most.min(disk)),
    }
}

impl Platform {
    pub async fn detect(deps: &Deps) -> Result<Self, Problem> {
        // Every node has this pool. Nothing changes when it is there already.
        let pool = PoolId(Name::default_storage());
        ask(deps, StorageRequest::PutPool { pool, path: None }).await?;
        let HostReply::Facts(raw) = ask(deps, CoreRequest::Facts).await? else {
            return Err(unexpected());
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
        if matches!(deps.backend, Backend::Qemu | Backend::CloudHypervisor) {
            check_passt(&raw.programs).await;
        }
        let (offer, backend) = match deps.backend {
            Backend::Fake => on::<FakeLower>(&host, &raw.programs).await?,
            Backend::Vz => on::<VzLower>(&host, &raw.programs).await?,
            Backend::Qemu => on::<QemuLower>(&host, &raw.programs).await?,
            Backend::CloudHypervisor => {
                return Err(Problem::not_implemented("the Cloud Hypervisor backend"));
            }
        };
        let (total, _) = usage(deps, &Name::default_storage()).await?;
        Ok(Self {
            arch: raw.arch,
            cpu: host.cpu.label(),
            virtual_machine: raw.virtual_machine,
            machine: Machine {
                cpu_threads: raw.cpu_threads,
                memory: raw.memory,
            },
            disk: total,
            protected_memory: AtomicU64::new(0),
            offer,
            runtime: raw.runtime,
            guest_agent: raw.guest_agent.map(PathBuf::from),
            since: deps.clock.now(),
            backend,
        })
    }

    pub fn offered(&self, settings: &CapacityOverride) -> Capacity {
        let mut capacity = offered(self.machine, self.disk, settings);
        let budget = self.memory_for_vms(settings);
        if self.protected_memory.load(Ordering::Relaxed) != budget.0 {
            capacity.memory = capacity.memory.min(budget);
        }
        capacity
    }

    pub fn memory_for_vms(&self, settings: &CapacityOverride) -> MiB {
        memory_for_vms(self.machine, settings)
    }

    /// What a VM may use together with its VMM.
    pub fn memory_max(&self, vm: Capacity) -> MiB {
        self.backend.memory_max(vm.memory, vm.vcpus)
    }

    pub fn launch(
        &self,
        spec: &ResolvedVmSpec,
        for_host: ForHost,
    ) -> Result<(RenderedLaunch, AbiPin), Problem> {
        self.backend.launch(spec, self.runtime, for_host)
    }
}

/// How large a pool is, and how much of it is free.
async fn usage(deps: &Deps, storage: &Name) -> Result<(GiB, GiB), Problem> {
    let pool = PoolId(storage.clone());
    match ask(deps, VolumeOp::Usage { pool }).await? {
        HostReply::Volume(VolumeReply::Usage { total, free, .. }) => {
            Ok((GiB(total >> 30), GiB(free >> 30)))
        }
        _ => Err(unexpected()),
    }
}

pub async fn ask(deps: &Deps, request: impl Into<HostRequest>) -> Result<HostReply, Problem> {
    let reply = deps.host.call(request.into()).await;
    reply.map_err(host_problem)
}

pub fn unexpected() -> Problem {
    internal("the host answered another question")
}

impl Node {
    pub async fn units(&self) -> Result<Vec<UnitState>, Problem> {
        match ask(&self.deps, CoreRequest::UnitStates).await? {
            HostReply::Units(units) => Ok(units),
            _ => Err(unexpected()),
        }
    }

    /// `None` if the VM could not start from what the host has.
    pub async fn launch_on_host(&self, vm: VmId) -> Result<Option<Generation>, Problem> {
        match ask(&self.deps, CoreRequest::Applied { vm }).await? {
            HostReply::Applied(launch) => Ok(launch),
            _ => Err(unexpected()),
        }
    }

    /// Whether the VMM of a VM runs, starts or stops.
    pub async fn unit(&self, vm: VmId) -> Result<Option<UnitState>, Problem> {
        let units = self.units().await?.into_iter();
        Ok(units.filter(|unit| unit.vm == vm).find(is_up))
    }

    /// The network of a VM ends after its VMM, and holds the ports of the VM until then. They must
    /// not look as if another program had taken them.
    pub async fn wait_for_ports(&self, vm: VmId) -> Result<(), Problem> {
        let until = Instant::now() + LINGER;
        // The network of a VM that runs is not that of its last run.
        let holds = |unit: &UnitState| unit.vm == vm && !is_up(unit) && !unit.net.is_down();
        while self.units().await?.iter().any(holds) && Instant::now() < until {
            sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }

    /// The pools with what is really free in them, whatever the VMs were promised. A disk that is
    /// broken keeps no VM from the others. It is the host that does not answer if none can be used.
    pub async fn storage(&self) -> Result<BTreeMap<Name, Result<GiB, Problem>>, Problem> {
        let pools = match self.deps.late.storage() {
            Ok(storage) => storage.pools(&self.itself()).await,
            Err(problem) => Err(problem),
        };
        let names = pools
            .unwrap_or_default()
            .into_iter()
            .map(|pool| pool.metadata.name);
        let names: BTreeSet<_> = names.chain([Name::default_storage()]).collect();
        let mut storage = BTreeMap::new();
        for name in names {
            let usage = usage(&self.deps, &name).await;
            storage.insert(name, usage.map(|(_, free)| free));
        }
        if storage.values().all(Result::is_err)
            && let Some((_, Err(problem))) = storage.pop_first()
        {
            return Err(problem);
        }
        Ok(storage)
    }
}

pub fn is_up(unit: &UnitState) -> bool {
    !unit.vmm.is_down()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    async fn ask(program: &str, args: &'static [&'static str]) -> Result<Vec<u8>, Problem> {
        let probe = Probe {
            program: BundleProgram::Qemu,
            args,
            input: "what can you do?",
        };
        let programs = [(BundleProgram::Qemu, program.to_owned())].into();
        ask_program(&probe, &programs).await
    }

    #[test]
    fn a_node_offers_what_its_owner_says_and_no_more_than_it_gives_out() {
        let machine = Machine {
            cpu_threads: 6,
            memory: MiB(16_384),
        };
        let offered = |settings: serde_json::Value| {
            let settings = serde_json::from_value(settings).unwrap();
            let offered = offered(machine, GiB(100), &settings);
            (offered.vcpus, offered.memory.0, offered.disk.0)
        };
        for (settings, expected) in [
            (json!({}), (24, 15_360, 100)),
            (json!({ "cpuOvercommit": 1 }), (6, 15_360, 100)),
            (json!({ "cpuOvercommit": 2.5 }), (15, 15_360, 100)),
            (json!({ "vcpus": 10 }), (10, 15_360, 100)),
            (json!({ "vcpus": 10, "cpuOvercommit": 1 }), (6, 15_360, 100)),
            (json!({ "memory": 1024, "disk": 7 }), (24, 1024, 7)),
            (json!({ "memory": 16_384, "disk": 101 }), (24, 15_360, 100)),
            (json!({ "memoryOvercommit": 1.5 }), (24, 23_040, 100)),
            (
                json!({ "memoryOvercommit": 1.5, "memory": 16_384 }),
                (24, 16_384, 100),
            ),
            (json!({ "hostReserveMib": 384 }), (24, 16_000, 100)),
            (
                json!({ "hostReserveMib": 384, "memoryOvercommit": 2 }),
                (24, 32_000, 100),
            ),
            (json!({ "hostReserveMib": 20_000 }), (24, 0, 100)),
        ] {
            assert_eq!(offered(settings.clone()), expected, "{settings}");
        }
    }

    #[tokio::test]
    async fn a_vmm_answers_or_says_why_not() {
        assert_eq!(ask("cat", &[]).await.unwrap(), b"what can you do?");
        for (program, args, reason) in [
            ("sh", &["-c", "echo no KVM >&2; exit 3"][..], "no KVM"),
            ("/nowhere/qemu", &[], "/nowhere/qemu"),
        ] {
            let problem = ask(program, args).await.unwrap_err();
            assert!(problem.detail.contains(reason), "{problem:?}");
        }
    }

    #[test]
    fn a_passt_that_opens_the_loopback_is_known_by_its_version() {
        for version in [
            "passt 2026_12_04.a39d958",
            "passt 2027_01_05.0123456",
            "passt 0.0~git20270105.0123456-1",
            "passt 0^20270105.g0123456-1.fc44.x86_64",
            "passt 2026_07_16.090d739+drops-v4-mapped",
        ] {
            assert!(keeps_loopback_closed(version), "{version}");
        }
        for version in [
            "passt 2026_07_16.090d739",
            "passt 0.0~git20250503.587980c-2",
            "passt unknown version",
            "",
        ] {
            assert!(!keeps_loopback_closed(version), "{version}");
        }
    }
}
