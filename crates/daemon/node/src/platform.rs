use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    process::Stdio,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use roost_api::{CapacityOverride, Problem};
use roost_backend_fake::FakeLower;
#[cfg(target_os = "macos")]
use roost_backend_qemu::QemuHvfLower as QemuLower;
#[cfg(not(target_os = "macos"))]
use roost_backend_qemu::QemuLower;
use roost_backend_vz::VzLower;
use roost_caps::{
    BackendId, Cap, CpuLabel, HostFacts, Need, Needs, Offer, PlatformFacts, Rejections, best_offer,
};
use roost_fleet_core::{Capacity, Machine};
use roost_lower::{LaunchContext, Lower, LowerInput, Probe};
use roost_ops::host_problem;
use roost_privd_proto::{
    BundleProgram, CoreRequest, HostReply, HostRequest, PoolId, RefusalKind, RenderedLaunch,
    StorageRequest, UnitState, VolumeOp, VolumeReply,
};
use roost_service::{Backend, Deps};
use roost_spec::{AbiPin, ResolvedVmSpec};
use roost_types::{
    Arch, Generation, GiB, MiB, Millis, Name, Overcommit, RuntimeId, UnixMillis, VmId, VolumeId,
};
use tokio::{
    io::AsyncWriteExt,
    process::Command,
    time::{Instant, sleep},
};

use crate::{Node, internal, records::Definition};

/// passt ends at once when it is told to.
const LINGER: Duration = Duration::from_secs(5);
pub(crate) const IMAGE_ISOLATION_UNAVAILABLE: &str = "image isolation is unavailable on this node";

/// Every backend draws on the same host capacity and the same immutable runtime bundle.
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
    pub runtime: RuntimeId,
    /// The directory with what installs the guest agent, if this runtime has it.
    pub guest_agent: Option<PathBuf>,
    /// When the host was asked for all this.
    pub since: UnixMillis,
    pub image_isolation: bool,
    engines: Vec<Engine>,
}

struct Engine {
    offer: Offer,
    launches: Option<Box<dyn Launches>>,
    memory_max: fn(MiB, u32) -> MiB,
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
}

async fn on<L: Lower>(
    host: &HostFacts,
    programs: &BTreeMap<BundleProgram, String>,
) -> Result<Engine, Problem>
where
    L::Facts: Send + Sync,
{
    if let Some(probe) = L::EXTENDED_PROBE
        && let Ok(answer) = ask_program(&probe, programs).await
        && let Ok(facts) = L::interpret(host, &answer)
    {
        return Ok(Engine::from_facts::<L>(facts));
    }
    let answer = match &L::PROBE {
        Some(probe) => ask_program(probe, programs).await?,
        None => Vec::new(),
    };
    let facts = L::interpret(host, &answer).map_err(|error| internal(error.to_string()))?;
    Ok(Engine::from_facts::<L>(facts))
}

impl Engine {
    fn from_facts<L: Lower>(facts: PlatformFacts<L::Facts>) -> Self
    where
        L::Facts: Send + Sync,
    {
        Self {
            offer: L::offer(&facts),
            launches: Some(Box::new(On::<L>(facts))),
            memory_max: L::memory_max,
        }
    }

    async fn probe(
        backend: Backend,
        host: &HostFacts,
        programs: &BTreeMap<BundleProgram, String>,
    ) -> Result<Self, Problem> {
        match backend {
            Backend::Fake => Self::probe_with::<FakeLower>(host, programs).await,
            Backend::Vz => Self::probe_with::<VzLower>(host, programs).await,
            Backend::Qemu => Self::probe_with::<QemuLower>(host, programs).await,
        }
    }

    async fn probe_with<L: Lower>(
        host: &HostFacts,
        programs: &BTreeMap<BundleProgram, String>,
    ) -> Result<Self, Problem>
    where
        L::Facts: Send + Sync,
    {
        let id = L::ID;
        match on::<L>(host, programs).await {
            Ok(engine) => Ok(engine),
            Err(problem) => {
                // A failing probe must not prevent adoption of running guests. Its stderr can
                // include local paths that need not be visible to the rest of the fleet.
                tracing::warn!(%id, %problem, "backend probe failed");
                Ok(Self {
                    offer: Offer {
                        backend: id.parse().map_err(|_| internal("invalid backend id"))?,
                        arch: host.arch,
                        accelerator: L::ACCELERATOR.map(str::to_owned),
                        vmm_version: None,
                        caps: Default::default(),
                        lacking: Default::default(),
                        conflicts: Vec::new(),
                        limits: Default::default(),
                        cpu_models: Default::default(),
                        nested_cpu_models: Default::default(),
                        blocked: vec![format!(
                            "the {id} probe failed, check the node log and restart the Roost daemon"
                        )],
                    },
                    launches: None,
                    memory_max: L::memory_max,
                })
            }
        }
    }
}

/// A probe ends by itself. A program that hangs must not keep roostd from starting for good.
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
/// `::ffff:127.0.0.1`, unless it was patched as in roost's own bundle. Distributions write the date in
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
             use 2026_12_04 or newer, or the one of roost's own bundle"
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
    pub async fn detect(deps: &Deps, image_isolation: bool) -> Result<Self, Problem> {
        // Every node has this pool. Nothing changes when it is there already.
        let pool = PoolId(Name::default_storage());
        ask(deps, StorageRequest::PutPool { pool, path: None }).await?;
        let HostReply::Facts(raw) = ask(deps, CoreRequest::Facts).await? else {
            return Err(unexpected());
        };
        let host = roost_lower::host_facts(&raw);
        if cfg!(target_os = "linux") && deps.backends.contains(&Backend::Qemu) {
            check_passt(&raw.programs).await;
        }
        let mut engines = Vec::new();
        for &backend in deps.backends.iter() {
            let mut engine = Engine::probe(backend, &host, &raw.programs).await?;
            // Image admission requires a confined inspector. The backend only receives a raw disk.
            if image_isolation && engine.offer.blocked.is_empty() {
                engine.offer.caps.insert(Cap::DiskMaterialize);
            }
            if !image_isolation {
                engine.offer.caps.remove(&Cap::DiskMaterialize);
                for key in [
                    Cap::DiskMaterialize.key(),
                    roost_fleet_core::AdvertFacts::IMAGE_ISOLATION_LACK,
                ] {
                    engine
                        .offer
                        .lacking
                        .insert(key.into(), IMAGE_ISOLATION_UNAVAILABLE.into());
                }
            }
            if engines
                .iter()
                .any(|known: &Engine| known.offer.backend == engine.offer.backend)
            {
                return Err(internal("the same backend was enabled twice"));
            }
            engines.push(engine);
        }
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
            engines,
            runtime: raw.runtime,
            guest_agent: raw.guest_agent.map(PathBuf::from),
            since: deps.clock.now(),
            image_isolation,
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

    /// The shared ledger accounts for capacity before a launch exists. Its limit must
    /// accommodate the overhead of any enabled backend.
    pub fn memory_max(&self, vm: Capacity) -> MiB {
        self.engines
            .iter()
            .map(|engine| (engine.memory_max)(vm.memory, vm.vcpus))
            .max()
            .unwrap_or(vm.memory)
    }

    pub fn offers(&self) -> impl Iterator<Item = &Offer> + Clone {
        self.engines.iter().map(|engine| &engine.offer)
    }

    pub fn offers_for(&self, pin: Option<&AbiPin>) -> impl Iterator<Item = &Offer> + Clone {
        self.offers()
            .filter(move |offer| pin.is_none_or(|pin| pin.backend == offer.backend.as_str()))
    }

    pub fn select(&self, needs: &Needs, pin: Option<&AbiPin>) -> Result<&Offer, Rejections> {
        if let Some(pin) = pin {
            if let Some(offer) = self.offers_for(Some(pin)).next() {
                return Ok(offer);
            }
            let id = pin.backend.parse::<BackendId>().ok();
            let mut rejected = Rejections::default();
            let why = format!(
                "this VM requires the {} backend, enable it on this node",
                pin.backend
            );
            let need = id.map_or_else(|| Need::HostConfig(why.clone()), Need::Backend);
            rejected.push("", need, why);
            return Err(rejected);
        }
        let (offer, _) = best_offer(self.offers(), needs).expect("a node has at least one backend");
        Ok(offer)
    }

    pub fn offer_for(&self, definition: &Definition) -> Result<&Offer, Rejections> {
        self.select(&definition.needs(), definition.abi.as_ref())
    }

    pub fn launch(
        &self,
        needs: &Needs,
        abi: Option<&AbiPin>,
        spec: &ResolvedVmSpec,
        for_host: ForHost,
    ) -> Result<(RenderedLaunch, AbiPin), Problem> {
        let offer = self.select(needs, abi)?;
        offer.refuse(needs).into_result()?;
        let engine = self
            .engines
            .iter()
            .find(|engine| engine.offer.backend == offer.backend)
            .and_then(|engine| engine.launches.as_ref())
            .ok_or_else(|| internal("the selected backend has no launcher"))?;
        let (launch, pin) = engine.launch(spec, self.runtime, for_host)?;
        if pin.backend != offer.backend.as_str() || launch.backend != pin.backend {
            return Err(internal("the launch and selected backend disagree"));
        }
        Ok((launch, pin))
    }
}

/// Backup and transfer both rely on the host archive helper, regardless of which
/// hypervisor owns a disk. The simulated host has its own archive implementation.
pub fn lacks_archive(backends: &[Backend]) -> bool {
    backends.contains(&Backend::Vz) || (cfg!(target_os = "macos") && backends != [Backend::Fake])
}

pub(crate) fn transfer_blocker(
    backends: &[Backend],
    archive_ready: bool,
    switching: bool,
    overlay: bool,
) -> Option<&'static str> {
    if !lacks_archive(backends) {
        return None;
    }
    // The portable stream carries disk contents but cannot preserve a Mac's firmware identity.
    if !archive_ready {
        Some("the macOS archive helper is unavailable")
    } else if !switching {
        Some("macOS transfers require an explicit backend and fresh EFI")
    } else if overlay {
        Some("macOS transfers require independent raw disks, flatten overlays first")
    } else {
        None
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

/// A missing volume is no error, because a removal that is repeated after a crash finds nothing.
pub async fn remove_volume(deps: &Deps, id: VolumeId) -> Result<(), Problem> {
    match deps.host.call(VolumeOp::Remove { id }.into()).await {
        Err(refusal) if refusal.kind != RefusalKind::Missing => Err(host_problem(refusal)),
        _ => Ok(()),
    }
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
    use roost_lower::props;
    use roost_spec::FirmwareKind;
    use roost_types::{ImageFormat, Reach};
    use serde_json::json;

    use super::*;

    #[test]
    fn mac_transfers_require_a_supervised_helper_fresh_firmware_and_raw_disks() {
        let engines = [Backend::Vz, Backend::Qemu];
        assert!(transfer_blocker(&engines, false, true, false).is_some());
        assert!(transfer_blocker(&engines, true, false, false).is_some());
        assert!(transfer_blocker(&engines, true, true, true).is_some());
        assert_eq!(transfer_blocker(&engines, true, true, false), None);
        assert_eq!(transfer_blocker(&[Backend::Fake], false, false, true), None);
        assert_eq!(
            transfer_blocker(&[Backend::Qemu], false, false, true).is_some(),
            cfg!(target_os = "macos")
        );
    }

    fn platform(host: &HostFacts, engines: Vec<Engine>) -> Platform {
        Platform {
            arch: host.arch,
            cpu: host.cpu.label(),
            virtual_machine: host.virtual_machine,
            machine: Machine {
                cpu_threads: host.cpu.threads,
                memory: host.memory,
            },
            disk: GiB(512),
            protected_memory: AtomicU64::new(0),
            runtime: RuntimeId::of(b"bundle"),
            guest_agent: None,
            since: UnixMillis(1),
            image_isolation: true,
            engines,
        }
    }

    #[test]
    fn selection_drives_the_launch_and_a_pin_survives_changes_in_preference() {
        let host = props::host(Arch::Aarch64);
        let answer = br#"{"minMemoryMiB":4,"maxVcpus":64,"maxMemoryMiB":524288,"minVcpus":1}"#;
        let vz = Engine::from_facts::<VzLower>(VzLower::interpret(&host, answer).unwrap());
        let fake = Engine::from_facts::<FakeLower>(FakeLower::interpret(&host, &[]).unwrap());
        let mut node = platform(&host, vec![fake, vz]);
        assert_eq!(node.offers().count(), 2);

        let mut spec = props::example(host.arch);
        spec.firmware = FirmwareKind::Linux;
        spec.has.clear();
        spec.seed = None;
        for disk in &mut spec.disks {
            disk.base = None;
            disk.format = ImageFormat::Raw;
        }
        spec.disks[0].read_only = true;
        spec.nics[0].reach = Reach::All;
        spec.nics[0].forwards.clear();
        let context = ForHost {
            graceful: Millis(60_000),
            cpu_weight: 100,
        };
        let mut needs = spec.needs();
        needs.prefer_backend = Some(FakeLower::ID.parse().unwrap());
        let (launch, pin) = node.launch(&needs, None, &spec, context).unwrap();
        assert_eq!(launch.backend, VzLower::ID);
        assert_eq!(pin.backend, VzLower::ID);

        needs.prefer_backend = None;
        let (launch, _) = node.launch(&needs, Some(&pin), &spec, context).unwrap();
        assert_eq!(launch.backend, VzLower::ID);

        spec.firmware = FirmwareKind::Uefi;
        let mut needs = spec.needs();
        needs.backend = Some(FakeLower::ID.parse().unwrap());
        let (launch, _) = node.launch(&needs, None, &spec, context).unwrap();
        assert_eq!(launch.backend, FakeLower::ID);
        assert!(node.launch(&needs, Some(&pin), &spec, context).is_err());

        node.engines.pop();
        let why = node.select(&needs, Some(&pin)).unwrap_err().to_string();
        assert!(why.contains("enable") && why.contains(VzLower::ID), "{why}");
        assert!(node.launch(&needs, Some(&pin), &spec, context).is_err());
        needs.backend = Some(VzLower::ID.parse().unwrap());
        assert!(node.launch(&needs, None, &spec, context).is_err());
    }

    const PAUSED_HVF: &str = r#"{"return":{"qemu":{"major":11,"minor":1,"micro":2}},"id":"version"}
            {"return":[{"name":"virt-11.1"}],"id":"machines"}
            {"return":{"running":false,"status":"prelaunch"},"id":"hvf"}"#;

    #[tokio::test]
    async fn hvf_still_works_when_the_machine_cannot_expose_el2() {
        use roost_backend_qemu::QemuHvfLower;
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let qemu = temp.path().join("qemu");
        let host = props::host(Arch::Aarch64);
        let programs = [(BundleProgram::Qemu, qemu.display().to_string())].into();
        let script = format!(
            r#"#!/bin/sh
case "$*" in
  *virtualization=on*) echo attempted > "$0.attempted"; exit 1 ;;
  *virtualization=off*) echo '{PAUSED_HVF}' ;;
  *) exit 1 ;;
esac
"#
        );
        std::fs::write(&qemu, script).unwrap();
        std::fs::set_permissions(&qemu, std::fs::Permissions::from_mode(0o700)).unwrap();
        let engine = on::<QemuHvfLower>(&host, &programs).await.unwrap();
        assert!(qemu.with_extension("attempted").exists());
        assert!(engine.offer.has(Cap::Nested).unwrap_err().contains("EL2"));
        assert!(engine.offer.has(Cap::NestedOff).is_ok());
    }

    #[test]
    fn both_apple_silicon_engines_render_an_efi_guest_without_an_agent() {
        use roost_backend_qemu::QemuHvfLower;
        use roost_spec::CompleteSpec;

        let host = props::host(Arch::Aarch64);
        let vz = br#"{"efi":true,"vsock":true,"minMemoryMiB":4,"maxVcpus":64,"maxMemoryMiB":524288,"minVcpus":1}"#;
        let vz = Engine::from_facts::<VzLower>(VzLower::interpret(&host, vz).unwrap());
        let qemu = Engine::from_facts::<QemuHvfLower>(
            QemuHvfLower::interpret(&host, PAUSED_HVF.as_bytes()).unwrap(),
        );
        let mut node = platform(&host, vec![vz, qemu]);
        let needs = |agent: &str| {
            let spec = json!({
                "runStrategy":"manual",
                "nics":{},
                "agent":{"install":agent},
                "disks":{"root":{"source":"blank","size":10},"data":{"source":"blank","size":10}}
            });
            CompleteSpec::built_in(serde_json::from_value(spec).unwrap()).needs()
        };
        // The agent may be the guest's only login path.
        let mut with_agent = needs("on");
        let granted = node.select(&with_agent, None).unwrap().grant(&with_agent);
        assert!(granted.contains(&Cap::VsockChannel));
        with_agent.keep(&granted);
        with_agent.backend = Some(QemuHvfLower::ID.parse().unwrap());
        let refused = node.select(&with_agent, None).unwrap().refuse(&with_agent);
        assert!(refused.to_string().contains("agent"), "{refused}");

        let mut needs = needs("off");
        let mut spec = props::example(host.arch);
        spec.has = node.select(&needs, None).unwrap().grant(&needs);
        spec.seed = None;
        spec.nics.clear();
        for disk in &mut spec.disks {
            disk.base = None;
            disk.format = ImageFormat::Raw;
        }
        needs.keep(&spec.has);
        let context = ForHost {
            graceful: Millis(60_000),
            cpu_weight: 100,
        };
        let mut pins = Vec::new();
        for id in [VzLower::ID, QemuHvfLower::ID] {
            needs.backend = Some(id.parse().unwrap());
            let (launch, pin) = node.launch(&needs, None, &spec, context).unwrap();
            assert_eq!(launch.backend, id);
            pins.push(pin);
        }
        needs.backend = None;
        node.engines.reverse();
        for pin in pins {
            let mut offers = node.offers_for(Some(&pin));
            assert_eq!(offers.next().unwrap().backend.as_str(), pin.backend);
            assert!(offers.next().is_none());
            let (_, after) = node.launch(&needs, Some(&pin), &spec, context).unwrap();
            assert_eq!(pin, after);
        }
    }

    #[tokio::test]
    async fn every_engine_has_the_name_of_its_backend_and_a_column_in_the_support_table() {
        let catalogue = include_str!("../../../tests/conformance/catalogue.json");
        let catalogue: serde_json::Value = serde_json::from_str(catalogue).unwrap();
        let targets = catalogue["targets"].as_array().unwrap();
        let hosts = [true, false].map(|kvm| HostFacts {
            kvm,
            ..props::host(Arch::X86_64)
        });
        for (&backend, host) in Backend::ALL
            .iter()
            .flat_map(|b| hosts.iter().map(move |h| (b, h)))
        {
            let Engine { offer, .. } = Engine::probe(backend, host, &BTreeMap::new())
                .await
                .unwrap();
            assert_eq!(offer.backend.as_str(), backend.key(), "see `Lower::ID`");
            assert!(
                targets.iter().any(|target| {
                    target["backend"] == backend.key()
                        && target["accelerator"] == json!(offer.accelerator)
                }),
                "{backend} with the accelerator {:?} has no column in crates/tests/conformance/tests/matrix.rs",
                offer.accelerator
            );
        }
    }

    #[tokio::test]
    async fn a_failed_probe_blocks_only_its_own_backend() {
        let host = props::host(Arch::Aarch64);
        let programs = BTreeMap::new();
        let vz = Engine::probe(Backend::Vz, &host, &programs).await.unwrap();
        let fake = Engine::probe(Backend::Fake, &host, &programs)
            .await
            .unwrap();
        let node = platform(&host, vec![vz, fake]);
        let mut needs = Needs {
            prefer_backend: Some(VzLower::ID.parse().unwrap()),
            ..Needs::default()
        };
        assert_eq!(
            node.select(&needs, None).unwrap().backend.as_str(),
            FakeLower::ID
        );
        needs.backend = needs.prefer_backend.take();
        let offer = node.select(&needs, None).unwrap();
        assert_eq!(offer.backend.as_str(), VzLower::ID);
        assert!(offer.refuse(&needs).to_string().contains("probe failed"));
    }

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
