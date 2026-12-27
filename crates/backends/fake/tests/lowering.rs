#![allow(clippy::unwrap_used)]

use berth_backend_fake::{FakeFacts, FakeLower, FakePlan, Mood};
use berth_caps::{Cap, CapReport, HostFacts, Need, PlatformFacts, Rejections};
use berth_lower::{LaunchPlan, Lower, LowerInput, NativePlan, ReadError, props};
use berth_spec::GuestAbi;
use berth_types::{Arch, MiB};
use proptest::prelude::*;

#[test]
fn no_field_of_a_spec_is_ignored() {
    let facts = props::facts::<FakeLower>(Arch::X86_64, FakeFacts::default());
    props::every_field_counts::<FakeLower>(&facts).unwrap();
}

/// Tells the host everything, and its VMM only a part.
struct Careless;

impl Lower for Careless {
    const ID: &'static str = "careless";
    type Facts = FakeFacts;
    type Native = FakePlan;

    fn interpret(host: &HostFacts, probe: &[u8]) -> Result<PlatformFacts<FakeFacts>, ReadError> {
        FakeLower::interpret(host, probe)
    }

    fn declared(facts: &PlatformFacts<FakeFacts>) -> CapReport {
        FakeLower::declared(facts)
    }

    fn lower(input: &LowerInput<'_, FakeFacts>) -> Result<LaunchPlan<FakePlan>, Rejections> {
        let mut spec = input.spec.clone();
        spec.seed = None;
        // As if the disk with the system had to be writable.
        spec.disks[0].read_only = false;
        let native = FakeLower::lower(&LowerInput {
            spec: &spec,
            facts: input.facts,
        });
        Ok(LaunchPlan {
            native: native?.native,
            ..FakeLower::lower(input)?
        })
    }

    fn memory_max(memory: MiB, vcpus: u32) -> MiB {
        FakeLower::memory_max(memory, vcpus)
    }

    fn readback(native: &FakePlan) -> Result<GuestAbi, ReadError> {
        FakeLower::readback(native)
    }
}

#[test]
fn a_field_that_only_the_host_hears_of_is_ignored() {
    let facts = props::facts::<FakeLower>(Arch::X86_64, FakeFacts::default());
    let ignored = props::every_field_counts::<Careless>(&facts).unwrap_err();
    assert_eq!(
        ignored,
        "careless makes the same VM whatever these fields say: seed (for the Vmm), \
         disks.disk-root.read_only (for the Vmm)"
    );
}

/// The guest has seen its variables, so it must not find them empty because somebody lost a host.
#[test]
fn what_a_vm_has_is_never_left_out() {
    let mut spec = props::example(Arch::X86_64);
    for cap in [Cap::PersistentNvram, Cap::SmbiosIdentity, Cap::VmGenId] {
        assert!(spec.has.contains(&cap));
        let without = [cap].into();
        let facts = props::facts::<FakeLower>(Arch::X86_64, FakeFacts { without });
        let lower = |spec: &_| {
            let facts = &facts;
            FakeLower::lower(&LowerInput { spec, facts })
        };
        let refused = lower(&spec).unwrap_err();
        assert_eq!(refused.0.len(), 1, "{refused}");
        assert_eq!(refused.0[0].needs, Need::Cap(cap));
        assert!(spec.has.remove(&cap));
        lower(&spec).unwrap();
        spec.has.insert(cap);
    }
}

#[test]
fn an_honest_no_is_no_mistake() {
    let all = props::facts::<FakeLower>(Arch::X86_64, FakeFacts::default());
    let mut honest = vec![];
    for &cap in Cap::ALL {
        let without = [cap].into();
        let facts = FakeFacts { without };
        honest.push(props::facts::<FakeLower>(Arch::X86_64, facts));
    }
    for max_disks in [0, 1] {
        let mut facts = all.clone();
        facts.limits.max_disks = max_disks;
        honest.push(facts);
    }
    let mut small = all;
    (small.limits.max_nics, small.limits.max_vcpus) = (0, 1);
    small.limits.max_memory = MiB(256);
    honest.push(small);
    for facts in honest {
        props::every_field_counts::<FakeLower>(&facts).unwrap();
    }
}

#[test]
fn a_pretended_host_lacks_what_its_kernel_says() {
    let mut host = props::host(Arch::X86_64);
    host.kernel = "6.18 without=stop.acpi without=nonsense".into();
    let mut facts = FakeLower::interpret(&host, b"").unwrap();
    assert_eq!(facts.native.without, [Cap::AcpiShutdown].into());
    facts.limits.max_memory = MiB(1 << 20);
    let spec = props::example(Arch::X86_64);
    let input = LowerInput {
        spec: &spec,
        facts: &facts,
    };
    let plan = props::audit::<FakeLower>(&input).unwrap().unwrap();
    assert!(!plan.native.caps().contains(&Cap::AcpiShutdown));
    let launch = plan.render(&props::context(&spec)).unwrap();
    assert!(!launch.stop.acpi);
}

proptest! {
    #[test]
    fn plans_hold_what_they_claim(spec in props::spec(Arch::X86_64), seed in any::<u64>()) {
        let facts = props::facts::<FakeLower>(Arch::X86_64, FakeFacts::default());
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
        let facts = props::facts::<FakeLower>(Arch::Aarch64, FakeFacts::default());
        let input = LowerInput { spec: &spec, facts: &facts };
        prop_assert_eq!(props::audit::<FakeLower>(&input), Ok(None));
    }

    #[test]
    fn a_plan_with_strange_arguments_never_panics(args in proptest::collection::vec(".*", 0..5)) {
        let plan = FakePlan { args };
        let _ = FakeLower::readback(&plan);
    }
}
