// Every test file uses a part of this.
#![allow(dead_code)]

use berth_backend_fake::{FakeLower, FakePlan, Mood};
use berth_lower::{Lower, LowerInput, RuntimeView, props};
use berth_types::{Arch, Epoch, Generation, Incarnation, UnixMillis, VmId};
use proptest::{
    strategy::{Strategy, ValueTree},
    test_runner::TestRunner,
};

pub fn plan(mood: Mood) -> FakePlan {
    let spec = props::spec(Arch::X86_64);
    let spec = spec.new_tree(&mut TestRunner::deterministic()).unwrap();
    let facts = props::facts::<FakeLower>(Arch::X86_64, ());
    let input = LowerInput {
        spec: &spec.current(),
        facts: &facts,
    };
    FakeLower::lower(&input).unwrap().native.with_mood(mood)
}

pub fn runtime() -> RuntimeView {
    RuntimeView {
        vm: VmId::new(UnixMillis(1), [1; 10]),
        generation: Generation(1),
        incarnation: Incarnation::new(UnixMillis(1), [2; 10]),
        epoch: Epoch(100),
    }
}
