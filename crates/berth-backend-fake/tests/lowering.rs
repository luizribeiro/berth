#![allow(clippy::unwrap_used)]

use berth_backend_fake::{FakeLower, FakePlan, Mood};
use berth_lower::{Lower, LowerInput, NativePlan, props};
use berth_types::Arch;
use proptest::prelude::*;

proptest! {
    #[test]
    fn plans_hold_what_they_claim(spec in props::spec(Arch::X86_64), seed in any::<u64>()) {
        let facts = props::facts::<FakeLower>(Arch::X86_64, ());
        let input = LowerInput { spec: &spec, facts: &facts };
        let plan = props::audit::<FakeLower>(&input).map_err(TestCaseError::fail)?;
        let plan = plan.expect("the fake refused a complete spec");
        let native = plan.native.clone().with_mood(Mood::Adversarial { seed });
        prop_assert_eq!(FakePlan::from_process(&native.process()).unwrap(), native.clone());
        prop_assert_eq!(native.mood(), Mood::Adversarial { seed });
        prop_assert_eq!(native.with_mood(Mood::Nominal), plan.native);
    }

    #[test]
    fn a_host_of_another_architecture_is_refused(spec in props::spec(Arch::X86_64)) {
        let facts = props::facts::<FakeLower>(Arch::Aarch64, ());
        let input = LowerInput { spec: &spec, facts: &facts };
        prop_assert_eq!(props::audit::<FakeLower>(&input), Ok(None));
    }

    #[test]
    fn a_plan_with_strange_arguments_never_panics(args in proptest::collection::vec(".*", 0..5)) {
        let plan = FakePlan { args };
        let _ = FakeLower::readback(&plan);
    }
}
