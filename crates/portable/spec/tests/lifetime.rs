//! How long a VM lives, whoever says it, however he says it and whatever becomes of the VM.
#![allow(clippy::unwrap_used)]

use proptest::prelude::*;
use roost_spec::{
    Asker, CompleteSpec, Completed, FieldError, Level, Lifetime, MAX_EPHEMERAL_SECONDS, NicSpec,
    SpecChange, VmSpec, code, merge, write_out,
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
        let mut asked = asked;
        asked["protected"] = json!(false);
        // Only a VM that was there to stay loses something, and none gets more.
        for (had, reach) in [
            (json!({}), reach),
            (json!({ "persistent": false }), Reach::Lan),
            (json!({ "keepStoppedSeconds": 0 }), Reach::Internet),
            (json!({ "deleteAfterSeconds": HOUR }), Reach::Internet),
        ] {
            let after = patch(&resolve(had.clone()), &asked);
            assert_eq!(after.spec.reach(), Some(reach), "{had} and then {asked}");
        }
    }
    // A whole spec that names no interface replaces the one that the VM had, whatever that was called.
    for name in ["lan", "wan"] {
        let had = resolve(json!({ "persistent": false, "nics": { name: {} } }));
        let ends = parse(json!({ "deleteAfterSeconds": 60 }));
        let after = rewrite(&had, SpecChange::Put(&ends)).unwrap();
        assert_eq!(after.spec.reach(), Some(Reach::Lan), "{name}");
        let stays = parse(json!({ "persistent": true }));
        let had = resolve(json!({ "deleteAfterSeconds": 60, "nics": { name: {} } }));
        let after = rewrite(&had, SpecChange::Put(&stays)).unwrap();
        assert_eq!(after.spec.reach(), Some(Reach::Internet), "{name}");
    }
}

#[test]
fn an_end_that_nobody_chose_takes_no_reach() {
    let lan = |vm: &Completed| {
        (
            vm.spec.reach().unwrap(),
            vm.origins["nics.lan.reach"].cut_by,
        )
    };
    let limits = json!({ "vm": { "persistent": false, "deleteAfterSeconds": HOUR } });
    let limits: SettingLimits = serde_json::from_value(limits).unwrap();
    let levels = [Level::new(SettingOrigin::Fleet, None, Some(&limits))];
    let resolve = |asked: &Value, asker, levels: &[Level<'_>]| {
        roost_spec::resolve(&parse(asked.clone()), asker, levels).unwrap()
    };
    for (asked, reach) in [
        (json!({}), Reach::Lan),
        (json!({ "keepStoppedSeconds": 60 }), Reach::Lan),
        (json!({ "keepStoppedSeconds": 0 }), Reach::Internet),
        (json!({ "deleteAfterSeconds": HOUR }), Reach::Internet),
        (json!({ "onExpire": "delete" }), Reach::Internet),
    ] {
        let vm = resolve(&asked, Asker::Person, &levels);
        assert_eq!(lan(&vm), (reach, None), "{asked}");
        // Whatever the end is, the grant allows no more than this.
        for most in [Reach::Internet, Reach::Lan, Reach::All] {
            let guest = Asker::Guest {
                persistent: false,
                max_ttl_seconds: HOUR,
                reach: most,
                cpu_weight: 100,
            };
            let cut = (most < reach).then_some(CutBy::Grant);
            for levels in [&[][..], &levels] {
                let vm = resolve(&asked, guest, levels);
                assert_eq!(lan(&vm), (reach.min(most), cut), "{asked}");
            }
        }
    }

    let vm = resolve(&json!({}), Asker::Person, &levels);
    let read = parse(serde_json::to_value(&vm.spec).unwrap());
    assert_eq!(rewrite(&vm, SpecChange::Put(&read)).unwrap(), vm);
    // Whoever moves the end chooses it, and still says nothing about the network.
    for change in [
        json!({ "cpu": { "vcpus": 1 } }),
        json!({ "persistent": true }),
        json!({ "deleteAfterSeconds": 60 }),
        json!({ "deleteAfterSeconds": null, "idleTimeoutSeconds": 600 }),
        json!({ "keepStoppedSeconds": 0 }),
    ] {
        let reach = Reach::Lan;
        let changed = patch(&vm, &change);
        assert_eq!(changed.spec.reach(), Some(reach), "{change}");
        let copies = [None, Some(true), Some(false)].map(|own| changed.copied(own, &levels));
        assert!(
            copies.iter().all(|copy| copy.spec.reach() <= Some(reach)),
            "{change}"
        );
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
fn a_copy_can_have_a_lifetime_of_its_own() {
    let limits = json!({ "vm": { "deleteAfterSeconds": DAY, "idleTimeoutSeconds": 600 } });
    let limits: SettingLimits = serde_json::from_value(limits).unwrap();
    let level = [Level::new(SettingOrigin::Fleet, None, Some(&limits))];
    let limited = Lifetime::Ephemeral {
        idle: Some(600),
        keep_stopped: None,
        delete_after: Some(DAY),
    };
    let reach = |vm: &Completed| vm.spec.nics().values().map(NicSpec::reach).max();
    for (vm, _) in vms() {
        for (persistent, levels, lifetime) in [
            (true, &[][..], stays(None)),
            (true, &level[..], stays(None)),
            (false, &[], unused(HOUR, WEEK)),
            (false, &level, limited),
        ] {
            let copy = vm.copied(Some(persistent), levels);
            assert_eq!(copy.spec.lifetime(), lifetime);
            let is_unprotected =
                vm.spec.protected == Some(false) && !vm.origins.contains_key("protected");
            assert_eq!(copy.spec.protected(), persistent && !is_unprotected);
            assert!(reach(&copy) <= reach(&vm));
            assert_eq!(origin(&copy, "persistent"), None);
            // It is a VM that somebody could have asked for.
            let again = roost_spec::resolve(&copy.spec, Asker::Person, levels).unwrap();
            assert_eq!(again.spec, copy.spec);
        }
        assert_eq!(vm.copied(None, &[]), vm.for_clone());
    }

    // What it lacks and a limit demands, nobody has chosen.
    let hour = resolve(json!({ "deleteAfterSeconds": HOUR }));
    let copy = hour.copied(None, &level);
    let expected = Lifetime::Ephemeral {
        idle: Some(600),
        keep_stopped: None,
        delete_after: Some(HOUR),
    };
    assert_eq!(copy.spec.lifetime(), expected);
    let of_limit = Some(SettingOrigin::Limit);
    assert_eq!(origin(&copy, "idleTimeoutSeconds"), of_limit);

    // What somebody opened stays open.
    for chosen in [Reach::Internet, Reach::Lan, Reach::All] {
        let nics = json!({ "nics": { "lan": { "reach": chosen } }, "protected": true });
        let copy = resolve(nics).copied(Some(false), &[]);
        assert_eq!(reach(&copy), Some(chosen));
        assert_eq!(origin(&copy, "nics.lan.reach"), None);
        assert!(!copy.spec.protected());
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

fn any_limits() -> impl Strategy<Value = SettingLimits> {
    let most = || prop::option::of(prop_oneof![Just(60_u64), Just(600), Just(DAY)]);
    let limits = (any::<bool>(), most(), most(), most(), most());
    limits.prop_map(|(ends, idle, keep, delete, ttl)| {
        let limits = json!({ "vm": {
            "persistent": ends.then_some(false),
            "idleTimeoutSeconds": idle, "keepStoppedSeconds": keep, "deleteAfterSeconds": delete,
            "ttlSeconds": ttl,
        } });
        serde_json::from_value(limits).unwrap()
    })
}

proptest! {
    /// Whatever somebody does to a VM, there is an end to it if it is not persistent, and it is
    /// never protected from that. Only a VM that stops being persistent reaches less, and none more.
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
            let is_ephemeral = |vm: &Completed| vm.spec.lifetime().is_ephemeral();
            let (had, reach) = (vm.spec.reach(), after.spec.reach());
            let may_lose = !is_ephemeral(&vm) && is_ephemeral(&after);
            prop_assert!(reach == had || may_lose && reach < had, "{had:?} and then {reach:?}");
            for path in after.written_out().origins.keys() {
                prop_assert!(!["onExpire", "ttlSeconds"].contains(&&**path));
            }
            vm = after;
        }
    }

    /// A VM can be older than a limit, and it has data by then.
    #[test]
    fn a_limit_takes_no_time_from_a_vm_that_exists_and_lets_nobody_have_more(
        kind in 0..12usize,
        changes in prop::collection::vec((words(), 0..3, any_limits()), 1..4),
    ) {
        let (mut vm, _) = vms().swap_remove(kind);
        for (words, how, limits) in changes {
            let levels = [Level::new(SettingOrigin::Fleet, None, Some(&limits))];
            let spec = parse(words.clone());
            let change = match how {
                0 => SpecChange::Patch(&words),
                1 => SpecChange::Put(&spec),
                _ => SpecChange::Declared(&spec),
            };
            let age = Millis(HOUR * 1000);
            let rewrite = |vm: &Completed| {
                roost_spec::rewrite(vm, change, Asker::Person, &levels, age)
            };
            let Ok(after) = rewrite(&vm) else {
                continue;
            };
            let (had, has) = (vm.spec.lifetime(), after.spec.lifetime());
            let says = |words_of: &[&str]| words_of.iter().any(|word| words.get(word).is_some());
            let end = ["deleteAfterSeconds", "ttlSeconds", "onExpire"];
            if !says(&ALL) && !says(&end) {
                prop_assert_eq!(had, has);
            }
            if has.delete_after().is_some() && has.delete_after() != had.delete_after() {
                prop_assert!(says(&end), "{had:?} and then {has:?}");
            }
            let timers = |lifetime| match lifetime {
                Lifetime::Ephemeral { idle, keep_stopped, delete_after } => {
                    [idle, keep_stopped, delete_after]
                }
                Lifetime::Persistent { .. } => [None; 3],
            };
            if has.is_ephemeral() {
                let most = [
                    limits.vm.idle_timeout_seconds,
                    limits.vm.keep_stopped_seconds,
                    limits.vm.delete_after_seconds,
                ];
                for ((had, has), most) in timers(had).into_iter().zip(timers(has)).zip(most) {
                    let is_within = most.is_none_or(|most| has.is_some_and(|has| has <= most));
                    let is_no_more = had == has || had.is_none_or(|had| has.is_some_and(|has| has < had));
                    prop_assert!(is_within || is_no_more, "{had:?} and then {has:?}");
                }
            } else if had.is_ephemeral() {
                prop_assert_ne!(limits.vm.persistent, Some(false));
            }
            prop_assert_eq!(rewrite(&after), Ok(after.clone()));
            vm = after;
        }
    }
}

/// The answers under one limit of the fleet.
fn under(limits: Value) -> impl Fn(Value) -> Result<Completed, Vec<FieldError>> {
    let limits: SettingLimits = serde_json::from_value(json!({ "vm": limits })).unwrap();
    move |asked| {
        let levels = [Level::new(SettingOrigin::Fleet, None, Some(&limits))];
        roost_spec::resolve(&parse(asked), Asker::Person, &levels)
    }
}

/// Whoever asks for it says nothing of an ephemeral VM.
#[test]
fn whoever_made_a_vm_ephemeral_is_named_if_it_cannot_be_protected() {
    let refusal = |refused: Result<Completed, Vec<FieldError>>| {
        let errors = refused.unwrap_err();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(
            (&*errors[0].path, &*errors[0].code),
            ("protected", "conflict")
        );
        errors[0].message.clone()
    };
    let limited = under(json!({ "persistent": false, "deleteAfterSeconds": DAY }));
    let by_limit = refusal(limited(json!({ "protected": true })));
    assert!(by_limit.contains("limits of the fleet"), "{by_limit}");
    let guest = Asker::Guest {
        persistent: false,
        max_ttl_seconds: HOUR,
        reach: Reach::Lan,
        cpu_weight: 100,
    };
    let by_grant = roost_spec::resolve(&parse(json!({ "protected": true })), guest, &[]);
    let by_grant = refusal(by_grant);
    assert!(by_grant.contains("limits of the grant"), "{by_grant}");
    for own in [
        json!({ "persistent": false, "protected": true }),
        json!({ "deleteAfterSeconds": 60, "protected": true }),
    ] {
        let own = refusal(limited(own));
        assert!(!own.contains("limits"), "{own}");
    }
}

const ALL: [&str; 4] = [
    "persistent",
    "idleTimeoutSeconds",
    "keepStoppedSeconds",
    "deleteAfterSeconds",
];

#[test]
fn a_limit_is_what_a_new_vm_gets_that_does_not_say_it() {
    let all = |idle, keep_stopped, delete_after| Lifetime::Ephemeral {
        idle,
        keep_stopped,
        delete_after,
    };
    let (never, soon) = (
        json!({ "persistent": false }),
        json!({ "deleteAfterSeconds": 600 }),
    );
    for (limits, asked, expected, filled) in [
        (never.clone(), json!({}), unused(HOUR, WEEK), &[][..]),
        (never.clone(), soon.clone(), until(600), &[]),
        (
            json!({ "persistent": false, "deleteAfterSeconds": DAY }),
            json!({}),
            until(DAY),
            &["deleteAfterSeconds"],
        ),
        // For a grant, a limit can be longer than any ephemeral VM lives.
        (
            json!({ "deleteAfterSeconds": 1000 * DAY }),
            never.clone(),
            until(90 * DAY),
            &["deleteAfterSeconds"],
        ),
        (
            json!({ "deleteAfterSeconds": DAY, "ttlSeconds": HOUR }),
            never.clone(),
            until(HOUR),
            &["deleteAfterSeconds"],
        ),
        (
            json!({ "deleteAfterSeconds": DAY }),
            json!({}),
            stays(None),
            &[],
        ),
        (
            json!({ "deleteAfterSeconds": 60 }),
            json!({ "onExpire": "delete" }),
            until(60),
            &[],
        ),
        (
            json!({ "idleTimeoutSeconds": 600 }),
            never.clone(),
            unused(600, WEEK),
            &[],
        ),
        (
            json!({ "idleTimeoutSeconds": DAY, "keepStoppedSeconds": 0 }),
            never,
            unused(HOUR, 0),
            &[],
        ),
        (
            json!({ "idleTimeoutSeconds": DAY, "keepStoppedSeconds": 0 }),
            soon,
            all(Some(DAY), Some(0), Some(600)),
            &["idleTimeoutSeconds", "keepStoppedSeconds"],
        ),
        (
            json!({ "deleteAfterSeconds": DAY }),
            json!({ "idleTimeoutSeconds": 600 }),
            all(Some(600), None, Some(DAY)),
            &["deleteAfterSeconds"],
        ),
        (
            json!({ "idleTimeoutSeconds": 600, "keepStoppedSeconds": 0 }),
            json!({}),
            stays(None),
            &[],
        ),
    ] {
        let vm = under(limits.clone())(asked.clone()).unwrap();
        assert_eq!(vm.spec.lifetime(), expected, "{limits} {asked}");
        for path in ALL {
            let is_filled = origin(&vm, path) == Some(SettingOrigin::Limit);
            assert_eq!(
                is_filled,
                filled.contains(&path),
                "{limits} {asked}: {path}"
            );
        }
    }
}

#[test]
fn nobody_gets_a_longer_life_than_a_limit_allows() {
    let never = json!({ "persistent": false });
    for (limits, asked, path) in [
        (never.clone(), json!({ "persistent": true }), "persistent"),
        (never.clone(), json!({ "ttlSeconds": 60 }), "persistent"),
        (never, json!({ "onExpire": "stop" }), "persistent"),
        (
            json!({ "idleTimeoutSeconds": 600 }),
            json!({ "idleTimeoutSeconds": 601 }),
            "idleTimeoutSeconds",
        ),
        (
            json!({ "keepStoppedSeconds": 0 }),
            json!({ "keepStoppedSeconds": 1 }),
            "keepStoppedSeconds",
        ),
        (
            json!({ "deleteAfterSeconds": 60 }),
            json!({ "deleteAfterSeconds": 61 }),
            "deleteAfterSeconds",
        ),
        (
            json!({ "deleteAfterSeconds": 60 }),
            json!({ "onExpire": "delete", "ttlSeconds": 61 }),
            "deleteAfterSeconds",
        ),
        // It says when the VM has to end, and is not filled in.
        (
            json!({ "persistent": false, "ttlSeconds": 60 }),
            json!({}),
            "deleteAfterSeconds",
        ),
    ] {
        let errors = under(limits.clone())(asked.clone()).unwrap_err();
        let errors: Vec<_> = errors
            .iter()
            .map(|error| (&*error.path, &*error.code))
            .collect();
        assert_eq!(errors, [(path, code::OVER_LIMIT)], "{limits} {asked}");
    }
}

/// The timers that it gets say that it is ephemeral, and still nobody chose that.
#[test]
fn whoever_takes_the_end_of_a_vm_back_twice_changes_it_once() {
    let limits = json!({ "vm": { "persistent": false } });
    let limits: SettingLimits = serde_json::from_value(limits).unwrap();
    let levels = [Level::new(SettingOrigin::Fleet, None, Some(&limits))];
    let vm = from_before(json!({ "onExpire": "delete" }));
    for nothing in [
        json!({ "deleteAfterSeconds": null, "persistent": null }),
        json!({ "deleteAfterSeconds": null, "persistent": null, "onExpire": null }),
    ] {
        let change = |vm: &Completed| {
            let change = SpecChange::Patch(&nothing);
            roost_spec::rewrite(vm, change, Asker::Person, &levels, Millis(0)).unwrap()
        };
        let once = change(&vm);
        assert_eq!(once.spec.lifetime(), unused(HOUR, WEEK), "{nothing}");
        let by_limit = once.origins["persistent"].cut_by;
        assert_eq!(by_limit, Some(CutBy::Fleet), "{nothing}");
        assert_eq!(change(&once), once, "{nothing}");
    }
}

/// A VM without the timer would have more than the limit allows, although it has an end.
#[test]
fn a_whole_spec_cannot_leave_out_a_timer_that_has_a_limit() {
    for timer in ["idleTimeoutSeconds", "keepStoppedSeconds"] {
        let vm = resolve(json!({ "deleteAfterSeconds": HOUR, timer: 600 }));
        let left_out = parse(json!({ "deleteAfterSeconds": HOUR }));
        let put = |limits: Value| {
            let limits: SettingLimits = serde_json::from_value(json!({ "vm": limits })).unwrap();
            let levels = [Level::new(SettingOrigin::Fleet, None, Some(&limits))];
            let change = SpecChange::Put(&left_out);
            roost_spec::rewrite(&vm, change, Asker::Person, &levels, Millis(0))
        };
        assert_eq!(put(json!({})).unwrap().spec.lifetime(), until(HOUR));
        let errors = put(json!({ timer: 600 })).unwrap_err();
        let paths: Vec<_> = errors.iter().map(|error| &*error.path).collect();
        assert_eq!(paths, [timer]);
    }
}

/// Also for a VM that takes back what it chose: a filled-in hard end could be over already.
#[test]
fn a_limit_for_the_life_of_a_vm_takes_nothing_from_one_that_exists() {
    let limits = json!({ "vm": {
        "persistent": false, "idleTimeoutSeconds": 600, "keepStoppedSeconds": 60,
        "deleteAfterSeconds": 3600,
    } });
    let limits: SettingLimits = serde_json::from_value(limits).unwrap();
    let change = |vm: &Completed, patch: Value| {
        let levels = [Level::new(SettingOrigin::Fleet, None, Some(&limits))];
        let change = SpecChange::Patch(&patch);
        roost_spec::rewrite(vm, change, Asker::Person, &levels, Millis(0))
    };
    for (asked, patch, expected) in [
        (json!({}), json!({ "cpu": { "vcpus": 1 } }), stays(None)),
        (json!({}), json!({ "persistent": null }), stays(None)),
        (json!({}), json!({ "ttlSeconds": 60 }), stays(Some(60))),
        (
            json!({ "ttlSeconds": 60 }),
            json!({ "ttlSeconds": null }),
            stays(None),
        ),
        (
            json!({ "persistent": true }),
            json!({ "persistent": false, "protected": false }),
            unused(600, 60),
        ),
        (
            json!({ "persistent": true }),
            json!({ "deleteAfterSeconds": 2 * HOUR, "protected": false }),
            until(2 * HOUR),
        ),
        (
            json!({ "persistent": false }),
            json!({ "cpu": { "vcpus": 1 } }),
            unused(HOUR, WEEK),
        ),
        (
            json!({ "persistent": false }),
            json!({ "keepStoppedSeconds": DAY }),
            unused(HOUR, DAY),
        ),
        (
            json!({ "deleteAfterSeconds": DAY }),
            json!({ "deleteAfterSeconds": 2 * HOUR }),
            until(2 * HOUR),
        ),
    ] {
        let vm = resolve(asked.clone());
        let changed = change(&vm, patch.clone()).unwrap();
        assert_eq!(changed.spec.lifetime(), expected, "{asked} {patch}");
    }
    for (asked, patch, paths) in [
        (
            json!({ "persistent": false }),
            json!({ "persistent": true }),
            &["persistent"][..],
        ),
        (
            json!({ "persistent": false }),
            json!({ "idleTimeoutSeconds": 2 * HOUR }),
            &["idleTimeoutSeconds"],
        ),
        (
            json!({ "keepStoppedSeconds": 0 }),
            json!({ "keepStoppedSeconds": 61 }),
            &["keepStoppedSeconds"],
        ),
        (
            json!({ "deleteAfterSeconds": DAY }),
            json!({ "deleteAfterSeconds": DAY + 1 }),
            &["deleteAfterSeconds"],
        ),
        // Whoever takes everything back gets no VM that stays.
        (
            json!({ "deleteAfterSeconds": DAY }),
            json!({ "deleteAfterSeconds": null, "persistent": null }),
            &["deleteAfterSeconds"],
        ),
    ] {
        let vm = resolve(asked.clone());
        let errors = change(&vm, patch.clone()).unwrap_err();
        let errors: Vec<_> = errors.iter().map(|error| &*error.path).collect();
        assert_eq!(errors, paths, "{asked} {patch}");
    }
    // A whole spec takes away what it leaves out, and so it would never be stopped as idle.
    let vm = resolve(json!({ "persistent": false }));
    let levels = [Level::new(SettingOrigin::Fleet, None, Some(&limits))];
    let asked = parse(json!({ "deleteAfterSeconds": HOUR }));
    let put = SpecChange::Put(&asked);
    let errors = roost_spec::rewrite(&vm, put, Asker::Person, &levels, Millis(0)).unwrap_err();
    let errors: Vec<_> = errors.iter().map(|error| &*error.path).collect();
    assert_eq!(errors, ["idleTimeoutSeconds", "keepStoppedSeconds"]);
}
