use berth_caps::{Cap, CapSet};
use berth_privd_proto::{
    LAUNCH_VERSION, LaunchError, LaunchLimits, LaunchProcess, LaunchResource, LaunchStop,
    NetProcess, RenderedLaunch, SocketFile,
};
use berth_spec::{AbiPin, GuestAbi};
use berth_types::{Blake3, Epoch, Generation, Incarnation, MiB, Millis, RuntimeId, VmId};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{Lower, ReadError};

/// The arguments or configuration in the VMM's own terms.
pub trait NativePlan: Serialize + DeserializeOwned + Clone + std::fmt::Debug + Eq {
    fn process(&self) -> LaunchProcess;
    /// The inverse of [`Self::process`]. The proxy knows a VM only from its launch file.
    fn from_process(process: &LaunchProcess) -> Result<Self, ReadError>;
    /// How the proxy talks to the VMM.
    fn control(&self) -> ControlPlan;
    /// What this VM can do. A device may take away what the backend can do for others.
    fn caps(&self) -> CapSet;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchPlan<N> {
    pub backend: String,
    /// Rises when the backend lays out the same machine in another way.
    pub platform_rev: u16,
    pub native: N,
    /// The order fixes the number of each descriptor.
    pub resources: Vec<LaunchResource>,
    pub sidecars: Vec<LaunchProcess>,
    pub net: Option<NetProcess>,
    pub limits: VmmLimits,
    pub stop: StopHints,
    pub abi: GuestAbi,
    pub bringup_timeout: Millis,
}

/// What the VMM and its sidecars may use. More is a sign that something is wrong with them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmmLimits {
    pub memory_max: MiB,
    pub tasks_max: u32,
    pub nofile: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopHints {
    /// How long the VMM may take to end once it was told to.
    pub quit_grace: Millis,
}

/// What the node decides about a launch, and lowering does not need to know.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LaunchContext {
    pub vm: VmId,
    pub generation: Generation,
    pub runtime: RuntimeId,
    /// How long the guest may take to shut down.
    pub graceful: Millis,
    /// The part of the VM in busy CPUs. The host's service manager sees to it, whatever the VMM is.
    pub cpu_weight: u16,
}

impl<N: NativePlan> LaunchPlan<N> {
    /// Drops everything backend-specific. The launcher and berth-privd see only the result. An error
    /// is a mistake in the backend.
    pub fn render(&self, context: &LaunchContext) -> Result<RenderedLaunch, LaunchError> {
        let caps = self.native.caps();
        let launch = RenderedLaunch {
            v: LAUNCH_VERSION,
            vm: context.vm,
            generation: context.generation,
            runtime: context.runtime,
            vmm: self.native.process(),
            sidecars: self.sidecars.clone(),
            net: self.net.clone(),
            resources: self.resources.clone(),
            limits: LaunchLimits {
                memory_max: self.limits.memory_max,
                tasks_max: self.limits.tasks_max,
                nofile: self.limits.nofile,
                cpu_weight: context.cpu_weight,
            },
            bringup_timeout: self.bringup_timeout,
            stop: LaunchStop {
                acpi: caps.contains(&Cap::AcpiShutdown),
                agent: caps.contains(&Cap::VsockChannel),
                graceful: context.graceful,
                quit_grace: self.stop.quit_grace,
            },
            backend: self.backend.clone(),
            native_digest: native_digest(&self.native).ok_or(LaunchError::Malformed)?,
        };
        launch.validate()?;
        Ok(launch)
    }

    /// What the VM's record keeps, so that it never starts on other hardware.
    pub fn pin(&self) -> AbiPin {
        AbiPin {
            backend: self.backend.clone(),
            machine: self.abi.machine.clone(),
            platform_rev: self.platform_rev,
            digest: self.abi.digest(),
        }
    }
}

/// Equal plans have equal digests as long as they use sorted maps. `None` for what JSON cannot hold.
fn native_digest(native: &impl Serialize) -> Option<Blake3> {
    let json = serde_json::to_vec(native).ok()?;
    Some(Blake3::of(&json))
}

/// The native plan of a launch, for the proxy.
pub fn native_plan<L: Lower>(launch: &RenderedLaunch) -> Result<L::Native, ReadError> {
    if launch.backend != L::ID {
        return Err(ReadError(format!(
            "the launch is for the backend {}, not {}",
            launch.backend,
            L::ID
        )));
    }
    let native = L::Native::from_process(&launch.vmm)?;
    if native_digest(&native) != Some(launch.native_digest) {
        return Err(ReadError(
            "the VMM's arguments do not give the plan that they came from".into(),
        ));
    }
    Ok(native)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ControlPlan {
    /// One QMP monitor for commands, and a second one that only sends events.
    Qmp {
        control: SocketFile,
        events: SocketFile,
    },
    Rest {
        control: SocketFile,
    },
    InProcess,
}

/// What a translator knows about the instance it attaches to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeView {
    pub vm: VmId,
    pub generation: Generation,
    pub incarnation: Incarnation,
    /// The endpoint counts up from here, so it must be higher than any epoch of an earlier endpoint
    /// for this VM. The start time in milliseconds is.
    pub epoch: Epoch,
}
