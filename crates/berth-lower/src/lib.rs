//! Lowering is a pure function, so placement, the node and the tests all run the same one.
#![allow(clippy::todo)]

mod plan;

use std::fmt::Debug;

use berth_caps::{CapReport, HostFacts, PlatformFacts, Rejections};
pub use berth_privd_proto::{
    Arg, BundleProgram, HostForward, LaunchLimits, LaunchProcess, LaunchResource,
    LaunchResourceKind, NetProcess, ProcessRole, RenderedLaunch, SidecarRole, SlotName, SocketFile,
};
use berth_spec::{GuestAbi, ResolvedVmSpec};
use serde::{Serialize, de::DeserializeOwned};

pub use plan::{ControlPlan, LaunchPlan, RuntimeView, StopHints};

pub trait Lower: 'static {
    const ID: &'static str;
    type Facts: Serialize + DeserializeOwned + Clone + Debug + Eq;
    type Native: NativePlan;

    /// Turns the host's facts and the recorded output of the VMM's own probe into typed facts.
    fn interpret(host: &HostFacts, probe: &[u8]) -> Result<PlatformFacts<Self::Facts>, ProbeError>;
    fn declared(facts: &PlatformFacts<Self::Facts>) -> CapReport;
    fn lower(input: &LowerInput<'_, Self::Facts>) -> Result<LaunchPlan<Self::Native>, Rejections>;
    /// Parses our own native plan back, so a wrong rendering cannot hide behind a right claim.
    fn readback(native: &Self::Native) -> Result<GuestAbi, ProbeError>;
}

#[derive(Clone, Copy, Debug)]
pub struct LowerInput<'a, F> {
    pub spec: &'a ResolvedVmSpec,
    pub facts: &'a PlatformFacts<F>,
}

/// The arguments or configuration in the VMM's own terms.
pub trait NativePlan: Serialize + DeserializeOwned + Clone + Debug + Eq {
    fn process(&self) -> LaunchProcess;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeError(pub String);

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot interpret the VMM's output: {}", self.0)
    }
}

impl std::error::Error for ProbeError {}
