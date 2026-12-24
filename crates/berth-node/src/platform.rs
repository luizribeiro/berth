use berth_api::Problem;
use berth_backend_fake::FakeLower;
use berth_caps::{CapSet, CpuFacts, HostFacts, PlatformFacts};
use berth_fleet_core::Capacity;
use berth_lower::{LaunchContext, Lower, LowerInput};
use berth_ops::host_problem;
use berth_privd_proto::{
    CoreRequest, HostReply, HostRequest, PoolId, RenderedLaunch, StorageRequest, UnitState,
    VolumeOp, VolumeReply,
};
use berth_service::{Backend, Deps};
use berth_spec::{AbiPin, ResolvedVmSpec};
use berth_types::{Arch, GiB, Millis, Name, RuntimeId};

use crate::{Node, internal};

/// What this host has, and the backend that runs its VMs.
pub struct Platform {
    pub arch: Arch,
    pub capacity: Capacity,
    pub caps: CapSet,
    runtime: RuntimeId,
    facts: PlatformFacts,
}

impl Platform {
    pub async fn detect(deps: &Deps) -> Result<Self, Problem> {
        if deps.backend != Backend::Fake {
            return Err(Problem::not_implemented("every backend but the fake one"));
        }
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
        let facts =
            FakeLower::interpret(&host, &[]).map_err(|error| internal(error.to_string()))?;
        Ok(Self {
            arch: raw.arch,
            capacity: Capacity {
                vcpus: raw.cpu_threads.into(),
                memory: raw.memory,
                disk: free_disk(deps, &Name::default_storage()).await?,
            },
            caps: FakeLower::declared(&facts).effective(),
            runtime: raw.runtime,
            facts,
        })
    }

    pub fn launch(
        &self,
        spec: &ResolvedVmSpec,
        graceful: Millis,
    ) -> Result<(RenderedLaunch, AbiPin), Problem> {
        let facts = &self.facts;
        let plan = FakeLower::lower(&LowerInput { spec, facts }).map_err(|rejections| {
            let fields = rejections.0.iter().map(|rejection| berth_spec::FieldError {
                path: rejection.path.clone(),
                code: berth_spec::code::UNSUPPORTED.to_owned(),
                message: rejection.hint.clone(),
            });
            Problem::unprocessable(fields.collect())
        })?;
        let context = LaunchContext {
            vm: spec.vm,
            generation: spec.generation,
            runtime: self.runtime,
            graceful,
        };
        let launch = plan
            .render(&context)
            .map_err(|error| internal(error.to_string()))?;
        Ok((launch, plan.pin()))
    }
}

pub async fn free_disk(deps: &Deps, storage: &Name) -> Result<GiB, Problem> {
    let pool = PoolId(storage.clone());
    match ask(deps, VolumeOp::Usage { pool }).await? {
        HostReply::Volume(VolumeReply::Usage { free, .. }) => Ok(GiB(free >> 30)),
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
}
