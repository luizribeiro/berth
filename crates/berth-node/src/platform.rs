use std::collections::{BTreeMap, BTreeSet};

use berth_api::Problem;
use berth_backend_fake::FakeLower;
use berth_backend_qemu::QemuLower;
use berth_caps::{CapSet, CpuFacts, HostFacts, PlatformFacts};
use berth_fleet_core::Capacity;
use berth_lower::{LaunchContext, Lower, LowerInput};
use berth_ops::host_problem;
use berth_privd_proto::{
    CoreRequest, HostReply, HostRequest, PoolId, RenderedLaunch, StorageRequest, UnitState,
    VolumeOp, VolumeReply,
};
use berth_service::{Backend, Deps};
use berth_spec::{AbiPin, FieldError, ResolvedVmSpec, code};
use berth_types::{Arch, GiB, MiB, Millis, Name, RuntimeId};

use crate::{Node, internal};

/// What this host has, and the backend that runs its VMs.
pub struct Platform {
    pub arch: Arch,
    pub capacity: Capacity,
    pub caps: CapSet,
    pub runtime: RuntimeId,
    backend: Box<dyn Launches>,
}

/// A backend together with what it found out about this host.
trait Launches: Send + Sync {
    fn launch(
        &self,
        spec: &ResolvedVmSpec,
        runtime: RuntimeId,
        graceful: Millis,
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
        graceful: Millis,
    ) -> Result<(RenderedLaunch, AbiPin), Problem> {
        let facts = &self.0;
        let plan = L::lower(&LowerInput { spec, facts }).map_err(|rejections| {
            let fields = rejections.0.iter().map(|rejection| FieldError {
                path: rejection.path.clone(),
                code: code::UNSUPPORTED.to_owned(),
                message: rejection.hint.clone(),
            });
            Problem::unprocessable(fields.collect())
        })?;
        let context = LaunchContext {
            vm: spec.vm,
            generation: spec.generation,
            runtime,
            graceful,
        };
        let launch = plan
            .render(&context)
            .map_err(|error| internal(error.to_string()))?;
        Ok((launch, plan.pin()))
    }
}

fn on<L: Lower>(host: &HostFacts) -> Result<(CapSet, Box<dyn Launches>), Problem>
where
    L::Facts: Send + Sync,
{
    let facts = L::interpret(host, &[]).map_err(|error| internal(error.to_string()))?;
    Ok((
        L::declared(&facts).effective(),
        Box::new(On::<L>(facts)) as _,
    ))
}

/// Memory that VMs never get, so the host itself and its page cache keep working.
fn host_reserve(memory: MiB) -> MiB {
    MiB((memory.0 / 16).clamp(256, 4096))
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
            nested: raw.nested,
            cpu: CpuFacts {
                vendor: raw.cpu_vendor,
                model: raw.cpu_model,
                threads: raw.cpu_threads,
            },
            memory: raw.memory,
        };
        let (caps, backend) = match deps.backend {
            Backend::Fake => on::<FakeLower>(&host)?,
            Backend::Qemu => on::<QemuLower>(&host)?,
            Backend::CloudHypervisor => {
                return Err(Problem::not_implemented("the Cloud Hypervisor backend"));
            }
        };
        let (total, _) = usage(deps, &Name::default_storage()).await?;
        Ok(Self {
            arch: raw.arch,
            capacity: Capacity {
                vcpus: raw.cpu_threads.into(),
                memory: raw.memory.saturating_sub(host_reserve(raw.memory)),
                disk: total,
            },
            caps,
            runtime: raw.runtime,
            backend,
        })
    }

    pub fn launch(
        &self,
        spec: &ResolvedVmSpec,
        graceful: Millis,
    ) -> Result<(RenderedLaunch, AbiPin), Problem> {
        self.backend.launch(spec, self.runtime, graceful)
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

    /// Whether the VMM of a VM runs, starts or stops.
    pub async fn unit(&self, vm: berth_types::VmId) -> Result<Option<UnitState>, Problem> {
        let units = self.units().await?.into_iter();
        Ok(units.filter(|unit| unit.vm == vm).find(is_up))
    }

    /// The pools with what is really free in them, whatever the VMs were promised.
    pub async fn storage(&self) -> Result<BTreeMap<Name, GiB>, Problem> {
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
            let (_, free) = usage(&self.deps, &name).await?;
            storage.insert(name, free);
        }
        Ok(storage)
    }
}

pub fn is_up(unit: &UnitState) -> bool {
    !unit.vmm.is_down()
}
