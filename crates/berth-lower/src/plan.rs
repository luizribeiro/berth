use std::collections::BTreeSet;

use berth_caps::CapSet;
use berth_privd_proto::{
    LaunchLimits, LaunchProcess, LaunchResource, NetProcess, RenderedLaunch, SocketFile,
};
use berth_spec::{GuestAbi, ResolvedVmSpec};
use berth_types::{Epoch, Generation, Millis, SemVer, VmId};
use berth_vmm_proto::{InstanceId, StopMode};
use serde::{Deserialize, Serialize};

use crate::NativePlan;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchPlan<N> {
    pub backend: String,
    pub native: N,
    /// Order fixes the file descriptor layout.
    pub resources: Vec<LaunchResource>,
    pub sidecars: Vec<LaunchProcess>,
    pub net: Option<NetProcess>,
    pub limits: LaunchLimits,
    pub control: ControlPlan,
    pub stop: StopHints,
    pub abi: GuestAbi,
    pub instance_caps: CapSet,
    pub bringup_timeout: Millis,
}

impl<N: NativePlan> LaunchPlan<N> {
    /// Drops everything backend-specific. The launcher and berth-privd see only the result.
    pub fn render(&self, _spec: &ResolvedVmSpec) -> RenderedLaunch {
        todo!()
    }
}

/// How the proxy talks to the VMM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ControlPlan {
    /// One QMP monitor for commands and a second one that keeps an event stream.
    Qmp {
        control: SocketFile,
        events: SocketFile,
    },
    Rest {
        control: SocketFile,
    },
    InProcess,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StopHints {
    pub modes: BTreeSet<StopMode>,
    pub acpi_repeat: Option<Millis>,
    pub quit_grace: Millis,
}

/// What a translator knows about the instance it attaches to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeView {
    pub vm: VmId,
    pub instance: InstanceId,
    pub generation: Generation,
    pub instance_caps: CapSet,
    pub vmm_version: SemVer,
    pub epoch: Epoch,
}
