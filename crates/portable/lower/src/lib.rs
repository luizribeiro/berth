//! Lowering is a pure function, so placement, the node and the tests all run the same one.

mod check;
mod plan;
#[cfg(any(test, feature = "props"))]
pub mod props;

use std::fmt::{self, Debug};

use roost_caps::{CapReport, CpuFacts, HostFacts, Offer, PlatformFacts, Rejections};
pub use roost_privd_proto::{
    Arg, BundleProgram, HostForward, LaunchProcess, LaunchResource, LaunchResourceKind, NetProcess,
    ProcessRole, RenderedLaunch, SidecarRole, SlotName, SocketFile,
};
use roost_spec::{GuestAbi, ResolvedVmSpec};
use roost_types::MiB;
use serde::{Serialize, de::DeserializeOwned};

pub use check::{check, resources, slot_name};
pub use plan::{
    ControlPlan, LaunchContext, LaunchPlan, NativePlan, RuntimeView, StopHints, VmmLimits,
    native_plan,
};

pub fn host_facts(raw: &roost_privd_proto::HostFactsRaw) -> HostFacts {
    HostFacts {
        arch: raw.arch,
        kernel: raw.kernel.clone(),
        kvm: raw.kvm,
        virtual_machine: raw.virtual_machine,
        nesting: raw.nesting,
        weighs_cpus: raw.weighs_cpus,
        cpu: CpuFacts {
            vendor: raw.cpu_vendor.clone(),
            name: raw.cpu_name.clone(),
            features: raw.cpu_features.clone(),
            threads: raw.cpu_threads,
        },
        memory: raw.memory,
    }
}

/// How to ask a VMM what it can do on this host. It runs without privileges, ends by itself, and its
/// standard output is for [`Lower::interpret`].
#[derive(Clone, Copy, Debug)]
pub struct Probe {
    pub program: BundleProgram,
    pub args: &'static [&'static str],
    pub input: &'static str,
}

pub trait Lower: 'static {
    const ID: &'static str;
    const ACCELERATOR: Option<&'static str> = None;
    /// `None` when the host's facts are enough.
    const PROBE: Option<Probe> = None;
    /// Some features require starting the VMM with an option that older hosts reject.
    /// Failure leaves the ordinary probe authoritative.
    const EXTENDED_PROBE: Option<Probe> = None;
    type Facts: Serialize + DeserializeOwned + Clone + Debug + Eq;
    type Native: NativePlan;

    /// Turns the host's facts and the output of [`Self::PROBE`] into typed facts.
    fn interpret(host: &HostFacts, probe: &[u8]) -> Result<PlatformFacts<Self::Facts>, ReadError>;
    fn declared(facts: &PlatformFacts<Self::Facts>) -> CapReport;
    fn offer(facts: &PlatformFacts<Self::Facts>) -> Offer {
        let mut offer = Self::declared(facts).offer(facts);
        offer.accelerator = Self::ACCELERATOR.map(str::to_owned);
        offer
    }

    /// The plan has to make the VMM fail on a host that cannot keep what the VM was promised. When the
    /// host boots, systemd starts the VM from it again, and nobody asks before.
    fn lower(input: &LowerInput<'_, Self::Facts>) -> Result<LaunchPlan<Self::Native>, Rejections>;
    /// The most that the VMM of a guest with this memory may use, that of the guest included. The
    /// limits of a plan say the same.
    fn memory_max(memory: MiB, vcpus: u32) -> MiB;
    /// Parses our own native plan back, so a wrong rendering cannot hide behind a right claim.
    fn readback(native: &Self::Native) -> Result<GuestAbi, ReadError>;
}

#[derive(Clone, Copy, Debug)]
pub struct LowerInput<'a, F> {
    pub spec: &'a ResolvedVmSpec,
    pub facts: &'a PlatformFacts<F>,
}

/// Something that a VMM or this crate wrote does not make sense.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadError(pub String);

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ReadError {}
