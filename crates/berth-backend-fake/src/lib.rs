//! A VMM in memory that follows the reference model. It runs no guest.
#![allow(clippy::todo)]

use berth_caps::{CapReport, CapSet, HostFacts, PlatformFacts, Rejections};
use berth_lower::{
    ControlPlan, LaunchPlan, LaunchProcess, Lower, LowerInput, NativePlan, ReadError, RuntimeView,
};
use berth_spec::{GuestAbi, ResolvedVmSpec};
use berth_translate::{Codec, CodecError, CodecIn, CodecOut, Endpoint, In, Out, Translate};
use berth_types::Millis;
use berth_vmm_proto::{ExitInfo, Hint, RunState, StopCause, model::GuestAction};
use serde::{Deserialize, Serialize};

pub type FakeEndpoint = Endpoint<FakeTranslate>;

pub struct FakeLower;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FakePlan {
    pub spec: ResolvedVmSpec,
}

impl NativePlan for FakePlan {
    fn process(&self) -> LaunchProcess {
        todo!()
    }

    fn from_process(_process: &LaunchProcess) -> Result<Self, ReadError> {
        todo!()
    }

    fn control(&self) -> ControlPlan {
        ControlPlan::InProcess
    }

    fn caps(&self) -> CapSet {
        todo!()
    }
}

impl Lower for FakeLower {
    const ID: &'static str = "fake";
    type Facts = ();
    type Native = FakePlan;

    fn interpret(_host: &HostFacts, _probe: &[u8]) -> Result<PlatformFacts, ReadError> {
        todo!()
    }

    fn declared(_facts: &PlatformFacts) -> CapReport {
        todo!()
    }

    fn lower(_input: &LowerInput<'_, ()>) -> Result<LaunchPlan<FakePlan>, Rejections> {
        todo!()
    }

    fn readback(_native: &FakePlan) -> Result<GuestAbi, ReadError> {
        todo!()
    }
}

pub struct FakeTranslate {
    run: RunState,
}

impl FakeTranslate {
    pub fn run(&self) -> &RunState {
        &self.run
    }

    /// Lets a test play the guest.
    pub fn guest(&mut self, _action: GuestAction) {
        todo!()
    }
}

/// The fake has no native protocol.
#[derive(Debug, Default)]
pub struct FakeCodec;

impl Codec for FakeCodec {
    type In = ();
    type Out = ();

    fn decode(&mut self, _bytes: &[u8], _out: &mut Vec<()>) -> Result<(), CodecError> {
        Err(CodecError::Malformed("the fake sends no bytes".into()))
    }

    fn encode(&mut self, _msg: &(), _buf: &mut Vec<u8>) {}
}

impl Translate for FakeTranslate {
    type L = FakeLower;
    type Codec = FakeCodec;

    fn attach(_plan: &FakePlan, _runtime: &RuntimeView) -> Self {
        Self {
            run: RunState::Created,
        }
    }

    fn handle(
        &mut self,
        _now: Millis,
        _input: In<'_, CodecIn<Self>>,
        _out: &mut Vec<Out<CodecOut<Self>>>,
    ) {
        todo!()
    }

    fn stop_cause(_exit: &ExitInfo, _hints: &[Hint]) -> StopCause {
        todo!()
    }
}
