// Every test file uses a part of this.
#![allow(dead_code)]

use berth_backend_fake::{
    FakeEndpoint, FakeFacts, FakeLower, FakeMachine, FakePlan, FakeVmm, Mood,
};
use berth_caps::CapReport;
use berth_lower::{Lower, LowerInput, RuntimeView, props};
use berth_spec::ResolvedVmSpec;
use berth_translate::EndpointInfo;
use berth_types::{Arch, DeviceSlot, Epoch, Generation, Incarnation, Millis, UnixMillis, VmId};
use berth_vmm_proto::Hosting;
use proptest::{
    strategy::{Strategy, ValueTree},
    test_runner::TestRunner,
};

fn spec() -> ResolvedVmSpec {
    let spec = props::spec(Arch::X86_64);
    let spec = spec.new_tree(&mut TestRunner::deterministic()).unwrap();
    spec.current()
}

/// Of the VM of [`plan`].
pub fn disk() -> DeviceSlot {
    spec().disks.first().unwrap().slot.clone()
}

pub fn plan(mood: Mood) -> FakePlan {
    let facts = props::facts::<FakeLower>(Arch::X86_64, FakeFacts::default());
    let input = LowerInput {
        spec: &spec(),
        facts: &facts,
    };
    FakeLower::lower(&input).unwrap().native.with_mood(mood)
}

pub fn report() -> CapReport {
    FakeLower::declared(&props::facts::<FakeLower>(
        Arch::X86_64,
        FakeFacts::default(),
    ))
}

pub fn runtime() -> RuntimeView {
    RuntimeView {
        vm: VmId::new(UnixMillis(1), [1; 10]),
        generation: Generation(1),
        incarnation: Incarnation::new(UnixMillis(1), [2; 10]),
        epoch: Epoch(100),
    }
}

pub fn endpoint(plan: &FakePlan) -> FakeEndpoint {
    let info = EndpointInfo {
        name: "test".into(),
        hosting: Hosting::InProcess,
    };
    FakeEndpoint::new(plan, &runtime(), info, [])
}

pub fn machine(mood: Mood) -> FakeMachine {
    let plan = plan(mood);
    FakeMachine::new(Millis(0), endpoint(&plan), FakeVmm::new(&plan))
}
