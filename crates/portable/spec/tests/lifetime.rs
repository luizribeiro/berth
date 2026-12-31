//! How long a VM lives, whoever says it, however he says it and whatever becomes of the VM.
#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;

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

const fn any_of(
    idle: Option<u64>,
    keep_stopped: Option<u64>,
    delete_after: Option<u64>,
) -> Lifetime {
    Lifetime::Ephemeral {
        idle,
        keep_stopped,
        delete_after,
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
    let mut today = parse(asked.clone());
    write_out(&mut today, &mut Origins::new());
    let now = resolve(json!(today));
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

/// As a node has made it of a request that said nothing, while every VM stayed by default.
fn stayed_by_default() -> Completed {
    let mut vm = resolve(json!({ "persistent": true }));
    let built_in = SettingOrigin::BuiltIn.into();
    vm.origins.insert("persistent".to_owned(), built_in);
    vm
}

/// One of each kind that a node can have, with what it has to be.
fn vms() -> Vec<(Completed, Lifetime)> {
    let old = |asked| from_before(asked);
    let mut long = old(json!({ "onExpire": "delete", "ttlSeconds": HOUR }));
    let mut spec = serde_json::to_value(&long.spec).unwrap();
    spec["ttlSeconds"] = json!(YEARS);
    long.spec = serde_json::from_value(spec).unwrap();
    vec![
        (stayed_by_default(), stays(None)),
        (resolve(json!({ "persistent": true })), stays(None)),
        (resolve(json!({ "ttlSeconds": DAY })), stays(Some(DAY))),
        (resolve(json!({ "deleteAfterSeconds": DAY })), until(DAY)),
        (
            resolve(json!({ "deleteAfterSeconds": DAY, "idleTimeoutSeconds": 600 })),
            any_of(Some(600), None, Some(DAY)),
        ),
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
        (
            json!({}),
            unused(HOUR, WEEK),
            &["persistent", "idleTimeoutSeconds", "keepStoppedSeconds"][..],
        ),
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

/// A script that says it would otherwise get a VM that stays, or one with another end.
#[test]
fn the_former_word_for_a_hard_end_is_refused_with_the_name_of_the_new_one() {
    let refusal = |refused: Result<Completed, Vec<FieldError>>| {
        let errors = refused.unwrap_err();
        let error = errors.iter().find(|error| error.path == "onExpire");
        let error = error.unwrap_or_else(|| panic!("{errors:?}"));
        assert_eq!(error.code, "unsupported");
        assert!(error.message.contains("deleteAfterSeconds"), "{error:?}");
        // Today's sends it only if a file says it, and an update does not help there.
        let older = "an older `roost` says this for `--delete-after`; update that one";
        assert!(error.message.ends_with(older), "{error:?}");
        errors.len()
    };
    for asked in [
        json!({ "onExpire": "delete" }),
        json!({ "onExpire": "delete", "ttlSeconds": 60 }),
        json!({ "onExpire": "delete", "persistent": true }),
        json!({ "onExpire": "delete", "persistent": false, "deleteAfterSeconds": 60 }),
        json!({ "onExpire": "delete", "idleTimeoutSeconds": 600 }),
    ] {
        let spec = parse(asked.clone());
        for asker in [Asker::Person, Asker::Manager, GUEST] {
            let new = roost_spec::resolve(&spec, asker, &[]);
            assert_eq!(refusal(new), 1, "{asked}");
        }
        for (vm, _) in vms() {
            for change in [
                SpecChange::Patch(&asked),
                SpecChange::Put(&spec),
                SpecChange::Declared(&spec),
            ] {
                refusal(rewrite(&vm, change));
            }
        }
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
            &with_end,
            json!({ "deleteAfterSeconds": null }),
            unused(600, WEEK),
        ),
        (&with_end, json!({ "idleTimeoutSeconds": null }), until(90)),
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
    let hour = from_before(json!({ "onExpire": "delete" }));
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
        (&stops, json!({ "persistent": true }), stays(None)),
        (&stops, json!({ "onExpire": "stop" }), stays(None)),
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
    for vm in [stayed_by_default(), from_before(json!({}))] {
        assert_eq!(rewrite(&vm, SpecChange::Declared(&stays)).unwrap(), vm);
    }
    let stops = parse(json!({ "persistent": true, "ttlSeconds": 60 }));
    let vm = from_before(json!({ "ttlSeconds": 60 }));
    assert_eq!(rewrite(&vm, SpecChange::Declared(&stops)).unwrap(), vm);
}

#[test]
fn only_somebody_who_says_so_makes_a_protected_vm_ephemeral() {
    for vm in [
        stayed_by_default(),
        resolve(json!({ "persistent": true, "protected": true })),
        from_before(json!({})),
    ] {
        for change in [
            json!({ "persistent": false }),
            json!({ "idleTimeoutSeconds": 600 }),
            json!({ "deleteAfterSeconds": 60 }),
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

/// To protect it is what somebody tries first who wants to keep a VM.
#[test]
fn whoever_protects_an_ephemeral_vm_hears_what_keeps_it() {
    let vm = resolve(json!({}));
    let asked = json!({ "protected": true });
    let refused = rewrite(&vm, SpecChange::Patch(&asked)).unwrap_err();
    assert_eq!(refused[0].path, "protected");
    let message = &refused[0].message;
    assert!(message.contains("persistent to true"), "{message}");
    let kept = patch(&vm, &json!({ "protected": true, "persistent": true }));
    assert!(kept.spec.protected() && !kept.spec.lifetime().is_ephemeral());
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
            (json!({ "persistent": true }), reach),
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
    let limited = any_of(Some(600), Some(WEEK), Some(DAY));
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
        let nics = json!({
            "nics": { "lan": { "reach": chosen } }, "persistent": true, "protected": true,
        });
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
        (json!({ "onExpire": "delete", "ttlSeconds": 60 }), until(60)),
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
    let built_in = |delete_after| any_of(Some(HOUR), Some(WEEK), Some(delete_after));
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
            built_in(DAY),
            &["deleteAfterSeconds"],
        ),
        // For a grant, a limit can be longer than any ephemeral VM lives.
        (
            json!({ "deleteAfterSeconds": 1000 * DAY }),
            never.clone(),
            built_in(90 * DAY),
            &["deleteAfterSeconds"],
        ),
        (
            json!({ "deleteAfterSeconds": DAY, "ttlSeconds": HOUR }),
            never.clone(),
            built_in(HOUR),
            &["deleteAfterSeconds"],
        ),
        (
            json!({ "deleteAfterSeconds": DAY }),
            json!({}),
            built_in(DAY),
            &["deleteAfterSeconds"],
        ),
        (
            json!({ "deleteAfterSeconds": DAY }),
            json!({ "persistent": true }),
            stays(None),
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
            any_of(Some(DAY), Some(0), Some(600)),
            &["idleTimeoutSeconds", "keepStoppedSeconds"],
        ),
        (
            json!({ "deleteAfterSeconds": DAY }),
            json!({ "idleTimeoutSeconds": 600 }),
            any_of(Some(600), Some(WEEK), Some(DAY)),
            &["deleteAfterSeconds"],
        ),
        (
            json!({ "idleTimeoutSeconds": 600, "keepStoppedSeconds": 0 }),
            json!({}),
            unused(600, 0),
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
            json!({ "deleteAfterSeconds": 61, "idleTimeoutSeconds": 600 }),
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
        assert_eq!(origin(&once, "persistent"), BUILT_IN, "{nothing}");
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
        (
            json!({ "persistent": true }),
            json!({ "cpu": { "vcpus": 1 } }),
            stays(None),
        ),
        (
            json!({ "persistent": true }),
            json!({ "persistent": null }),
            stays(None),
        ),
        (
            json!({ "persistent": true }),
            json!({ "ttlSeconds": 60 }),
            stays(Some(60)),
        ),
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

fn vm_defaults(defaults: Value) -> VmDefaults {
    serde_json::from_value(defaults).unwrap()
}

fn from(origin: SettingOrigin, cut_by: Option<CutBy>) -> FieldOrigin {
    FieldOrigin {
        from: origin,
        cut_by,
    }
}

/// The project goes before the fleet, and the fleet before what is built in.
#[test]
fn a_new_vm_lives_as_the_first_says_who_says_anything() {
    let nothing = || json!({});
    let ephemeral = || json!({ "persistent": false });
    let both =
        || json!({ "persistent": false, "idleTimeoutSeconds": 900, "keepStoppedSeconds": 60 });
    let (project, fleet) = (Some(SettingOrigin::Project), Some(SettingOrigin::Fleet));
    for (of_project, of_fleet, asked, lifetime, origins) in [
        (
            ephemeral(),
            nothing(),
            nothing(),
            unused(HOUR, WEEK),
            [project, BUILT_IN, BUILT_IN],
        ),
        (nothing(), both(), nothing(), unused(900, 60), [fleet; 3]),
        (
            json!({ "keepStoppedSeconds": 90 }),
            both(),
            nothing(),
            unused(900, 90),
            [fleet, fleet, project],
        ),
        (
            json!({ "persistent": true }),
            both(),
            nothing(),
            stays(None),
            [project, None, None],
        ),
        (
            ephemeral(),
            json!({ "persistent": true }),
            nothing(),
            unused(HOUR, WEEK),
            [project, BUILT_IN, BUILT_IN],
        ),
        // What the VM says goes before all of them.
        (
            both(),
            both(),
            json!({ "persistent": true }),
            stays(None),
            [None; 3],
        ),
        (
            both(),
            both(),
            json!({ "ttlSeconds": 60 }),
            stays(Some(60)),
            [None; 3],
        ),
        (
            both(),
            nothing(),
            json!({ "idleTimeoutSeconds": 300 }),
            unused(300, 60),
            [None, None, project],
        ),
        // The timers are there for whoever is ephemeral, whatever is the reason for that.
        (
            json!({ "idleTimeoutSeconds": 900 }),
            nothing(),
            nothing(),
            unused(900, WEEK),
            [BUILT_IN, project, BUILT_IN],
        ),
        (
            json!({ "idleTimeoutSeconds": 900 }),
            nothing(),
            ephemeral(),
            unused(900, WEEK),
            [None, project, BUILT_IN],
        ),
        (
            json!({ "idleTimeoutSeconds": 900 }),
            nothing(),
            json!({ "keepStoppedSeconds": 0 }),
            unused(900, 0),
            [None, project, None],
        ),
        // A hard end stands alone, as without any default.
        (
            both(),
            nothing(),
            json!({ "deleteAfterSeconds": DAY }),
            until(DAY),
            [None; 3],
        ),
    ] {
        let (of_project, of_fleet) = (vm_defaults(of_project), vm_defaults(of_fleet));
        let levels = [
            Level::new(SettingOrigin::Project, Some(&of_project), None),
            Level::new(SettingOrigin::Fleet, Some(&of_fleet), None),
        ];
        let vm = roost_spec::resolve(&parse(asked.clone()), Asker::Person, &levels).unwrap();
        assert_eq!(
            vm.spec.lifetime(),
            lifetime,
            "{of_project:?} {of_fleet:?} {asked}"
        );
        assert_eq!(vm.spec.protected(), !lifetime.is_ephemeral());
        let found = [ALL[0], ALL[1], ALL[2]].map(|path| origin(&vm, path));
        assert_eq!(found, origins, "{of_project:?} {of_fleet:?} {asked}");
    }
}

#[test]
fn a_limit_cuts_the_default_of_a_lifetime_and_says_so() {
    let defaults = vm_defaults(json!({ "idleTimeoutSeconds": 7200, "keepStoppedSeconds": 60 }));
    let stays_here = vm_defaults(json!({ "persistent": true }));
    let vm = |of_project: &VmDefaults, asked, asker, limits| {
        let limits: SettingLimits = serde_json::from_value(json!({ "vm": limits })).unwrap();
        let levels = [
            Level::new(SettingOrigin::Project, Some(of_project), None),
            Level::new(SettingOrigin::Fleet, Some(&defaults), Some(&limits)),
        ];
        roost_spec::resolve(&parse(asked), asker, &levels).unwrap()
    };
    let (project, fleet) = (SettingOrigin::Project, SettingOrigin::Fleet);
    let limits = json!({ "persistent": false, "idleTimeoutSeconds": 600 });
    let cut = vm(&stays_here, json!({}), Asker::Person, limits.clone());
    assert_eq!(cut.spec.lifetime(), unused(600, 60));
    let by = Some(CutBy::Fleet);
    assert_eq!(cut.origins["persistent"], from(project, by));
    assert_eq!(cut.origins["idleTimeoutSeconds"], from(fleet, by));
    assert_eq!(cut.origins["keepStoppedSeconds"], from(fleet, None));

    let guest = vm(&stays_here, json!({}), GUEST, json!({}));
    assert_eq!(
        guest.spec.lifetime(),
        any_of(Some(7200), Some(60), Some(600))
    );
    let by = Some(CutBy::Grant);
    assert_eq!(guest.origins["persistent"], from(project, by));
}

/// Otherwise a limit that shall end VMs would let one run for weeks that nobody uses.
#[test]
fn an_end_that_a_limit_fills_in_switches_no_timer_off() {
    let of_project = vm_defaults(json!({ "persistent": false, "idleTimeoutSeconds": 7200 }));
    let of_fleet = vm_defaults(json!({ "idleTimeoutSeconds": 900, "keepStoppedSeconds": 60 }));
    let nothing = vm_defaults(json!({}));
    let resolve = |[project, fleet]: [&VmDefaults; 2], asked: &Value, limits: &Value| {
        let limits: SettingLimits = serde_json::from_value(json!({ "vm": limits })).unwrap();
        let levels = [
            Level::new(SettingOrigin::Project, Some(project), None),
            Level::new(SettingOrigin::Fleet, Some(fleet), Some(&limits)),
        ];
        roost_spec::resolve(&parse(asked.clone()), Asker::Person, &levels).unwrap()
    };
    let both = [&of_project, &of_fleet];
    let goes = json!({ "persistent": false });
    let month = json!({ "deleteAfterSeconds": 30 * DAY });
    for (limit_idle, limit_keep, idle, keep_stopped) in [
        (None, None, 7200, 60),
        (Some(36000), None, 7200, 60),
        (Some(600), Some(30), 600, 30),
    ] {
        let limits = json!({
            "deleteAfterSeconds": 30 * DAY, "idleTimeoutSeconds": limit_idle,
            "keepStoppedSeconds": limit_keep,
        });
        for asked in [&json!({}), &goes] {
            let vm = resolve(both, asked, &limits);
            let expected = any_of(Some(idle), Some(keep_stopped), Some(30 * DAY));
            assert_eq!(vm.spec.lifetime(), expected, "{asked} under {limits}");
        }
        // Whoever names the end has said how the VM ends.
        let vm = resolve(both, &json!({ "deleteAfterSeconds": 500 }), &limits);
        let expected = any_of(limit_idle, limit_keep, Some(500));
        assert_eq!(vm.spec.lifetime(), expected, "under {limits}");
    }
    let vm = resolve(both, &json!({}), &month);
    let of_limit = from(SettingOrigin::Limit, Some(CutBy::Fleet));
    assert_eq!(vm.origins[ALL[1]], from(SettingOrigin::Project, None));
    assert_eq!(vm.origins[ALL[2]], from(SettingOrigin::Fleet, None));
    assert_eq!(vm.origins[ALL[3]], of_limit);

    let built_in = resolve([&nothing, &nothing], &goes, &month);
    let expected = any_of(Some(HOUR), Some(WEEK), Some(30 * DAY));
    assert_eq!(built_in.spec.lifetime(), expected);
    for path in [ALL[1], ALL[2]] {
        assert_eq!(built_in.origins[path], from(SettingOrigin::BuiltIn, None));
    }
    let one = resolve([&of_project, &nothing], &json!({}), &month);
    let expected = any_of(Some(7200), Some(WEEK), Some(30 * DAY));
    assert_eq!(one.spec.lifetime(), expected);
}

/// The work of a guest may not look like use. The node that runs its VM hears only of the end that the
/// home node decided on, and each node can have a limit of its own.
#[test]
fn a_guest_gets_no_built_in_timer_beside_a_hard_end() {
    let guest = |end: Option<u64>| Asker::Guest {
        persistent: end.is_none(),
        max_ttl_seconds: end.unwrap_or(u64::MAX),
        reach: Reach::All,
        cpu_weight: 100,
    };
    let limits = |end: Option<u64>, ttl: Option<u64>| -> SettingLimits {
        let limits = json!({ "deleteAfterSeconds": end, "ttlSeconds": ttl });
        serde_json::from_value(json!({ "vm": limits })).unwrap()
    };
    let asked = VmSpec::default();
    let ends = [None, Some(HOUR), Some(DAY), Some(100 * DAY)];
    let (mut shared, mut askers) = (Vec::new(), vec![Asker::Person]);
    for end in ends {
        shared.extend(ends.map(|ttl| limits(end, ttl)));
    }
    askers.extend(ends.map(guest));
    let mut seen = BTreeSet::new();
    for idle in [None, Some(900)] {
        let defaults = vm_defaults(json!({ "persistent": false, "idleTimeoutSeconds": idle }));
        for (asker, of_fleet) in askers
            .iter()
            .flat_map(|asker| shared.iter().map(move |limits| (*asker, limits)))
        {
            let fleet = Level::new(SettingOrigin::Fleet, Some(&defaults), Some(of_fleet));
            // Where every VM needs an end, one without it is refused.
            let Ok(at_home) = roost_spec::resolve(&asked, asker, &[fleet]) else {
                continue;
            };
            let there = match asker {
                Asker::Guest { .. } => guest(at_home.spec.lifetime().delete_after()),
                other => other,
            };
            let of_nodes = ends.map(|end| limits(end, None));
            let on_nodes = of_nodes.iter().map(|limits| {
                let node = Level::new(SettingOrigin::Node, None, Some(limits));
                roost_spec::resolve(&asked, there, &[node, fleet]).unwrap()
            });
            for vm in on_nodes.chain([at_home]) {
                let end = vm.spec.lifetime().delete_after();
                let has_built_in = asker == Asker::Person || end.is_none();
                let [hour, week] = [HOUR, WEEK].map(|usual| has_built_in.then_some(usual));
                let expected = any_of(idle.or(hour), week, end);
                let what = format!("{asker:?} under {:?}", of_fleet.vm);
                assert_eq!(vm.spec.lifetime(), expected, "{what}");
                seen.insert((asker == Asker::Person, end.is_some()));
            }
        }
    }
    assert_eq!(seen.len(), 4);
}

/// So no default that somebody sets later stops a worker that is there.
#[test]
fn a_vm_with_an_end_gets_no_timer_from_a_later_default() {
    let before = roost_spec::resolve(&VmSpec::default(), GUEST, &[]).unwrap();
    assert_eq!(before.spec.lifetime(), until(600));
    let later = vm_defaults(json!({ "idleTimeoutSeconds": 7200, "keepStoppedSeconds": 60 }));
    let levels = [Level::new(SettingOrigin::Fleet, Some(&later), None)];
    let more = SpecChange::Patch(&json!({ "memory": { "mib": 512 } }));
    let after = roost_spec::rewrite(&before, more, Asker::Person, &levels, Millis(0));
    assert_eq!(after.unwrap().spec.lifetime(), until(600));
}

/// What declares its VMs would make one that ended again, without its data.
#[test]
fn a_manager_that_says_nothing_wants_a_vm_that_stays() {
    let goes = vm_defaults(json!({ "persistent": false, "idleTimeoutSeconds": 900 }));
    let nothing = vm_defaults(json!({}));
    for defaults in [&nothing, &goes] {
        let levels = [Level::new(SettingOrigin::Fleet, Some(defaults), None)];
        let made = |asked| roost_spec::resolve(&parse(asked), Asker::Manager, &levels).unwrap();
        let web = made(json!({}));
        assert_eq!(web.spec.lifetime(), stays(None));
        assert!(web.spec.protected());
        // As if the request had said it, which is what a manifest does.
        assert_eq!(origin(&web, "persistent"), None);
        assert_eq!(web, made(json!({ "persistent": true })));
        for said in [
            json!({ "persistent": false }),
            json!({ "keepStoppedSeconds": 60 }),
            json!({ "deleteAfterSeconds": 60 }),
            json!({ "ttlSeconds": 60 }),
        ] {
            let by_person = roost_spec::resolve(&parse(said.clone()), Asker::Person, &levels);
            assert_eq!(made(said), by_person.unwrap());
        }
        let silent = SpecChange::Put(&VmSpec::default());
        let again = roost_spec::rewrite(&web, silent, Asker::Person, &levels, Millis(0));
        assert_eq!(again, Ok(web));
    }
    let limits = json!({ "vm": { "persistent": false } });
    let limits: SettingLimits = serde_json::from_value(limits).unwrap();
    let levels = [Level::new(SettingOrigin::Fleet, Some(&goes), Some(&limits))];
    let refused = roost_spec::resolve(&VmSpec::default(), Asker::Manager, &levels);
    assert_eq!(problems(refused), ["persistent over_limit"]);
}

#[test]
fn whoever_protects_a_vm_hears_that_a_default_makes_it_ephemeral() {
    let ephemeral = vm_defaults(json!({ "persistent": false }));
    let of_project = Level::new(SettingOrigin::Project, Some(&ephemeral), None);
    for levels in [&[][..], &[of_project]] {
        let resolve = |asked| roost_spec::resolve(&parse(asked), Asker::Person, levels);
        let errors = resolve(json!({ "protected": true })).unwrap_err();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(
            (&*errors[0].path, &*errors[0].code),
            ("protected", "conflict")
        );
        assert!(
            errors[0].message.contains("`persistent: true`"),
            "{errors:?}"
        );
        let kept = resolve(json!({ "protected": true, "persistent": true })).unwrap();
        assert!(kept.spec.protected());
    }
}

/// Nobody can trust what is thrown away as soon as it stops, whoever says that it is.
#[test]
fn a_vm_that_is_deleted_when_it_stops_reaches_the_internet_only() {
    let defaults = vm_defaults(json!({ "keepStoppedSeconds": 0 }));
    let levels = [Level::new(SettingOrigin::Fleet, Some(&defaults), None)];
    for (asked, reach) in [
        (json!({ "persistent": false }), Reach::Internet),
        (json!({}), Reach::Internet),
        (json!({ "keepStoppedSeconds": 60 }), Reach::Lan),
        (json!({ "persistent": true }), Reach::Lan),
    ] {
        let vm = roost_spec::resolve(&parse(asked), Asker::Person, &levels).unwrap();
        assert_eq!(vm.spec.reach(), Some(reach));
    }
}

/// As a node reads what it or another one has stored: before a VM moves, or when a backup comes back.
#[test]
fn no_default_says_anything_about_a_spec_that_is_complete() {
    let defaults =
        json!({ "persistent": false, "idleTimeoutSeconds": 900, "keepStoppedSeconds": 60 });
    let defaults = vm_defaults(defaults);
    let levels = [Level::new(SettingOrigin::Project, Some(&defaults), None)];
    for (vm, lifetime) in vms() {
        if lifetime == until(YEARS) {
            continue;
        }
        let mut specs = vec![vm.written_out().spec];
        // An ephemeral VM cannot move, and a backup is written out before anybody resolves it.
        if !lifetime.is_ephemeral() {
            specs.push(vm.spec);
        }
        for spec in specs {
            let again = roost_spec::resolve(&spec, Asker::Person, &levels).unwrap();
            assert_eq!(again.spec.lifetime(), lifetime, "{spec:?}");
        }
    }
}

#[test]
fn a_copy_gets_todays_defaults_only_for_a_lifetime_of_its_own() {
    let defaults =
        json!({ "persistent": false, "idleTimeoutSeconds": 900, "keepStoppedSeconds": 60 });
    let defaults = vm_defaults(defaults);
    let levels = [Level::new(SettingOrigin::Project, Some(&defaults), None)];
    for (vm, _) in vms() {
        assert_eq!(vm.copied(None, &levels), vm.for_clone());
        let kept = vm.copied(Some(true), &levels);
        assert_eq!(kept.spec.lifetime(), stays(None));
        let ends = vm.copied(Some(false), &levels);
        assert_eq!(ends.spec.lifetime(), unused(900, 60));
        assert_eq!(origin(&ends, "persistent"), None);
        let project = Some(SettingOrigin::Project);
        assert_eq!(origin(&ends, "idleTimeoutSeconds"), project);
    }
}

#[test]
fn a_default_that_no_vm_may_have_is_refused() {
    for (defaults, path) in [
        (json!({ "idleTimeoutSeconds": 299 }), "idleTimeoutSeconds"),
        // Also where it only holds for a VM that says itself that it is ephemeral.
        (
            json!({ "persistent": true, "idleTimeoutSeconds": 299 }),
            "idleTimeoutSeconds",
        ),
        (
            json!({ "persistent": false, "keepStoppedSeconds": 91 * DAY }),
            "keepStoppedSeconds",
        ),
    ] {
        let mut defaults = vm_defaults(defaults);
        let errors = roost_spec::validate_defaults(&defaults).unwrap_err();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!((&*errors[0].path, &*errors[0].code), (path, "out_of_range"));
        // A later version may allow it. Whoever creates a VM here must not be refused for that.
        let persistent = defaults.persistent;
        assert_eq!(roost_spec::drop_unusable(&mut defaults), [path]);
        assert_eq!(
            defaults,
            VmDefaults {
                persistent,
                ..VmDefaults::default()
            }
        );
    }
    for defaults in [
        json!({ "persistent": true }),
        json!({ "persistent": false, "idleTimeoutSeconds": 300, "keepStoppedSeconds": 0 }),
        json!({ "idleTimeoutSeconds": MAX_EPHEMERAL_SECONDS, "keepStoppedSeconds": MAX_EPHEMERAL_SECONDS }),
    ] {
        roost_spec::validate_defaults(&vm_defaults(defaults)).unwrap();
    }
}

fn any_defaults() -> impl Strategy<Value = VmDefaults> {
    let seconds = || prop::option::of(prop_oneof![Just(300_u64), Just(900), Just(DAY)]);
    let defaults = (prop::option::of(any::<bool>()), seconds(), seconds());
    defaults.prop_map(|(persistent, idle, keep)| {
        vm_defaults(json!({
            "persistent": persistent, "idleTimeoutSeconds": idle, "keepStoppedSeconds": keep,
        }))
    })
}

proptest! {
    /// Somebody may have set, changed or removed any default since the VM was made.
    #[test]
    fn no_default_changes_how_long_a_vm_lives_that_exists(
        kind in 0..13usize,
        then in any_defaults(),
        changes in prop::collection::vec((words(), 0..3, any_defaults(), any_limits(), any::<bool>()), 1..5),
    ) {
        let levels = [Level::new(SettingOrigin::Project, Some(&then), None)];
        let made = roost_spec::resolve(&parse(json!({})), Asker::Person, &levels).unwrap();
        let mut all = vms();
        all.push((made, stays(None)));
        let (mut vm, _) = all.swap_remove(kind);
        for (words, how, now, limits, is_limited) in changes {
            let limits = is_limited.then_some(&limits);
            let levels = [Level::new(SettingOrigin::Fleet, Some(&now), limits)];
            let spec = parse(words.clone());
            let change = match how {
                0 => SpecChange::Patch(&words),
                1 => SpecChange::Put(&spec),
                _ => SpecChange::Declared(&spec),
            };
            let write = |vm: &Completed, levels: &[Level<'_>]| {
                roost_spec::rewrite(vm, change, Asker::Person, levels, Millis(HOUR * 1000))
            };
            let Ok(after) = write(&vm, &levels) else {
                continue;
            };
            let (had, has) = (vm.spec.lifetime(), after.spec.lifetime());
            let is_said = |word: &&str| words.get(*word).is_some_and(|said| !said.is_null());
            let (ends, says) = (
                spec.persistent == Some(false) || ALL[1..].iter().any(is_said),
                ALL.iter().chain(&["ttlSeconds", "onExpire"]).any(|word| words.get(word).is_some()),
            );
            if !says {
                prop_assert_eq!(had, has);
            }
            if !had.is_ephemeral() && has.is_ephemeral() {
                prop_assert!(ends, "{now:?} {change:?}");
            }
            // Only what the VM lacks or somebody took back comes from the default of today.
            for (path, had, has) in [
                (ALL[1], had.idle(), has.idle()),
                (ALL[2], had.keep_stopped(), has.keep_stopped()),
            ] {
                let is_new = had != has && origin(&after, path) == Some(SettingOrigin::Fleet);
                let was_chosen = had.is_none() || origin(&vm, path).is_none();
                let is_taken_back = words.get(path).is_some_and(Value::is_null);
                prop_assert!(!is_new || was_chosen || is_taken_back, "{path} {now:?} {change:?}");
            }
            // Another default later is no reason to change it either.
            prop_assert_eq!(write(&after, &levels), Ok(after.clone()));
            vm = after;
        }
    }
}

/// A form that somebody sends with an empty field says nothing against the VM.
#[test]
fn no_default_makes_a_vm_ephemeral_that_stays() {
    let now = vm_defaults(json!({ "persistent": false }));
    let levels = [Level::new(SettingOrigin::Fleet, Some(&now), None)];
    let nothing = json!({ "persistent": null, "protected": false });
    for vm in [
        stayed_by_default(),
        resolve(json!({ "persistent": true })),
        from_before(json!({})),
    ] {
        let change = SpecChange::Patch(&nothing);
        let write = |vm: &Completed| {
            roost_spec::rewrite(vm, change, Asker::Person, &levels, Millis(0)).unwrap()
        };
        let after = write(&vm);
        assert_eq!(after.spec.lifetime(), stays(None));
        // It is not from the default, and so it is the VM that says it.
        assert_eq!(origin(&after, "persistent"), None);
        assert_eq!(write(&after), after);
    }
    // One that is ephemeral already gets what a new one would get.
    let vm = resolve(json!({ "idleTimeoutSeconds": 600 }));
    let all = json!({ "persistent": null, "idleTimeoutSeconds": null, "keepStoppedSeconds": null });
    let change = SpecChange::Patch(&all);
    for (now, lifetime) in [
        (
            json!({ "persistent": false, "keepStoppedSeconds": 60 }),
            unused(HOUR, 60),
        ),
        (json!({ "persistent": true }), stays(None)),
    ] {
        let now = vm_defaults(now);
        let levels = [Level::new(SettingOrigin::Fleet, Some(&now), None)];
        let after = roost_spec::rewrite(&vm, change, Asker::Person, &levels, Millis(0)).unwrap();
        assert_eq!(after.spec.lifetime(), lifetime);
    }
}
