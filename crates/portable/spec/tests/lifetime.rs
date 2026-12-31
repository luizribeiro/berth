//! How long a VM lives, whoever says it, however he says it and whatever becomes of the VM.
#![allow(clippy::unwrap_used)]

use proptest::prelude::*;
use roost_spec::{
    Asker, CompleteSpec, Completed, FieldError, Level, Lifetime, MAX_EPHEMERAL_SECONDS, SpecChange,
    VmSpec, merge, write_out,
};
use roost_types::{
    CutBy, FieldOrigin, Millis, Origins, Reach, SettingLimits, SettingOrigin, VmDefaults,
};
use serde_json::{Value, json};

const HOUR: u64 = 60 * 60;
const DAY: u64 = 24 * HOUR;
const WEEK: u64 = 7 * DAY;
const YEARS: u64 = 10 * 365 * DAY;

const GUEST: Asker = Asker::Guest {
    persistent: false,
    max_ttl_seconds: 600,
    reach: Reach::All,
    cpu_weight: 100,
};

const fn stays(stop_after: Option<u64>) -> Lifetime {
    Lifetime::Persistent { stop_after }
}

const fn until(delete_after: u64) -> Lifetime {
    Lifetime::Ephemeral {
        idle: None,
        keep_stopped: None,
        delete_after: Some(delete_after),
    }
}

const fn unused(idle: u64, keep_stopped: u64) -> Lifetime {
    Lifetime::Ephemeral {
        idle: Some(idle),
        keep_stopped: Some(keep_stopped),
        delete_after: None,
    }
}

fn parse(spec: Value) -> VmSpec {
    serde_json::from_value(spec).unwrap()
}

fn resolve(asked: Value) -> Completed {
    roost_spec::resolve(&parse(asked), Asker::Person, &[]).unwrap()
}

/// By a person, on the day on which the VM was made.
fn rewrite(vm: &Completed, change: SpecChange<'_>) -> Result<Completed, Vec<FieldError>> {
    roost_spec::rewrite(vm, change, Asker::Person, &[], Millis(HOUR * 1000))
}

fn patch(vm: &Completed, patch: &Value) -> Completed {
    let changed = rewrite(vm, SpecChange::Patch(patch));
    changed.unwrap_or_else(|errors| panic!("{patch}: {errors:?}"))
}

fn problems(result: Result<Completed, Vec<FieldError>>) -> Vec<String> {
    let errors = result.unwrap_err().into_iter();
    errors
        .map(|error| format!("{} {}", error.path, error.code))
        .collect()
}

fn origin(vm: &Completed, path: &str) -> Option<SettingOrigin> {
    vm.origins.get(path).map(|origin| origin.from)
}

const BUILT_IN: Option<SettingOrigin> = Some(SettingOrigin::BuiltIn);

/// As a node stored a VM before there was a word for a VM that stays.
fn from_before(asked: Value) -> Completed {
    let now = resolve(asked.clone());
    let mut spec = serde_json::to_value(&now.spec).unwrap();
    let mut origins = now.origins;
    for path in ["persistent", "deleteAfterSeconds"] {
        spec.as_object_mut().unwrap().remove(path);
        origins.remove(path);
    }
    let built_in = FieldOrigin::from(SettingOrigin::BuiltIn);
    if asked.get("onExpire").is_none() {
        origins.insert("onExpire".to_owned(), built_in);
    }
    let said = json!({
        "onExpire": asked.get("onExpire").cloned().unwrap_or(json!("stop")),
        "ttlSeconds": asked.get("ttlSeconds"),
    });
    merge(&mut spec, said);
    if spec["onExpire"] == "delete" && spec["ttlSeconds"].is_null() {
        spec["ttlSeconds"] = json!(HOUR);
        origins.insert("ttlSeconds".to_owned(), built_in);
    }
    let spec: CompleteSpec = serde_json::from_value(spec).unwrap();
    assert_eq!(spec.persistent, None);
    Completed { spec, origins }
}

/// One of each kind that a node can have, with what it has to be.
fn vms() -> Vec<(Completed, Lifetime)> {
    let old = |asked| from_before(asked);
    let mut long = old(json!({ "onExpire": "delete", "ttlSeconds": HOUR }));
    let mut spec = serde_json::to_value(&long.spec).unwrap();
    spec["ttlSeconds"] = json!(YEARS);
    long.spec = serde_json::from_value(spec).unwrap();
    vec![
        (resolve(json!({})), stays(None)),
        (resolve(json!({ "persistent": true })), stays(None)),
        (resolve(json!({ "ttlSeconds": DAY })), stays(Some(DAY))),
        (resolve(json!({ "deleteAfterSeconds": DAY })), until(DAY)),
        (resolve(json!({ "onExpire": "delete" })), until(HOUR)),
        (resolve(json!({ "persistent": false })), unused(HOUR, WEEK)),
        (
            resolve(json!({ "idleTimeoutSeconds": 600, "keepStoppedSeconds": 0 })),
            unused(600, 0),
        ),
        (old(json!({})), stays(None)),
        (old(json!({ "onExpire": "stop" })), stays(None)),
        (old(json!({ "ttlSeconds": YEARS })), stays(Some(YEARS))),
        (old(json!({ "onExpire": "delete" })), until(HOUR)),
        (long, until(YEARS)),
    ]
}

/// Without what a change of something else may do.
fn of_lifetime(vm: &Completed) -> (Lifetime, bool, Option<Reach>, Origins) {
    let vm = vm.written_out();
    let mut origins = vm.origins;
    origins.remove("memory.mib");
    let spec = vm.spec;
    (spec.lifetime(), spec.protected(), spec.reach(), origins)
}

#[test]
fn a_vm_lives_as_long_as_its_spec_said_when_it_was_stored() {
    for (vm, lifetime) in vms() {
        assert_eq!(vm.spec.lifetime(), lifetime, "{vm:?}");
        let shown = vm.written_out();
        assert_eq!(shown.spec.lifetime(), lifetime, "{shown:?}");
        assert!(shown.spec.persistent.is_some(), "{shown:?}");
        assert_eq!(shown.spec.protected(), vm.spec.protected());
        assert_eq!(shown.written_out(), shown);
        // Only a stop time says what happens then.
        let is_repeated = shown.spec.on_expire.is_some();
        assert_eq!(is_repeated, shown.spec.ttl_seconds.is_some());
    }
}

#[test]
fn a_vm_from_before_goes_on_having_from_a_default_what_it_had_from_one() {
    let shown = |vm: Completed| vm.written_out();
    let vm = shown(from_before(json!({})));
    assert_eq!(origin(&vm, "persistent"), BUILT_IN);
    let vm = shown(from_before(json!({ "onExpire": "delete" })));
    assert_eq!(origin(&vm, "persistent"), None);
    assert_eq!(origin(&vm, "deleteAfterSeconds"), BUILT_IN);
    let vm = shown(from_before(
        json!({ "onExpire": "delete", "ttlSeconds": 60 }),
    ));
    assert_eq!(origin(&vm, "deleteAfterSeconds"), None);
    for path in vm.origins.keys() {
        assert!(!["onExpire", "ttlSeconds"].contains(&&**path));
    }
}

#[test]
fn a_change_of_something_else_leaves_the_lifetime() {
    let limits: SettingLimits =
        serde_json::from_value(json!({ "vm": { "ttlSeconds": 30 } })).unwrap();
    let later: VmDefaults =
        serde_json::from_value(json!({ "stop": { "gracefulTimeoutSeconds": 7 } })).unwrap();
    let levels = [Level::new(
        SettingOrigin::Fleet,
        Some(&later),
        Some(&limits),
    )];
    let memory = json!({ "memory": { "mib": 512 } });
    for (vm, lifetime) in vms() {
        let mut read = serde_json::to_value(vm.written_out().spec).unwrap();
        let same = parse(read.clone());
        merge(&mut read, memory.clone());
        let (edited, short) = (parse(read), parse(memory.clone()));
        for age in [0, 200 * DAY, 100 * YEARS] {
            let write = |change| {
                let changed =
                    roost_spec::rewrite(&vm, change, Asker::Person, &levels, Millis(age * 1000));
                changed.unwrap_or_else(|errors| panic!("{vm:?}: {errors:?}"))
            };
            for change in [
                SpecChange::Patch(&memory),
                SpecChange::Put(&short),
                SpecChange::Put(&edited),
                SpecChange::Declared(&short),
            ] {
                let after = write(change);
                assert_eq!(after.spec.memory().0, 512);
                assert_eq!(after.spec.lifetime(), lifetime, "{change:?}");
                assert_eq!(of_lifetime(&after), of_lifetime(&vm), "{change:?}");
            }
            // A new label is no change of the spec. Neither is what somebody read and wrote back.
            for change in [SpecChange::Patch(&json!({})), SpecChange::Put(&same)] {
                assert_eq!(write(change), vm);
            }
        }
    }
}

#[test]
fn what_nobody_said_is_filled_in() {
    for (asked, lifetime, from_default) in [
        (json!({}), stays(None), &["persistent"][..]),
        (json!({ "persistent": true }), stays(None), &[]),
        (json!({ "ttlSeconds": 60 }), stays(Some(60)), &[]),
        (json!({ "onExpire": "stop" }), stays(None), &[]),
        (
            json!({ "persistent": false }),
            unused(HOUR, WEEK),
            &["idleTimeoutSeconds", "keepStoppedSeconds"],
        ),
        (
            json!({ "idleTimeoutSeconds": 600 }),
            unused(600, WEEK),
            &["keepStoppedSeconds"],
        ),
        (
            json!({ "keepStoppedSeconds": 0 }),
            unused(HOUR, 0),
            &["idleTimeoutSeconds"],
        ),
        (json!({ "deleteAfterSeconds": 60 }), until(60), &[]),
        (
            json!({ "onExpire": "delete" }),
            until(HOUR),
            &["deleteAfterSeconds"],
        ),
        (
            json!({ "onExpire": "delete", "ttlSeconds": 60 }),
            until(60),
            &[],
        ),
        (
            json!({ "deleteAfterSeconds": 60, "idleTimeoutSeconds": 300 }),
            Lifetime::Ephemeral {
                idle: Some(300),
                keep_stopped: None,
                delete_after: Some(60),
            },
            &[],
        ),
    ] {
        let vm = resolve(asked.clone());
        assert_eq!(vm.spec.lifetime(), lifetime, "{asked}");
        for path in [
            "persistent",
            "idleTimeoutSeconds",
            "keepStoppedSeconds",
            "deleteAfterSeconds",
            "ttlSeconds",
            "onExpire",
        ] {
            let is_default = from_default.contains(&path);
            assert_eq!(origin(&vm, path), BUILT_IN.filter(|_| is_default), "{path}");
        }
        // The spec of a new VM says it in one way only.
        assert_eq!(vm.written_out(), vm);
    }
}

/// The hour of `onExpire: delete` is no choice, so no limit and no grant is in its way.
#[test]
fn the_hour_of_a_vm_that_is_to_be_deleted_is_cut() {
    let limits: SettingLimits =
        serde_json::from_value(json!({ "vm": { "ttlSeconds": 900 } })).unwrap();
    let levels = [Level::new(SettingOrigin::Fleet, None, Some(&limits))];
    let delete = json!({ "onExpire": "delete", "protected": false });
    for (asker, seconds, by) in [
        (Asker::Person, 900, CutBy::Fleet),
        (GUEST, 600, CutBy::Grant),
    ] {
        let vm = roost_spec::resolve(&parse(delete.clone()), asker, &levels).unwrap();
        assert_eq!(vm.spec.lifetime(), until(seconds));
        assert_eq!(vm.origins["deleteAfterSeconds"].cut_by, Some(by));

        let vm = roost_spec::resolve(&parse(json!({})), asker, &[]).unwrap();
        let change = SpecChange::Patch(&delete);
        let vm = roost_spec::rewrite(&vm, change, asker, &levels, Millis(0)).unwrap();
        assert_eq!(vm.spec.lifetime(), until(seconds));
    }
}

/// The names that programs from before the timers know.
#[test]
fn one_word_keeps_a_vm() {
    for (vm, lifetime) in vms() {
        let stop_after = match lifetime {
            Lifetime::Persistent { stop_after } => stop_after,
            Lifetime::Ephemeral { .. } => None,
        };
        for (keep, stop_after) in [
            (json!({ "persistent": true }), stop_after),
            (json!({ "persistent": true, "ttlSeconds": null }), None),
            (
                json!({ "persistent": true, "idleTimeoutSeconds": null }),
                stop_after,
            ),
            (json!({ "onExpire": "stop" }), stop_after),
            (json!({ "onExpire": "stop", "ttlSeconds": null }), None),
            (json!({ "onExpire": null }), stop_after),
            (json!({ "onExpire": null, "ttlSeconds": null }), None),
            (json!({ "persistent": true, "ttlSeconds": 60 }), Some(60)),
            (json!({ "ttlSeconds": 60 }), Some(60)),
        ] {
            let kept = patch(&vm, &keep);
            assert_eq!(kept.spec.lifetime(), stays(stop_after), "{keep}");
            if lifetime.is_ephemeral() {
                assert!(kept.spec.protected(), "{keep}");
                assert_eq!(origin(&kept, "protected"), BUILT_IN);
                assert_eq!(kept.spec.reach(), vm.spec.reach());
            } else {
                assert_eq!(kept.spec.protected(), vm.spec.protected());
            }
        }
    }
}

#[test]
fn a_patch_says_only_what_the_vm_shall_be() {
    let both = json!({ "persistent": false, "idleTimeoutSeconds": 600, "deleteAfterSeconds": 90 });
    let with_end = resolve(both);
    let idle = resolve(json!({ "idleTimeoutSeconds": 600, "keepStoppedSeconds": 90 }));
    let stops = resolve(json!({ "ttlSeconds": 60, "protected": false }));
    for (vm, change, after) in [
        (&stops, json!({ "persistent": false }), unused(HOUR, WEEK)),
        (&stops, json!({ "deleteAfterSeconds": 90 }), until(90)),
        // Its time is what somebody chose, whatever happens then.
        (&stops, json!({ "onExpire": "delete" }), until(60)),
        (
            &stops,
            json!({ "onExpire": "delete", "ttlSeconds": null }),
            until(HOUR),
        ),
        (&stops, json!({ "ttlSeconds": null }), stays(None)),
        (&stops, json!({ "persistent": null }), stays(Some(60))),
        (
            &idle,
            json!({ "idleTimeoutSeconds": null }),
            unused(HOUR, 90),
        ),
        (&idle, json!({ "idleTimeoutSeconds": 300 }), unused(300, 90)),
        (&idle, json!({ "persistent": false }), unused(600, 90)),
        (&idle, json!({ "persistent": null }), unused(600, 90)),
        (&idle, json!({ "ttlSeconds": null }), unused(600, 90)),
        (
            &idle,
            json!({ "onExpire": "delete" }),
            Lifetime::Ephemeral {
                idle: Some(600),
                keep_stopped: Some(90),
                delete_after: Some(HOUR),
            },
        ),
        (
            &with_end,
            json!({ "deleteAfterSeconds": null }),
            unused(600, WEEK),
        ),
        (&with_end, json!({ "idleTimeoutSeconds": null }), until(90)),
        (
            &with_end,
            json!({ "onExpire": "delete", "ttlSeconds": 30, "idleTimeoutSeconds": null }),
            until(30),
        ),
        (
            &with_end,
            json!({ "onExpire": "delete" }),
            Lifetime::Ephemeral {
                idle: Some(600),
                keep_stopped: None,
                delete_after: Some(90),
            },
        ),
        (
            &with_end,
            json!({ "onExpire": "delete", "ttlSeconds": null, "idleTimeoutSeconds": null }),
            until(HOUR),
        ),
    ] {
        let changed = patch(vm, &change);
        assert_eq!(changed.spec.lifetime(), after, "{change}");
        assert_eq!(patch(&changed, &change), changed, "{change} twice");
    }
    for (vm, change, problem) in [
        (
            &stops,
            json!({ "persistent": true, "idleTimeoutSeconds": 600 }),
            "idleTimeoutSeconds conflict",
        ),
        (
            &idle,
            json!({ "ttlSeconds": 60, "keepStoppedSeconds": 60 }),
            "ttlSeconds conflict",
        ),
        (
            &with_end,
            json!({ "onExpire": "stop", "deleteAfterSeconds": 60 }),
            "deleteAfterSeconds conflict",
        ),
        (
            &with_end,
            json!({ "persistent": true, "onExpire": "delete" }),
            "onExpire conflict",
        ),
    ] {
        assert_eq!(
            problems(rewrite(vm, SpecChange::Patch(&change))),
            [problem],
            "{change}"
        );
    }
}

#[test]
fn a_whole_spec_that_says_something_takes_away_what_it_leaves_out() {
    let chosen = json!({
        "idleTimeoutSeconds": 600, "keepStoppedSeconds": 90, "deleteAfterSeconds": 120,
    });
    let chosen = resolve(chosen);
    let by_default = resolve(json!({ "persistent": false }));
    let hour = resolve(json!({ "onExpire": "delete" }));
    let stops = resolve(json!({ "ttlSeconds": 60, "protected": false }));
    for (vm, asked, after) in [
        (&chosen, json!({ "persistent": false }), unused(HOUR, WEEK)),
        (
            &chosen,
            json!({ "idleTimeoutSeconds": 600 }),
            unused(600, WEEK),
        ),
        (&chosen, json!({ "deleteAfterSeconds": 120 }), until(120)),
        (&chosen, json!({ "persistent": true }), stays(None)),
        (&by_default, json!({ "deleteAfterSeconds": 60 }), until(60)),
        (
            &by_default,
            json!({ "keepStoppedSeconds": 60 }),
            unused(HOUR, 60),
        ),
        // It has these from a default, and a whole spec does not have to repeat that.
        (&hour, json!({ "persistent": false }), until(HOUR)),
        (&hour, json!({ "onExpire": "delete" }), until(HOUR)),
        (&stops, json!({ "persistent": true }), stays(None)),
        (&stops, json!({ "onExpire": "stop" }), stays(None)),
        (
            &stops,
            json!({ "onExpire": "delete", "protected": false }),
            until(HOUR),
        ),
    ] {
        let spec = parse(asked.clone());
        for change in [SpecChange::Put(&spec), SpecChange::Declared(&spec)] {
            let changed = rewrite(vm, change).unwrap();
            assert_eq!(changed.spec.lifetime(), after, "{asked}");
            assert_eq!(rewrite(&changed, change).unwrap(), changed, "{asked}");
        }
    }
}

/// A default that is another one by now must not reach a VM through its own request.
#[test]
fn a_timer_from_a_default_stays_when_the_vm_is_described_again() {
    let mut vm = resolve(json!({ "persistent": false }));
    let mut spec = serde_json::to_value(&vm.spec).unwrap();
    spec["idleTimeoutSeconds"] = json!(300);
    vm.spec = serde_json::from_value(spec).unwrap();
    let again = parse(json!({ "persistent": false }));
    for change in [SpecChange::Put(&again), SpecChange::Declared(&again)] {
        assert_eq!(rewrite(&vm, change).unwrap(), vm);
    }
}

/// Otherwise every VM of a manifest that was applied before would have a change.
#[test]
fn a_manifest_changes_no_vm_by_saying_that_it_stays() {
    let stays = parse(json!({ "persistent": true }));
    for vm in [resolve(json!({})), from_before(json!({}))] {
        assert_eq!(rewrite(&vm, SpecChange::Declared(&stays)).unwrap(), vm);
    }
    let stops = parse(json!({ "persistent": true, "ttlSeconds": 60 }));
    let vm = from_before(json!({ "ttlSeconds": 60 }));
    assert_eq!(rewrite(&vm, SpecChange::Declared(&stops)).unwrap(), vm);
}

#[test]
fn only_somebody_who_says_so_makes_a_protected_vm_ephemeral() {
    for vm in [
        resolve(json!({})),
        resolve(json!({ "persistent": true, "protected": true })),
        from_before(json!({})),
    ] {
        for change in [
            json!({ "persistent": false }),
            json!({ "idleTimeoutSeconds": 600 }),
            json!({ "deleteAfterSeconds": 60 }),
            json!({ "onExpire": "delete" }),
        ] {
            let spec = parse(change.clone());
            for change in [
                SpecChange::Patch(&change),
                SpecChange::Put(&spec),
                SpecChange::Declared(&spec),
            ] {
                let refused = problems(rewrite(&vm, change));
                assert_eq!(refused, ["protected conflict"], "{change:?}");
            }
            let mut change = change;
            change["protected"] = json!(false);
            let ephemeral = patch(&vm, &change);
            assert!(ephemeral.spec.lifetime().is_ephemeral());
            assert!(!ephemeral.spec.protected());
        }
    }
}

#[test]
fn a_vm_that_is_gone_soon_reaches_the_internet_only() {
    for (asked, reach) in [
        (json!({ "persistent": true, "ttlSeconds": 60 }), Reach::Lan),
        (json!({ "persistent": false }), Reach::Lan),
        (json!({ "keepStoppedSeconds": 1 }), Reach::Lan),
        (json!({ "keepStoppedSeconds": 0 }), Reach::Internet),
        (json!({ "deleteAfterSeconds": DAY }), Reach::Internet),
    ] {
        let vm = resolve(asked.clone());
        assert_eq!(vm.spec.reach(), Some(reach), "{asked}");
        // Another lifetime takes from it, and gives nothing.
        let mut asked = asked;
        asked["protected"] = json!(false);
        let had = resolve(json!({}));
        assert_eq!(patch(&had, &asked).spec.reach(), Some(reach), "{asked}");
        let had = resolve(json!({ "deleteAfterSeconds": HOUR }));
        let after = patch(&had, &asked);
        assert_eq!(after.spec.reach(), Some(Reach::Internet), "{asked}");
    }
}

#[test]
fn a_hard_end_is_at_most_90_days_away() {
    let far = ["deleteAfterSeconds out_of_range"];
    let asked = |seconds: u64| parse(json!({ "deleteAfterSeconds": seconds }));
    let new = |seconds, asker| roost_spec::resolve(&asked(seconds), asker, &[]);
    for asker in [Asker::Person, GUEST] {
        let vm = new(MAX_EPHEMERAL_SECONDS, asker).unwrap();
        assert_eq!(vm.spec.lifetime(), until(MAX_EPHEMERAL_SECONDS));
        assert_eq!(problems(new(MAX_EPHEMERAL_SECONDS + 1, asker)), far);
    }
    let old = parse(json!({ "onExpire": "delete", "ttlSeconds": YEARS }));
    let old = roost_spec::resolve(&old, Asker::Person, &[]);
    assert_eq!(problems(old), far);

    // It counts from the creation of the VM, which can be any time ago.
    for (vm, _) in vms() {
        for age in [0, 91 * DAY, YEARS + DAY] {
            let write = |seconds: u64| {
                let change = json!({ "deleteAfterSeconds": seconds, "protected": false });
                let change = SpecChange::Patch(&change);
                roost_spec::rewrite(&vm, change, Asker::Person, &[], Millis(age * 1000))
            };
            let soon = write(age + 2 * HOUR).unwrap();
            assert_eq!(soon.spec.lifetime().delete_after(), Some(age + 2 * HOUR));
            // Whoever computed it has another clock, and needed a moment.
            write(age + 90 * DAY + 60).unwrap();
            assert_eq!(problems(write(age + 91 * DAY)), far);
        }
    }

    let long = &vms().pop().unwrap().0;
    let shorter = json!({ "deleteAfterSeconds": YEARS - 1 });
    assert_eq!(problems(rewrite(long, SpecChange::Patch(&shorter))), far);
    let same = json!({ "deleteAfterSeconds": YEARS, "memory": { "mib": 512 } });
    assert_eq!(patch(long, &same).spec.lifetime(), until(YEARS));
}

#[test]
fn a_clone_lives_as_long_as_a_new_vm_may() {
    for (vm, lifetime) in vms() {
        let clone = vm.for_clone();
        let expected = match lifetime {
            Lifetime::Ephemeral {
                delete_after: Some(YEARS),
                ..
            } => until(MAX_EPHEMERAL_SECONDS),
            other => other,
        };
        assert_eq!(clone.spec.lifetime(), expected);
        assert_eq!(vm.spec.for_clone(), clone.spec.clone().into_inner());
        assert!(clone.spec.persistent.is_some());
        assert_eq!(clone.origins, vm.written_out().origins);
        // It is a VM that somebody could have asked for.
        let again = roost_spec::resolve(&clone.spec, Asker::Person, &[]).unwrap();
        assert_eq!(again.spec, clone.spec);
    }
}

#[test]
fn a_spec_that_says_nothing_of_its_lifetime_is_of_a_vm_that_stays() {
    for (spec, lifetime) in [
        (json!({}), stays(None)),
        (json!({ "ttlSeconds": 60 }), stays(Some(60))),
        (json!({ "onExpire": "delete" }), until(HOUR)),
    ] {
        let mut spec = parse(spec);
        write_out(&mut spec, &mut Origins::new());
        assert!(spec.persistent.is_some());
        assert_eq!(resolve(json!(spec)).spec.lifetime(), lifetime);
    }
}

#[test]
fn a_stored_spec_without_an_end_that_it_needs_is_damaged() {
    let full = resolve(json!({ "persistent": false })).spec;
    for (without, missing) in [
        (json!({ "persistent": null }), None),
        (
            json!({ "idleTimeoutSeconds": null }),
            Some("idleTimeoutSeconds"),
        ),
        (
            json!({ "keepStoppedSeconds": null }),
            Some("keepStoppedSeconds"),
        ),
        (
            json!({ "keepStoppedSeconds": null, "deleteAfterSeconds": 60 }),
            None,
        ),
        (
            json!({ "persistent": true, "idleTimeoutSeconds": null, "keepStoppedSeconds": null }),
            None,
        ),
        (
            json!({ "persistent": null, "idleTimeoutSeconds": null, "keepStoppedSeconds": null }),
            Some("persistent"),
        ),
        (
            json!({
                "persistent": null, "idleTimeoutSeconds": null, "keepStoppedSeconds": null,
                "onExpire": "delete",
            }),
            Some("deleteAfterSeconds"),
        ),
    ] {
        let mut stored = serde_json::to_value(&full).unwrap();
        merge(&mut stored, without);
        let read = CompleteSpec::try_from(parse(stored));
        assert_eq!(read.err().map(|error| error.path).as_deref(), missing);
    }
}

/// Any words, also those that contradict each other or take something back.
fn words() -> impl Strategy<Value = Value> {
    let seconds = || {
        prop_oneof![
            Just(json!(null)),
            Just(json!(0)),
            Just(json!(600)),
            Just(json!(HOUR))
        ]
    };
    let flag = || prop_oneof![Just(json!(null)), Just(json!(true)), Just(json!(false))];
    let end = prop_oneof![
        Just(json!(null)),
        Just(json!("stop")),
        Just(json!("delete"))
    ];
    let words = (
        prop::option::of(flag()),
        prop::option::of(seconds()),
        prop::option::of(seconds()),
        prop::option::of(seconds()),
        prop::option::of(seconds()),
        prop::option::of(end),
        prop::option::of(flag()),
    );
    words.prop_map(|(persistent, idle, keep, delete, ttl, end, protected)| {
        let words = [
            ("persistent", persistent),
            ("idleTimeoutSeconds", idle),
            ("keepStoppedSeconds", keep),
            ("deleteAfterSeconds", delete),
            ("ttlSeconds", ttl),
            ("onExpire", end),
            ("protected", protected),
        ];
        let said = words.into_iter();
        let said = said.filter_map(|(path, value)| Some((path.to_owned(), value?)));
        Value::Object(said.collect())
    })
}

proptest! {
    /// Whatever somebody does to a VM, there is an end to it if it is not persistent, and it is
    /// never protected from that.
    #[test]
    fn no_change_leaves_a_vm_that_nothing_would_ever_delete(
        kind in 0..12usize,
        changes in prop::collection::vec((words(), 0..3), 1..5),
    ) {
        let (mut vm, _) = vms().swap_remove(kind);
        for (change, how) in changes {
            let spec = parse(change.clone());
            let change = match how {
                0 => SpecChange::Patch(&change),
                1 => SpecChange::Put(&spec),
                _ => SpecChange::Declared(&spec),
            };
            let Ok(after) = rewrite(&vm, change) else {
                continue;
            };
            if let Lifetime::Ephemeral { idle, keep_stopped, delete_after } = after.spec.lifetime() {
                prop_assert!(delete_after.is_some() || (idle.is_some() && keep_stopped.is_some()));
                prop_assert!(!after.spec.protected());
                prop_assert_eq!(after.spec.ttl_seconds.filter(|_| after.spec.persistent.is_some()), None);
                // Nobody becomes ephemeral by a word that does not say so.
                if !vm.spec.lifetime().is_ephemeral() {
                    let says_so = spec.persistent == Some(false)
                        || spec.idle_timeout_seconds.is_some()
                        || spec.keep_stopped_seconds.is_some()
                        || spec.delete_after_seconds.is_some()
                        || spec.on_expire.is_some();
                    prop_assert!(says_so, "{change:?}");
                }
            }
            prop_assert_eq!(rewrite(&after, change), Ok(after.clone()));
            for path in after.written_out().origins.keys() {
                prop_assert!(!["onExpire", "ttlSeconds"].contains(&&**path));
            }
            vm = after;
        }
    }
}
