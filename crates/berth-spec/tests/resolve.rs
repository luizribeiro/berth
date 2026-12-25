#![allow(clippy::unwrap_used)]

use berth_spec::{
    Asker, CompleteSpec, Completed, FieldError, Level, PlacementSpec, RunStrategy, SpecChange,
    VmSpec, merge, validate,
};
use berth_types::{Autostart, CutBy, FieldOrigin, MiB, OnExpire, SettingOrigin, VmDefaults};
use proptest::prelude::*;
use serde_json::{Value, json};

fn parse(spec: Value) -> VmSpec {
    serde_json::from_value(spec).unwrap()
}

fn stops_after(seconds: u32) -> VmDefaults {
    serde_json::from_value(json!({ "stop": { "gracefulTimeoutSeconds": seconds } })).unwrap()
}

fn project(defaults: &VmDefaults) -> [Level<'_>; 1] {
    [Level {
        origin: SettingOrigin::Project,
        defaults,
    }]
}

fn resolve(asked: &VmSpec, levels: &[Level<'_>]) -> Result<Completed, Vec<FieldError>> {
    berth_spec::resolve(asked, Asker::Person, levels)
}

fn rewrite(
    stored: &Completed,
    change: SpecChange<'_>,
    levels: &[Level<'_>],
) -> Result<Completed, Vec<FieldError>> {
    berth_spec::rewrite(stored, change, Asker::Person, levels)
}

const GRACEFUL: &str = "stop.gracefulTimeoutSeconds";

/// Where a field is from, or `None` if the VM itself says it.
fn from(vm: &Completed, path: &str) -> Option<SettingOrigin> {
    vm.origins.get(path).map(|origin| origin.from)
}

fn put(vm: &Completed, spec: Value, levels: &[Level<'_>]) -> Completed {
    rewrite(vm, SpecChange::Put(&parse(spec)), levels).unwrap()
}

fn patch(vm: &Completed, patch: &Value, levels: &[Level<'_>]) -> Completed {
    rewrite(vm, SpecChange::Patch(patch), levels).unwrap()
}

#[test]
fn a_vm_of_which_nobody_says_anything_gets_the_documented_values() {
    let vm = resolve(&VmSpec::default(), &[]).unwrap();
    assert_eq!((vm.spec.vcpus(), vm.spec.memory()), (2, MiB(2048)));
    assert_eq!(vm.spec.graceful_timeout_seconds(), 90);
    assert_eq!(vm.spec.run_strategy(), RunStrategy::Always);
    assert!(vm.spec.nics().is_empty());
    let built_in = FieldOrigin::from(SettingOrigin::BuiltIn);
    assert!(vm.origins.values().all(|origin| *origin == built_in));
    assert_eq!(vm.spec.autostart(), None);
    let end = (vm.spec.on_expire(), vm.spec.ttl_seconds);
    assert_eq!(
        (end, vm.spec.deleted_after()),
        ((OnExpire::Stop, None), None)
    );
    assert_eq!(vm.origins.len(), 8);
}

#[test]
fn the_first_level_that_has_a_value_decides() {
    let (long, short) = (stops_after(600), stops_after(60));
    let nothing = VmDefaults::default();
    let resolve = |spec: Value, first| {
        let levels = [
            (SettingOrigin::Project, first),
            (SettingOrigin::Unknown, &short),
        ];
        let levels = levels.map(|(origin, defaults)| Level { origin, defaults });
        let vm = resolve(&parse(spec), &levels).unwrap();
        (vm.spec.graceful_timeout_seconds(), from(&vm, GRACEFUL))
    };
    let expected = (600, Some(SettingOrigin::Project));
    assert_eq!(resolve(json!({}), &long), expected);
    let expected = (60, Some(SettingOrigin::Unknown));
    assert_eq!(resolve(json!({}), &nothing), expected);
    let own = json!({ "stop": { "gracefulTimeoutSeconds": 5 } });
    assert_eq!(resolve(own, &long), (5, None));
}

#[test]
fn a_default_that_is_wrong_is_refused_like_a_choice() {
    let wrong = stops_after(4000);
    let errors = resolve(&VmSpec::default(), &project(&wrong)).unwrap_err();
    assert_eq!(errors[0].path, GRACEFUL);
}

#[test]
fn a_stored_spec_says_everything() {
    let vm = resolve(&VmSpec::default(), &[]).unwrap();
    let mut spec = serde_json::to_value(vm.spec).unwrap();
    let again: CompleteSpec = serde_json::from_value(spec.clone()).unwrap();
    assert_eq!(serde_json::to_value(again).unwrap(), spec);
    spec["cpu"].as_object_mut().unwrap().remove("vcpus");
    let error = serde_json::from_value::<CompleteSpec>(spec).unwrap_err();
    assert!(error.to_string().contains("cpu.vcpus"), "{error}");
}

/// A default changes after the VM was made. One test for each way to write to the VM.
#[test]
fn a_put_without_a_default_value_keeps_it() {
    let (then, now) = (stops_after(600), stops_after(60));
    let vm = resolve(&VmSpec::default(), &project(&then)).unwrap();
    let after = put(&vm, json!({ "cpu": { "vcpus": 4 } }), &project(&now));
    assert_eq!(after.spec.graceful_timeout_seconds(), 600);
    assert_eq!(from(&after, GRACEFUL), Some(SettingOrigin::Project));
    assert_eq!((after.spec.vcpus(), from(&after, "cpu.vcpus")), (4, None));
}

#[test]
fn a_put_without_a_choice_that_was_there_gives_the_default_of_today() {
    let (then, now) = (stops_after(600), stops_after(60));
    let own = json!({ "stop": { "gracefulTimeoutSeconds": 5 } });
    let vm = resolve(&parse(own), &project(&then)).unwrap();
    let after = put(&vm, json!({}), &project(&now));
    assert_eq!(after.spec.graceful_timeout_seconds(), 60);
    assert_eq!(from(&after, GRACEFUL), Some(SettingOrigin::Project));
}

#[test]
fn writing_back_what_was_read_chooses_nothing() {
    let (then, now) = (stops_after(600), stops_after(60));
    let vm = resolve(&parse(json!({ "cpu": { "vcpus": 4 } })), &project(&then)).unwrap();
    let mut read = serde_json::to_value(&vm.spec).unwrap();
    assert_eq!(put(&vm, read.clone(), &project(&now)), vm);
    read["memory"]["mib"] = json!(512);
    let after = put(&vm, read, &project(&now));
    assert_eq!(from(&after, "memory.mib"), None);
    assert_eq!(from(&after, GRACEFUL), Some(SettingOrigin::Project));
}

#[test]
fn a_manifest_chooses_what_it_says_and_nothing_else() {
    let (then, now) = (stops_after(600), stops_after(60));
    let vm = resolve(&VmSpec::default(), &project(&then)).unwrap();
    let declare = |vm: &Completed, spec| {
        let spec = parse(spec);
        rewrite(vm, SpecChange::Declared(&spec), &project(&now)).unwrap()
    };
    let says = json!({ "stop": { "gracefulTimeoutSeconds": 600 }, "cpu": { "vcpus": 2 } });
    let chosen = declare(&vm, says.clone());
    assert_eq!(chosen.spec, vm.spec);
    assert_eq!(from(&chosen, GRACEFUL), None);
    assert_eq!(from(&chosen, "cpu.vcpus"), None);
    assert_eq!(from(&chosen, "memory.mib"), Some(SettingOrigin::BuiltIn));
    assert_eq!(declare(&chosen, says), chosen);
    let taken_back = declare(&chosen, json!({}));
    assert_eq!(taken_back.spec.graceful_timeout_seconds(), 60);
    assert_eq!(declare(&vm, json!({})), vm);
}

#[test]
fn what_a_change_adds_is_what_the_vm_lacked() {
    let complete = |spec| resolve(&parse(spec), &[]).unwrap().spec;
    let old = json!({
        "disks": { "root": { "source": { "image": "debian" } } },
        "nics": { "lan": {}, "web": { "forwards": {
            "http": { "guestPort": 80, "hostAddress": "0.0.0.0" },
        } } },
        "placement": { "target": { "node": "attic" } },
    });
    let mut new = old.clone();
    let old = complete(old);
    new["cpu"] = json!({ "vcpus": 8 });
    let nothing = complete(new.clone()).added_to(&old);
    assert!(nothing.disks.is_empty() && nothing.nics().is_empty());
    assert_eq!(nothing.placement, PlacementSpec::default());

    // Another port on an interface that is open already is as good as a new interface.
    new["nics"]["web"]["forwards"]["ssh"] = json!({ "guestPort": 22, "hostAddress": "0.0.0.0" });
    let more = complete(new).added_to(&old);
    assert_eq!(more.nics().len(), 1);
    assert_eq!(more.forwards().count(), 2);
}

#[test]
fn a_patch_touches_only_what_it_names() {
    let (then, now) = (stops_after(600), stops_after(60));
    let vm = resolve(&VmSpec::default(), &project(&then)).unwrap();
    let after = patch(&vm, &json!({ "cpu": { "vcpus": 4 } }), &project(&now));
    assert_eq!(after.spec.graceful_timeout_seconds(), 600);
    assert_eq!(from(&after, "cpu.vcpus"), None);
    assert_eq!(from(&after, "cpu.model"), Some(SettingOrigin::BuiltIn));

    // Whoever names a value has chosen it, even if it was the default.
    let same = json!({ "stop": { "gracefulTimeoutSeconds": 600 } });
    let chosen = patch(&vm, &same, &project(&now));
    assert_eq!((&chosen.spec, from(&chosen, GRACEFUL)), (&vm.spec, None));

    for null in [
        json!({ "stop": { "gracefulTimeoutSeconds": null } }),
        json!({ "stop": null }),
    ] {
        for vm in [&vm, &chosen] {
            let after = patch(vm, &null, &project(&now));
            assert_eq!(after.spec.graceful_timeout_seconds(), 60);
            assert_eq!(from(&after, GRACEFUL), Some(SettingOrigin::Project));
        }
    }
}

#[test]
fn no_network_is_a_choice() {
    let vm = resolve(&parse(json!({ "nics": { "lan": {} } })), &[]).unwrap();
    let after = patch(&vm, &json!({ "nics": {} }), &[]);
    assert!(after.spec.nics().is_empty());
    assert_eq!(from(&after, "nics"), None);
    let after = patch(&vm, &json!({ "nics": null }), &[]);
    assert_eq!(from(&after, "nics"), Some(SettingOrigin::BuiltIn));
}

#[test]
fn a_patch_that_makes_no_spec_is_refused() {
    let vm = resolve(&VmSpec::default(), &[]).unwrap();
    for bad in [
        json!(null),
        json!([]),
        json!({ "cpu": 3 }),
        json!({ "cores": 3 }),
        json!({ "cpu": { "vcpus": 0 } }),
    ] {
        assert!(rewrite(&vm, SpecChange::Patch(&bad), &[]).is_err(), "{bad}");
    }
}

#[test]
fn a_clone_has_its_values_from_where_the_original_has_them() {
    let then = stops_after(600);
    let vm = resolve(&parse(json!({ "cpu": { "vcpus": 4 } })), &project(&then)).unwrap();
    let clone = vm.for_clone();
    assert_eq!(clone.origins, vm.origins);
    assert_eq!(clone.spec.graceful_timeout_seconds(), 600);
}

#[test]
fn a_vm_that_is_deleted_at_its_end_has_one() {
    let vm = resolve(&parse(json!({ "onExpire": "delete" })), &[]).unwrap();
    assert_eq!(vm.spec.deleted_after(), Some(3600));
    assert_eq!(from(&vm, "ttlSeconds"), Some(SettingOrigin::BuiltIn));
    let stops = parse(json!({ "ttlSeconds": 60 }));
    let stops = resolve(&stops, &[]).unwrap();
    let end = (stops.spec.on_expire(), stops.spec.deleted_after());
    assert_eq!(end, (OnExpire::Stop, None));

    let mut stored = serde_json::to_value(&vm.spec).unwrap();
    stored.as_object_mut().unwrap().remove("ttlSeconds");
    assert!(serde_json::from_value::<CompleteSpec>(stored).is_err());
}

#[test]
fn a_grant_cuts_only_what_its_guest_does_not_say() {
    let guest = |max_ttl_seconds, spec| {
        let asker = Asker::Guest { max_ttl_seconds };
        berth_spec::resolve(&parse(spec), asker, &[]).unwrap()
    };
    let delete = json!({ "onExpire": "delete" });
    let vm = guest(600, delete.clone());
    assert_eq!(vm.spec.ttl_seconds, Some(600));
    let origin = vm.origins["ttlSeconds"];
    let expected = (SettingOrigin::BuiltIn, Some(CutBy::Grant));
    assert_eq!((origin.from, origin.cut_by), expected);

    let vm = guest(7200, delete);
    assert_eq!(vm.spec.ttl_seconds, Some(3600));
    assert_eq!(vm.origins["ttlSeconds"].cut_by, None);
    // More than the grant allows is for the grant to refuse, and not to change in silence.
    let vm = guest(600, json!({ "onExpire": "delete", "ttlSeconds": 900 }));
    assert_eq!(
        (vm.spec.ttl_seconds, from(&vm, "ttlSeconds")),
        (Some(900), None)
    );
    assert_eq!(guest(600, json!({})).spec.ttl_seconds, None);
}

#[test]
fn another_end_brings_its_own_lifetime() {
    let ends = |vm: &Completed| (vm.spec.on_expire(), vm.spec.ttl_seconds);
    let delete = json!({ "onExpire": "delete" });
    let temporary = resolve(&parse(delete.clone()), &[]).unwrap();
    let stop = json!({ "onExpire": "stop" });
    for after in [
        patch(&temporary, &stop, &[]),
        patch(&temporary, &json!({ "onExpire": null }), &[]),
        put(&temporary, stop.clone(), &[]),
        put(&temporary, json!({}), &[]),
    ] {
        assert_eq!(ends(&after), (OnExpire::Stop, None));
        assert_eq!(from(&after, "ttlSeconds"), None);
    }
    // Whoever says the lifetime as well gets it.
    let both = json!({ "onExpire": "stop", "ttlSeconds": 3600 });
    let entry = parse(both.clone());
    let declared = rewrite(&temporary, SpecChange::Declared(&entry), &[]).unwrap();
    for after in [patch(&temporary, &both, &[]), declared] {
        assert_eq!(ends(&after), (OnExpire::Stop, Some(3600)));
        assert_eq!(from(&after, "ttlSeconds"), None);
    }
    let chosen = resolve(&parse(json!({ "ttlSeconds": 60 })), &[]).unwrap();
    let after = patch(&chosen, &delete, &[]);
    assert_eq!(ends(&after), (OnExpire::Delete, Some(60)));
    let forever = resolve(&VmSpec::default(), &[]).unwrap();
    let after = patch(&forever, &delete, &[]);
    assert_eq!(ends(&after), (OnExpire::Delete, Some(3600)));
}

/// Sent twice, the second request would differ from what the VM has by then, and mean a choice.
#[test]
fn a_put_does_not_take_what_a_former_end_brought_to_another_one() {
    let temporary = resolve(&parse(json!({ "onExpire": "delete" })), &[]).unwrap();
    let mut read = serde_json::to_value(&temporary.spec).unwrap();
    read["onExpire"] = json!("stop");
    let refused = |spec: &Value| -> Vec<_> {
        let spec = parse(spec.clone());
        let errors = rewrite(&temporary, SpecChange::Put(&spec), &[]).unwrap_err();
        errors.into_iter().map(|error| error.path).collect()
    };
    assert_eq!(refused(&read), ["ttlSeconds"]);
    read["ttlSeconds"] = json!(7200);
    let kept = put(&temporary, read.clone(), &[]);
    assert_eq!(kept.spec.ttl_seconds, Some(7200));
    assert_eq!(put(&kept, read, &[]), kept);
}

#[test]
fn autostart_has_an_order_only_if_it_is_on() {
    let order = |spec| resolve(&parse(spec), &[]).unwrap().spec.autostart();
    let on = json!({ "autostart": { "enabled": true, "order": 3 } });
    assert_eq!(order(on), Some(Autostart { order: 3 }));
    let off = json!({ "autostart": { "enabled": false, "order": 3 } });
    assert_eq!(order(off), None);
}

/// A spec that says some of the fields that have a default.
fn asked() -> impl Strategy<Value = Value> {
    let some = |value: BoxedStrategy<Value>| prop::option::of(value);
    let nics = prop_oneof![Just(json!({})), Just(json!({ "lan": {} }))];
    let strategy = prop::sample::select(vec!["always", "rerunOnFailure", "manual", "halted"]);
    let fields = (
        some((1..=8u16).prop_map(Value::from).boxed()),
        some((128..=4096u32).prop_map(Value::from).boxed()),
        some(nics.boxed()),
        some(strategy.prop_map(Value::from).boxed()),
        some((0..=3600u32).prop_map(Value::from).boxed()),
        some(prop_oneof![Just(json!("stop")), Just(json!("delete"))].boxed()),
        // The default is not a rare one.
        some(
            prop_oneof![1..=7200u32, Just(3600)]
                .prop_map(Value::from)
                .boxed(),
        ),
    );
    fields.prop_map(|(vcpus, mib, nics, strategy, graceful, on_expire, ttl)| {
        let mut spec = json!({ "cpu": {}, "memory": {}, "stop": {} });
        let fields = [
            ("/cpu", "vcpus", vcpus),
            ("/memory", "mib", mib),
            ("", "nics", nics),
            ("", "runStrategy", strategy),
            ("/stop", "gracefulTimeoutSeconds", graceful),
            ("", "onExpire", on_expire),
            ("", "ttlSeconds", ttl),
        ];
        for (parent, name, value) in fields {
            if let Some(value) = value {
                spec.pointer_mut(parent).unwrap()[name] = value;
            }
        }
        spec
    })
}

fn defaults() -> impl Strategy<Value = VmDefaults> {
    prop::option::of(0..=3600u32)
        .prop_map(|seconds| seconds.map_or_else(VmDefaults::default, stops_after))
}

proptest! {
    /// Nothing that somebody said is changed, everything else has a value and an origin, and doing
    /// it again changes nothing.
    #[test]
    fn a_resolved_spec_is_complete(asked in asked(), of_project in defaults()) {
        let levels = project(&of_project);
        let vm = resolve(&parse(asked.clone()), &levels).unwrap();
        let complete = serde_json::to_value(&vm.spec).unwrap();
        let mut merged = complete.clone();
        merge(&mut merged, asked.clone());
        prop_assert_eq!(&merged, &complete);
        prop_assert_eq!(validate(&vm.spec), Ok(()));
        prop_assert!(CompleteSpec::try_from(parse(complete.clone())).is_ok());
        for path in vm.origins.keys() {
            let pointer = format!("/{}", path.replace('.', "/"));
            prop_assert!(asked.pointer(&pointer).is_none() && complete.pointer(&pointer).is_some());
        }

        let again = resolve(&vm.spec, &levels).unwrap();
        prop_assert_eq!(&again.spec, &vm.spec);
        prop_assert!(again.origins.is_empty());
    }

    /// The same request sent twice does the same as once, whatever became of the defaults.
    #[test]
    fn a_change_can_be_repeated(
        first in asked(),
        second in asked(),
        then in defaults(),
        now in defaults(),
        of_a_guest in any::<bool>(),
        how in 0..4,
    ) {
        let guest = Asker::Guest { max_ttl_seconds: u64::MAX };
        let asker = if of_a_guest { guest } else { Asker::Person };
        let vm = berth_spec::resolve(&parse(first), asker, &project(&then)).unwrap();
        let mut read = serde_json::to_value(&vm.spec).unwrap();
        merge(&mut read, second.clone());
        let (spec, edited) = (parse(second.clone()), parse(read));
        let change = match how {
            0 => SpecChange::Patch(&second),
            1 => SpecChange::Put(&spec),
            2 => SpecChange::Declared(&spec),
            _ => SpecChange::Put(&edited),
        };
        let write = |vm: &Completed| berth_spec::rewrite(vm, change, asker, &project(&now));
        let once = match write(&vm) {
            Ok(once) => once,
            Err(errors) => {
                // Only what belongs to the former end of the VM can be in the way.
                let known = |error: &FieldError| error.path == "ttlSeconds";
                prop_assert!(errors.iter().all(known), "{errors:?}");
                let end = second["onExpire"].as_str().unwrap_or("stop");
                prop_assert_ne!(vm.spec.on_expire().to_string(), end);
                return Ok(());
            }
        };
        prop_assert_eq!(write(&once), Ok(once));
    }
}
