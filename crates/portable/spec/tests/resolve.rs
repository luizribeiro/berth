#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;

use proptest::prelude::*;
use roost_spec::{
    Asker, CompleteSpec, Completed, FieldError, Level, Lifetime, NicSpec, PlacementSpec,
    RunStrategy, SpecChange, VmSize, VmSpec, code, grown_over_limit, merge, over_limit, validate,
    validate_limits,
};
use roost_types::{
    AgentInstall, AgentLimits, Autostart, CutBy, FieldOrigin, GiB, MiB, Millis, Name,
    PerNodeLimits, Reach, SettingLimits, SettingOrigin, VmDefaults, VmLimits,
};
use serde_json::{Value, json};

fn parse(spec: Value) -> VmSpec {
    serde_json::from_value(spec).unwrap()
}

fn stops_after(seconds: u32) -> VmDefaults {
    serde_json::from_value(json!({ "stop": { "gracefulTimeoutSeconds": seconds } })).unwrap()
}

fn project(defaults: &VmDefaults) -> [Level<'_>; 1] {
    [Level::new(SettingOrigin::Project, Some(defaults), None)]
}

fn resolve(asked: &VmSpec, levels: &[Level<'_>]) -> Result<Completed, Vec<FieldError>> {
    roost_spec::resolve(asked, Asker::Person, levels)
}

fn rewrite(
    stored: &Completed,
    change: SpecChange<'_>,
    levels: &[Level<'_>],
) -> Result<Completed, Vec<FieldError>> {
    roost_spec::rewrite(stored, change, Asker::Person, levels, Millis(0))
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
    assert_eq!(vm.spec.run_strategy(), RunStrategy::RerunOnFailure);
    let nics = serde_json::to_value(vm.spec.nics()).unwrap();
    assert_eq!(
        nics,
        json!({ "lan": { "network": "user", "reach": "lan", "forwards": {} } })
    );
    let built_in = FieldOrigin::from(SettingOrigin::BuiltIn);
    assert!(vm.origins.values().all(|origin| *origin == built_in));
    assert_eq!(vm.spec.autostart(), None);
    assert_eq!(
        vm.spec.lifetime(),
        Lifetime::Persistent { stop_after: None }
    );
    assert!(vm.spec.protected() && !vm.spec.nested());
    assert!(vm.spec.installs_agent());
    assert_eq!(vm.spec.cpu_weight(), 100);
    assert_eq!(vm.origins.len(), 13);
}

#[test]
fn the_first_level_that_has_a_value_decides() {
    let (long, short) = (stops_after(600), stops_after(60));
    let nothing = VmDefaults::default();
    let resolve = |spec: Value, first| {
        let levels = [
            (SettingOrigin::Project, first),
            (SettingOrigin::Fleet, &short),
        ];
        let levels = levels.map(|(origin, defaults)| Level::new(origin, Some(defaults), None));
        let vm = resolve(&parse(spec), &levels).unwrap();
        (vm.spec.graceful_timeout_seconds(), from(&vm, GRACEFUL))
    };
    let expected = (600, Some(SettingOrigin::Project));
    assert_eq!(resolve(json!({}), &long), expected);
    let expected = (60, Some(SettingOrigin::Fleet));
    assert_eq!(resolve(json!({}), &nothing), expected);
    let own = json!({ "stop": { "gracefulTimeoutSeconds": 5 } });
    assert_eq!(resolve(own, &long), (5, None));
}

fn limits_of(vm: Value) -> SettingLimits {
    serde_json::from_value(json!({ "vm": vm })).unwrap()
}

/// What is refused and by which level, in the words for the person who asked.
fn refused(result: Result<Completed, Vec<FieldError>>) -> Vec<String> {
    let errors = result.unwrap_err();
    errors.iter().map(ToString::to_string).collect()
}

#[test]
fn the_strictest_limit_counts_for_what_somebody_says() {
    let of_project = limits_of(json!({ "vcpus": 4, "memoryMib": 8192, "diskGib": 30 }));
    let of_node = limits_of(json!({ "vcpus": 8, "memoryMib": 1024 }));
    let of_fleet = limits_of(json!({ "vcpus": 6, "diskGib": 20, "ttlSeconds": 3600 }));
    let levels = [
        Level::new(SettingOrigin::Project, None, Some(&of_project)),
        Level::new(SettingOrigin::Node, None, Some(&of_node)),
        Level::new(SettingOrigin::Fleet, None, Some(&of_fleet)),
    ];
    let disk = |size| json!({ "source": "blank", "size": size });
    let fits = json!({
        "cpu": { "vcpus": 4 },
        "memory": { "mib": 1024 },
        "disks": { "root": disk(10), "data": disk(10) },
        "ttlSeconds": 3600,
    });
    let vm = resolve(&parse(fits), &levels).unwrap();
    assert!(vm.origins.values().all(|origin| origin.cut_by.is_none()));

    let large = json!({
        "cpu": { "vcpus": 5 },
        "memory": { "mib": 1025 },
        "disks": { "root": disk(10), "data": disk(11) },
    });
    assert_eq!(
        refused(resolve(&parse(large), &levels)),
        [
            "cpu.vcpus: the limits that the fleet has for the project allow at most 4 for one VM",
            "memory.mib: the limits of the node allow at most 1024 MiB for one VM",
            "disks: the limits of the fleet allow at most 20 GiB for the disks of one VM together, \
             and not 21",
            "ttlSeconds: the limits of the fleet allow no VM without an end, and at most 1h for one VM",
        ]
    );
}

#[test]
fn a_default_is_cut_to_the_strictest_limit() {
    let of_project = limits_of(json!({ "memoryMib": 1024, "ttlSeconds": 600, "cpuWeight": 80 }));
    let of_fleet = limits_of(json!({ "vcpus": 1, "memoryMib": 1536, "ttlSeconds": 600 }));
    let levels = [
        Level::new(SettingOrigin::Project, None, Some(&of_project)),
        Level::new(SettingOrigin::Fleet, None, Some(&of_fleet)),
    ];
    let delete = parse(json!({ "onExpire": "delete" }));
    let vm = resolve(&delete, &levels).unwrap();
    assert_eq!((vm.spec.vcpus(), vm.spec.memory()), (1, MiB(1024)));
    assert_eq!(vm.spec.lifetime().delete_after(), Some(600));
    let cut = |vm: &Completed, path| {
        let origin = vm.origins[path];
        assert_eq!(origin.from, SettingOrigin::BuiltIn);
        origin.cut_by
    };
    assert_eq!(cut(&vm, "cpu.vcpus"), Some(CutBy::Fleet));
    assert_eq!(cut(&vm, "memory.mib"), Some(CutBy::Project));
    assert_eq!(cut(&vm, "deleteAfterSeconds"), Some(CutBy::Project));
    let weight = |vm: &Completed| (vm.spec.cpu_weight(), cut(vm, "cpu.weight"));
    assert_eq!(weight(&vm), (80, Some(CutBy::Project)));
    let light = Asker::Guest {
        persistent: true,
        max_ttl_seconds: 600,
        reach: Reach::All,
        cpu_weight: 10,
    };
    let vm = roost_spec::resolve(&delete, light, &levels).unwrap();
    assert_eq!(weight(&vm), (10, Some(CutBy::Grant)));

    let guest = |max_ttl_seconds| {
        let asker = Asker::Guest {
            persistent: true,
            max_ttl_seconds,
            reach: Reach::All,
            cpu_weight: 100,
        };
        let vm = roost_spec::resolve(&delete, asker, &levels).unwrap();
        let end = vm.spec.lifetime().delete_after();
        (end, cut(&vm, "deleteAfterSeconds"))
    };
    assert_eq!(guest(60), (Some(60), Some(CutBy::Grant)));
    assert_eq!(guest(600), (Some(600), Some(CutBy::Project)));
}

#[test]
fn a_limit_that_came_later_only_keeps_a_vm_from_growing() {
    let spec = json!({ "cpu": { "vcpus": 8 }, "memory": { "mib": 4096 } });
    let vm = resolve(&parse(spec), &[]).unwrap();
    let limits = limits_of(json!({ "vcpus": 4, "memoryMib": 1024, "ttlSeconds": 3600 }));
    let levels = [Level::new(SettingOrigin::Fleet, None, Some(&limits))];
    let try_patch = |vm: &Completed, patch| rewrite(vm, SpecChange::Patch(&patch), &levels);

    let other = try_patch(&vm, json!({ "runStrategy": "manual" })).unwrap();
    assert_eq!((other.spec.vcpus(), other.spec.ttl_seconds), (8, None));
    let less = try_patch(&vm, json!({ "cpu": { "vcpus": 6 }, "ttlSeconds": 7200 })).unwrap();
    assert_eq!((less.spec.vcpus(), less.spec.ttl_seconds), (6, Some(7200)));
    for (more, path) in [
        (json!({ "cpu": { "vcpus": 7 } }), "cpu.vcpus"),
        (json!({ "memory": { "mib": 4097 } }), "memory.mib"),
        (json!({ "ttlSeconds": 7201 }), "ttlSeconds"),
        (json!({ "ttlSeconds": null }), "ttlSeconds"),
    ] {
        let errors = try_patch(&less, more).unwrap_err();
        assert_eq!((&*errors[0].path, errors.len()), (path, 1));
        assert_eq!(errors[0].code, code::OVER_LIMIT);
    }
    // Whoever takes a choice back gets what a new VM gets.
    let reset = try_patch(&less, json!({ "cpu": null, "memory": null })).unwrap();
    assert_eq!((reset.spec.vcpus(), reset.spec.memory()), (2, MiB(1024)));
    assert_eq!(reset.origins["memory.mib"].cut_by, Some(CutBy::Fleet));
}

#[test]
fn disks_are_compared_together_once_somebody_knows_them() {
    let limits = limits_of(json!({ "diskGib": 20 }));
    let levels = [Level::new(SettingOrigin::Project, None, Some(&limits))];
    let vm = resolve(&VmSpec::default(), &levels).unwrap();
    let size = |disk: Option<u64>| VmSize::of(&vm.spec, disk.map(GiB));
    let grows = |before: Option<u64>, after| {
        !grown_over_limit(Some(&size(before)), &size(after), &levels).is_empty()
    };
    assert!(over_limit(&size(None), &levels).is_empty());
    assert!(over_limit(&size(Some(20)), &levels).is_empty());
    assert_eq!(over_limit(&size(Some(21)), &levels)[0].path, "disks");
    assert!(!grows(Some(40), Some(40)) && !grows(Some(40), Some(30)));
    assert!(grows(Some(40), Some(41)) && grows(Some(10), Some(21)) && grows(None, Some(21)));
}

#[test]
fn limits_leave_room_for_a_vm() {
    let least = json!({
        "vm": {
            "vcpus": 1, "cpuWeight": 1, "memoryMib": 128, "diskGib": 1, "ttlSeconds": 1,
            "persistent": false, "idleTimeoutSeconds": 300, "keepStoppedSeconds": 0,
            "deleteAfterSeconds": 1,
        },
        "perNode": { "vms": 1, "vcpus": 1, "memoryMib": 128, "diskGib": 1 },
    });
    validate_limits(&serde_json::from_value(least).unwrap()).unwrap();
    validate_limits(&SettingLimits::default()).unwrap();
    let nothing = json!({
        "vm": {
            "vcpus": 0, "cpuWeight": 0, "memoryMib": 127, "diskGib": 0, "ttlSeconds": 0,
            "persistent": true, "idleTimeoutSeconds": 299, "deleteAfterSeconds": 0,
        },
        "perNode": { "vms": 0, "vcpus": 0, "memoryMib": 127, "diskGib": 0 },
    });
    let errors = validate_limits(&serde_json::from_value(nothing).unwrap()).unwrap_err();
    let paths: Vec<_> = errors.iter().map(|error| &*error.path).collect();
    assert_eq!(
        paths,
        [
            "vm.vcpus",
            "vm.cpuWeight",
            "vm.memoryMib",
            "vm.diskGib",
            "vm.ttlSeconds",
            "vm.idleTimeoutSeconds",
            "vm.deleteAfterSeconds",
            "perNode.vms",
            "perNode.vcpus",
            "perNode.memoryMib",
            "perNode.diskGib",
            "vm.persistent",
        ]
    );
    let nothing = json!({ "agent": { "install": [] } });
    let errors = validate_limits(&serde_json::from_value(nothing).unwrap()).unwrap_err();
    assert_eq!(errors[0].path, "agent.install");
}

#[test]
fn the_schema_of_limits_has_the_minimums_that_are_enforced() {
    let schema = schemars::schema_for!(SettingLimits);
    let definitions = &schema.as_value()["$defs"];
    let properties = |name: &str| definitions[name]["properties"].as_object().unwrap();
    for (key, name) in [("vm", "VmLimits"), ("perNode", "PerNodeLimits")] {
        for (field, property) in properties(name) {
            let path = format!("{key}.{field}");
            match &*path {
                "vm.persistent" => {
                    assert_eq!(property["enum"], json!([false, null]));
                    continue;
                }
                // 0 is as good as any other.
                "vm.keepStoppedSeconds" => continue,
                _ => {}
            }
            let least = property["minimum"].as_u64().filter(|least| *least > 0);
            let Some(least) = least else {
                panic!("the schema has no minimum above 0 for {path}");
            };
            let limits = |most: u64| -> SettingLimits {
                serde_json::from_value(json!({ key: { field: most } })).unwrap()
            };
            validate_limits(&limits(least)).unwrap();
            let errors = validate_limits(&limits(least - 1)).unwrap_err();
            let paths: Vec<_> = errors.iter().map(|error| &*error.path).collect();
            assert_eq!(paths, [&*path]);
        }
    }
    assert_eq!(properties("AgentLimits")["install"]["minItems"], 1);
}

#[test]
fn a_project_and_a_vm_can_say_no_to_the_agent() {
    let agent = |install: &str| json!({ "agent": { "install": install } });
    let never: VmDefaults = serde_json::from_value(agent("off")).unwrap();
    let installs = |spec: Value, levels: &[Level<'_>]| {
        let vm = resolve(&parse(spec), levels).unwrap();
        (vm.spec.installs_agent(), from(&vm, "agent.install"))
    };
    let of_project = Some(SettingOrigin::Project);
    assert_eq!(installs(json!({}), &project(&never)), (false, of_project));
    assert_eq!(installs(agent("on"), &project(&never)), (true, None));
    assert_eq!(installs(agent("off"), &[]), (false, None));
}

#[test]
fn a_level_can_keep_the_agent_out_of_new_vms() {
    let only = |install: &str| -> SettingLimits {
        serde_json::from_value(json!({ "agent": { "install": [install] } })).unwrap()
    };
    let (never, always) = (only("off"), only("on"));
    let levels = [
        Level::new(SettingOrigin::Project, None, None),
        Level::new(SettingOrigin::Fleet, None, Some(&never)),
    ];
    let on = parse(json!({ "agent": { "install": "on" } }));
    assert_eq!(
        refused(resolve(&on, &levels)),
        ["agent.install: the limits of the fleet allow no new VM with `on`"]
    );
    let vm = resolve(&VmSpec::default(), &levels).unwrap();
    assert!(!vm.spec.installs_agent());
    let origin = vm.origins["agent.install"];
    assert_eq!(
        (origin.from, origin.cut_by),
        (SettingOrigin::BuiltIn, Some(CutBy::Fleet))
    );

    // One that has it keeps it, and may change otherwise.
    let had = resolve(&on, &[]).unwrap();
    let change = json!({ "memory": { "mib": 512 } });
    let after = rewrite(&had, SpecChange::Patch(&change), &levels).unwrap();
    assert!(after.spec.installs_agent());

    // Two that contradict each other allow nothing.
    let levels = [
        Level::new(SettingOrigin::Project, None, Some(&always)),
        Level::new(SettingOrigin::Fleet, None, Some(&never)),
    ];
    assert_eq!(refused(resolve(&VmSpec::default(), &levels)).len(), 1);
}

/// It counts only when a VM is made, so whoever leaves it out later does not ask for another one.
#[test]
fn a_choice_about_the_agent_stays_until_somebody_says_otherwise() {
    let agent = |install: &str| json!({ "agent": { "install": install } });
    let vm = resolve(&parse(agent("off")), &[]).unwrap();
    let changes = json!({ "memory": { "mib": 512 } });
    let declared = parse(changes.clone());
    let back = json!({ "agent": { "install": null }, "memory": { "mib": 512 } });
    for after in [
        put(&vm, changes.clone(), &[]),
        rewrite(&vm, SpecChange::Declared(&declared), &[]).unwrap(),
        patch(&vm, &changes, &[]),
        patch(&vm, &back, &[]),
    ] {
        assert!(!after.spec.installs_agent());
        assert_eq!(from(&after, "agent.install"), None);
        assert_eq!(after.spec.memory(), MiB(512));
    }
    assert!(put(&vm, agent("on"), &[]).spec.installs_agent());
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
    let error = serde_json::from_value::<CompleteSpec>(spec.clone()).unwrap_err();
    assert!(error.to_string().contains("cpu.vcpus"), "{error}");
    spec["cpu"]["vcpus"] = json!(2);
    spec["nics"]["lan"].as_object_mut().unwrap().remove("reach");
    let error = serde_json::from_value::<CompleteSpec>(spec).unwrap_err();
    assert!(error.to_string().contains("nics.lan.reach"), "{error}");
}

fn lan() -> Name {
    "lan".parse().unwrap()
}

/// What the interface `lan` reaches, and where that is from.
fn reach(vm: &Completed) -> (Reach, Option<SettingOrigin>) {
    (vm.spec.nics()[&lan()].reach(), from(vm, "nics.lan.reach"))
}

const BUILT_IN: Option<SettingOrigin> = Some(SettingOrigin::BuiltIn);

#[test]
fn a_vm_that_is_deleted_at_its_end_reaches_the_internet_only() {
    let resolve = |spec| reach(&resolve(&parse(spec), &[]).unwrap());
    assert_eq!(resolve(json!({})), (Reach::Lan, BUILT_IN));
    let named = json!({ "nics": { "lan": {} }, "onExpire": "stop" });
    assert_eq!(resolve(named), (Reach::Lan, BUILT_IN));
    let delete = json!({ "onExpire": "delete" });
    assert_eq!(resolve(delete.clone()), (Reach::Internet, BUILT_IN));
    for (said, expected) in [("lan", Reach::Lan), ("all", Reach::All)] {
        let mut spec = delete.clone();
        spec["nics"] = json!({ "lan": { "reach": said } });
        assert_eq!(resolve(spec), (expected, None));
    }
}

#[test]
fn another_end_never_opens_a_network_by_itself() {
    let stays = resolve(&VmSpec::default(), &[]).unwrap();
    let temporary = resolve(&parse(json!({ "onExpire": "delete" })), &[]).unwrap();
    let delete = json!({ "onExpire": "delete", "protected": false });
    let stop = json!({ "onExpire": "stop" });
    for (vm, end) in [(&stays, &delete), (&temporary, &stop)] {
        let declared = parse(end.clone());
        let changes = [
            patch(vm, end, &[]),
            put(vm, end.clone(), &[]),
            rewrite(vm, SpecChange::Declared(&declared), &[]).unwrap(),
        ];
        for after in changes {
            assert_eq!(reach(&after), (Reach::Internet, BUILT_IN));
        }
    }
    // Whoever takes the value back gets what goes with the end that the VM has.
    let kept = patch(&temporary, &stop, &[]);
    let forget = json!({ "nics": { "lan": { "reach": null } } });
    assert_eq!(reach(&patch(&kept, &forget, &[])), (Reach::Lan, BUILT_IN));

    let chosen = json!({ "nics": { "lan": { "reach": "lan" } } });
    let chosen = patch(&stays, &chosen, &[]);
    assert_eq!(reach(&chosen), (Reach::Lan, None));
    assert_eq!(reach(&patch(&chosen, &delete, &[])), (Reach::Lan, None));

    // Whoever writes back what was read may mean it or not.
    let mut read = serde_json::to_value(&stays.spec).unwrap();
    let ends = json!({ "persistent": false, "deleteAfterSeconds": 60, "protected": false });
    merge(&mut read, ends);
    let errors = rewrite(&stays, SpecChange::Put(&parse(read)), &[]).unwrap_err();
    assert_eq!(errors[0].path, "nics.lan.reach");
}

/// Whatever its name was, and also if somebody chose what the VM may reach.
#[test]
fn the_default_interface_reaches_no_further_than_what_it_replaces() {
    let (delete, stop) = (
        json!({ "onExpire": "delete" }),
        json!({ "onExpire": "stop" }),
    );
    let spared = json!({ "onExpire": "delete", "protected": false });
    let internet = json!({ "reach": "internet" });
    for (end, had, change, expected) in [
        (&delete, json!({ "lan": {} }), &stop, Reach::Internet),
        (&delete, json!({ "wan": {} }), &stop, Reach::Internet),
        (
            &delete,
            json!({ "wan": {}, "lab": internet }),
            &stop,
            Reach::Internet,
        ),
        (
            &delete,
            json!({ "wan": {}, "lab": { "reach": "lan" } }),
            &stop,
            Reach::Lan,
        ),
        // Nobody opens the host by saying nothing.
        (
            &delete,
            json!({ "wan": { "reach": "all" } }),
            &stop,
            Reach::Lan,
        ),
        (&delete, json!({}), &stop, Reach::Internet),
        (&stop, json!({ "wan": {} }), &stop, Reach::Lan),
        (&stop, json!({ "wan": internet }), &stop, Reach::Internet),
        (&stop, json!({}), &stop, Reach::Lan),
        (&stop, json!({ "wan": {} }), &spared, Reach::Internet),
        (&stop, json!({}), &spared, Reach::Internet),
    ] {
        let vm = parse(json!({ "onExpire": end["onExpire"], "nics": had }));
        let vm = resolve(&vm, &[]).unwrap();
        let whole = parse(change.clone());
        for change in [SpecChange::Put(&whole), SpecChange::Declared(&whole)] {
            let after = rewrite(&vm, change, &[]).unwrap();
            assert_eq!(reach(&after), (expected, BUILT_IN), "{had} {change:?}");
            assert_eq!(after.spec.nics().len(), 1);
            assert_eq!(from(&after, "nics"), BUILT_IN);
            assert_eq!(rewrite(&after, change, &[]).unwrap(), after);
        }
    }
}

#[test]
fn a_change_of_an_interface_leaves_its_reach() {
    let ssh = json!({ "ssh": { "guestPort": 22 } });
    let vm = resolve(&parse(json!({ "onExpire": "delete" })), &[]).unwrap();
    let vm = patch(&vm, &json!({ "onExpire": "stop" }), &[]);
    let spec = json!({ "nics": { "lan": { "forwards": ssh }, "web": {} } });
    let declared = parse(spec.clone());
    for after in [
        patch(&vm, &spec, &[]),
        put(&vm, spec.clone(), &[]),
        rewrite(&vm, SpecChange::Declared(&declared), &[]).unwrap(),
    ] {
        assert_eq!(reach(&after), (Reach::Internet, BUILT_IN));
        assert_eq!(after.spec.forwards().count(), 1);
        let web = &after.spec.nics()[&"web".parse::<Name>().unwrap()];
        assert_eq!(web.reach(), Reach::Lan);
        assert_eq!(reach(&after.for_clone()), reach(&after));
    }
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

    new["disks"]["root"]["bootOrder"] = json!(2);
    assert!(complete(new.clone()).added_to(&old).disks.is_empty());
    let mut larger = new.clone();
    larger["disks"]["root"]["size"] = json!(20);
    assert_eq!(complete(larger).added_to(&old).disks.len(), 1);

    new["cpu"]["nested"] = json!(true);
    let nested = complete(new.clone());
    assert!(!nested.added_to(&old).nested());
    assert!(nested.newly_nested(&old));
    assert!(!nested.newly_nested(&nested) && !old.newly_nested(&nested));

    // Another port on an interface that is open already is as good as a new interface.
    new["nics"]["web"]["forwards"]["ssh"] = json!({ "guestPort": 22, "hostAddress": "0.0.0.0" });
    let more = complete(new.clone()).added_to(&old);
    assert_eq!(more.nics().len(), 1);
    assert_eq!(more.forwards().count(), 2);
    // What it reaches is not new.
    assert_eq!(more.reach(), Some(Reach::Internet));
    new["nics"]["web"]["reach"] = json!("all");
    let open = complete(new.clone());
    assert_eq!(open.added_to(&old).reach(), Some(Reach::All));
    assert_eq!(open.added_to(&open).reach(), None);
    new["nics"]["web"]["reach"] = json!("internet");
    assert!(complete(new.clone()).added_to(&open).nics().is_empty());
    new["nics"]["web"]["forwards"] = json!({});
    let less = complete(new).added_to(&open);
    assert_eq!(less.reach(), Some(Reach::Internet));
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

/// The VM would run, and only a look into the guest would tell that it lacks what somebody insisted
/// on.
#[test]
fn nobody_requires_nesting_of_a_host_and_forgets_it_for_the_vm() {
    let require = |cap: &str| json!({ "placement": { "require": { "capabilities": [cap] } } });
    let refused = |result: Result<Completed, Vec<FieldError>>| {
        let [error] = &result.unwrap_err()[..] else {
            panic!("one contradiction");
        };
        assert_eq!(error.path, "placement.require.capabilities");
        assert_eq!(error.code, "conflict");
    };
    refused(resolve(&parse(require("cpu.nested")), &[]));

    let silent = resolve(&VmSpec::default(), &[]).unwrap();
    let insists = require("cpu.nested");
    refused(rewrite(&silent, SpecChange::Patch(&insists), &[]));
    refused(rewrite(
        &silent,
        SpecChange::Put(&parse(insists.clone())),
        &[],
    ));
    patch(&silent, &require("cpu.nested-off"), &[]);

    let mut both = insists;
    both["cpu"]["nested"] = true.into();
    let nested = patch(&silent, &both, &[]);
    for nested_again in [json!(false), Value::Null] {
        let off = json!({ "cpu": { "nested": nested_again } });
        refused(rewrite(&nested, SpecChange::Patch(&off), &[]));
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
fn a_grant_cuts_only_what_its_guest_does_not_say() {
    let guest = |max_ttl_seconds, spec| {
        let asker = Asker::Guest {
            persistent: false,
            max_ttl_seconds,
            reach: Reach::Lan,
            cpu_weight: 100,
        };
        roost_spec::resolve(&parse(spec), asker, &[]).unwrap()
    };
    let delete = json!({ "onExpire": "delete" });
    let end = |vm: &Completed| vm.spec.lifetime().delete_after();
    let vm = guest(600, delete.clone());
    assert_eq!(end(&vm), Some(600));
    let origin = vm.origins["deleteAfterSeconds"];
    let expected = (SettingOrigin::BuiltIn, Some(CutBy::Grant));
    assert_eq!((origin.from, origin.cut_by), expected);

    let vm = guest(7200, delete);
    assert_eq!(end(&vm), Some(3600));
    assert_eq!(vm.origins["deleteAfterSeconds"].cut_by, None);
    // More than the grant allows is for the grant to refuse, and not to change in silence.
    let vm = guest(600, json!({ "onExpire": "delete", "ttlSeconds": 900 }));
    assert_eq!(
        (end(&vm), from(&vm, "deleteAfterSeconds")),
        (Some(900), None)
    );
}

#[test]
fn a_guest_that_may_keep_no_vm_gets_one_that_is_deleted() {
    const DAY: u64 = 24 * 60 * 60;
    let guest = |max_ttl_seconds, spec: Value, levels: &[Level<'_>]| {
        let asker = Asker::Guest {
            persistent: false,
            max_ttl_seconds,
            reach: Reach::Lan,
            cpu_weight: 100,
        };
        roost_spec::resolve(&parse(spec), asker, levels)
    };
    let get = |most, spec| guest(most, spec, &[]).unwrap();
    let end = |vm: &Completed| vm.spec.lifetime().delete_after();
    let origin = |from, cut_by| Some(FieldOrigin { from, cut_by });
    let plain = get(600, json!({}));
    assert_eq!(end(&plain), Some(600));
    assert_eq!(
        plain.origins.get("persistent").copied(),
        origin(SettingOrigin::BuiltIn, Some(CutBy::Grant))
    );
    let by_grant = origin(SettingOrigin::Limit, Some(CutBy::Grant));
    assert_eq!(plain.origins.get("deleteAfterSeconds").copied(), by_grant);
    assert!(!plain.spec.protected());
    // A grant can name any time, and an ephemeral VM lives for at most 90 days.
    assert_eq!(end(&get(1000 * DAY, json!({}))), Some(90 * DAY));

    // The end that it has to have is all that it gets.
    for said in [
        json!({ "persistent": false }),
        json!({ "idleTimeoutSeconds": 600 }),
        json!({ "keepStoppedSeconds": 0 }),
    ] {
        let vm = get(3600, said.clone());
        assert_eq!(vm.origins.get("persistent"), None, "{said}");
        assert_eq!(vm.origins.get("deleteAfterSeconds").copied(), by_grant);
        let mut expected = json!({ "persistent": false, "deleteAfterSeconds": 3600 });
        merge(&mut expected, said);
        let spec = serde_json::to_value(&vm.spec).unwrap();
        for word in [
            "persistent",
            "idleTimeoutSeconds",
            "keepStoppedSeconds",
            "deleteAfterSeconds",
        ] {
            assert_eq!(spec.get(word), expected.get(word), "{word}");
        }
    }
    // What it says is for the grant to refuse.
    for said in [
        json!({ "persistent": true }),
        json!({ "ttlSeconds": 60 }),
        json!({ "onExpire": "stop" }),
    ] {
        assert_eq!(end(&get(600, said.clone())), None, "{said}");
        assert!(!get(600, said).spec.lifetime().is_ephemeral());
    }
    // So is what it cannot have at all.
    assert_eq!(end(&get(0, json!({}))), Some(1));

    let short = json!({ "vm": { "ttlSeconds": 300 } });
    let short: SettingLimits = serde_json::from_value(short).unwrap();
    let levels = [Level::new(SettingOrigin::Fleet, None, Some(&short))];
    let vm = guest(600, json!({}), &levels).unwrap();
    assert_eq!(end(&vm), Some(300));
    assert_eq!(
        vm.origins.get("deleteAfterSeconds").copied(),
        origin(SettingOrigin::Limit, Some(CutBy::Fleet))
    );
}

#[test]
fn a_guest_gets_no_more_of_a_network_by_default_than_its_grant_allows() {
    let guest = |reach, spec| {
        let asker = Asker::Guest {
            persistent: true,
            max_ttl_seconds: u64::MAX,
            reach,
            cpu_weight: 100,
        };
        roost_spec::resolve(&parse(spec), asker, &[]).unwrap()
    };
    let child = guest(Reach::Internet, json!({}));
    assert_eq!(reach(&child), (Reach::Internet, BUILT_IN));
    assert_eq!(child.origins["nics.lan.reach"].cut_by, Some(CutBy::Grant));
    for allowed in [Reach::Lan, Reach::All] {
        let child = guest(allowed, json!({}));
        assert_eq!(reach(&child), (Reach::Lan, BUILT_IN));
        assert_eq!(child.origins["nics.lan.reach"].cut_by, None);
    }
    // Another change takes nothing from a VM. An interface that comes with it gets the least.
    let least = Asker::Guest {
        persistent: true,
        max_ttl_seconds: u64::MAX,
        reach: Reach::Internet,
        cpu_weight: 100,
    };
    let patch = json!({ "cpu": { "vcpus": 3 }, "nics": { "more": {} } });
    let child = guest(Reach::Lan, json!({}));
    let changed =
        roost_spec::rewrite(&child, SpecChange::Patch(&patch), least, &[], Millis(0)).unwrap();
    assert_eq!(reach(&changed), (Reach::Lan, BUILT_IN));
    let origin = &changed.origins["nics.more.reach"];
    assert_eq!(
        changed.spec.nics()[&"more".parse::<Name>().unwrap()].reach(),
        Reach::Internet
    );
    assert_eq!(origin.cut_by, Some(CutBy::Grant));
    // More than the grant allows is for the grant to refuse.
    let asked = json!({ "nics": { "lan": { "reach": "lan" } } });
    assert_eq!(reach(&guest(Reach::Internet, asked)), (Reach::Lan, None));
}

/// Sent twice, the second request would differ from what the VM has by then, and mean a choice.
#[test]
fn a_put_does_not_take_what_a_former_end_brought_to_another_one() {
    let temporary = resolve(&parse(json!({ "onExpire": "delete" })), &[]).unwrap();
    let mut read = serde_json::to_value(&temporary.spec).unwrap();
    read["persistent"] = json!(true);
    let refused = |spec: &Value| -> Vec<_> {
        let spec = parse(spec.clone());
        let errors = rewrite(&temporary, SpecChange::Put(&spec), &[]).unwrap_err();
        errors.into_iter().map(|error| error.path).collect()
    };
    assert_eq!(refused(&read), ["deleteAfterSeconds"]);
    read.as_object_mut().unwrap().remove("deleteAfterSeconds");
    read["ttlSeconds"] = json!(7200);
    assert_eq!(refused(&read), ["protected"]);
    read.as_object_mut().unwrap().remove("protected");
    let kept = put(&temporary, read.clone(), &[]);
    assert_eq!(
        (kept.spec.ttl_seconds, kept.spec.protected()),
        (Some(7200), true)
    );
    assert_eq!(put(&kept, read, &[]), kept);

    // A patch says what it means.
    let unprotected = json!({ "onExpire": "stop", "protected": false });
    let kept = patch(&temporary, &unprotected, &[]);
    assert_eq!(
        (kept.spec.protected(), from(&kept, "protected")),
        (false, None)
    );

    // A child is not protected with any end, so to repeat that is no question.
    let guest = Asker::Guest {
        persistent: true,
        max_ttl_seconds: u64::MAX,
        reach: Reach::All,
        cpu_weight: 100,
    };
    let child = roost_spec::resolve(&VmSpec::default(), guest, &[]).unwrap();
    let mut read = serde_json::to_value(&child.spec).unwrap();
    read["persistent"] = json!(false);
    read.as_object_mut().unwrap().remove("nics");
    let change = parse(read);
    let once =
        roost_spec::rewrite(&child, SpecChange::Put(&change), guest, &[], Millis(0)).unwrap();
    let twice = roost_spec::rewrite(&once, SpecChange::Put(&change), guest, &[], Millis(0));
    assert_eq!(twice.unwrap(), once);
}

#[test]
fn only_a_vm_of_a_person_that_stays_is_protected() {
    let is_protected = |spec: Value, asker| {
        let vm = roost_spec::resolve(&parse(spec), asker, &[]).unwrap();
        (vm.spec.protected(), from(&vm, "protected"))
    };
    let guest = Asker::Guest {
        persistent: true,
        max_ttl_seconds: 60,
        reach: Reach::All,
        cpu_weight: 100,
    };
    let default = |protected| (protected, Some(SettingOrigin::BuiltIn));
    let delete = json!({ "onExpire": "delete" });
    assert_eq!(is_protected(json!({}), Asker::Person), default(true));
    assert_eq!(is_protected(delete.clone(), Asker::Person), default(false));
    assert_eq!(is_protected(json!({}), guest), default(false));
    let chosen = json!({ "protected": false });
    assert_eq!(is_protected(chosen, Asker::Person), (false, None));

    let child = roost_spec::resolve(&VmSpec::default(), guest, &[]).unwrap();
    assert!(!child.spec.protected() && child.for_clone().spec.protected());
    let temporary = resolve(&parse(delete), &[]).unwrap();
    assert!(!temporary.for_clone().spec.protected());
    let chosen = roost_spec::resolve(&parse(json!({ "protected": false })), guest, &[]).unwrap();
    assert!(!chosen.for_clone().spec.protected());
}

#[test]
fn a_protected_vm_is_not_made_temporary_by_accident() {
    let vm = resolve(&VmSpec::default(), &[]).unwrap();
    // To have said it once does not make it weaker.
    let chosen = resolve(&parse(json!({ "protected": true })), &[]).unwrap();
    let delete = json!({ "onExpire": "delete", "ttlSeconds": 1 });
    for vm in [&vm, &chosen] {
        let mut read = serde_json::to_value(&vm.spec).unwrap();
        merge(
            &mut read,
            json!({ "persistent": false, "deleteAfterSeconds": 1 }),
        );
        for change in [
            SpecChange::Patch(&delete),
            SpecChange::Put(&parse(delete.clone())),
            SpecChange::Put(&parse(read)),
            SpecChange::Declared(&parse(delete.clone())),
        ] {
            let errors = rewrite(vm, change, &[]).unwrap_err();
            assert_eq!(errors[0].path, "protected");
        }
    }
    let on_purpose = json!({ "onExpire": "delete", "protected": false });
    let temporary = patch(&vm, &on_purpose, &[]);
    assert_eq!(temporary.spec.lifetime().delete_after(), Some(3600));

    let temporary = resolve(&parse(json!({ "onExpire": "delete" })), &[]).unwrap();
    let kept = patch(&temporary, &json!({ "onExpire": "stop" }), &[]);
    assert!(kept.spec.protected());
}

#[test]
fn autostart_has_an_order_only_if_it_is_on() {
    let order = |spec| resolve(&parse(spec), &[]).unwrap().spec.autostart();
    let on = json!({ "autostart": { "enabled": true, "order": 3 } });
    assert_eq!(order(on), Some(Autostart { order: 3 }));
    let off = json!({ "autostart": { "enabled": false, "order": 3 } });
    assert_eq!(order(off), None);
}

/// Everything that a spec can say about how long its VM lives.
fn lifetimes() -> impl Strategy<Value = Value> {
    // The default is not a rare one.
    let seconds = || prop::option::of(prop_oneof![1..=7200u32, Just(3600)]);
    let stays = (
        prop::sample::select(vec!["persistent", "onExpire", "both"]),
        seconds(),
    );
    let stays = stays.prop_map(|(said, ttl)| {
        let mut words = json!({ "persistent": true, "onExpire": "stop" });
        if said != "both" {
            words
                .as_object_mut()
                .unwrap()
                .retain(|word, _| word == said);
        }
        merge(&mut words, json!({ "ttlSeconds": ttl }));
        words
    });
    let idle = prop::option::of(300..=7200u32);
    let goes = (any::<bool>(), idle, seconds(), seconds());
    let goes = goes.prop_map(|(says_so, idle, keep, end)| {
        let mut words = json!({});
        let said = json!({
            "persistent": says_so.then_some(false), "idleTimeoutSeconds": idle,
            "keepStoppedSeconds": keep, "deleteAfterSeconds": end,
        });
        merge(&mut words, said);
        words
    });
    let deleted = seconds().prop_map(|ttl| {
        let mut words = json!({ "onExpire": "delete" });
        merge(&mut words, json!({ "ttlSeconds": ttl }));
        words
    });
    prop_oneof![Just(json!({})), stays, goes, deleted]
}

/// A spec that says some of the fields that have a default.
fn asked() -> impl Strategy<Value = Value> {
    let some = |value: BoxedStrategy<Value>| prop::option::of(value);
    let nics = prop_oneof![
        Just(json!({})),
        Just(json!({ "lan": {} })),
        Just(json!({ "lan": { "reach": "internet" } })),
        Just(json!({ "lan": { "reach": "lan" } })),
        Just(json!({ "wan": {} })),
        Just(json!({ "wan": {}, "lan": { "reach": "lan" } })),
    ];
    let strategy = prop::sample::select(vec!["always", "rerunOnFailure", "manual", "halted"]);
    let install = prop::sample::select(vec!["on", "off"]);
    let fields = (
        some((1..=8u16).prop_map(Value::from).boxed()),
        some((128..=4096u32).prop_map(Value::from).boxed()),
        some(nics.boxed()),
        some(strategy.prop_map(Value::from).boxed()),
        some(install.prop_map(Value::from).boxed()),
        some((0..=3600u32).prop_map(Value::from).boxed()),
        lifetimes(),
        some(any::<bool>().prop_map(Value::from).boxed()),
    );
    let specs = fields.prop_map(
        |(vcpus, mib, nics, strategy, install, graceful, lifetime, protected)| {
            let mut spec = json!({ "cpu": {}, "memory": {}, "agent": {}, "stop": {} });
            merge(&mut spec, lifetime);
            let fields = [
                ("/cpu", "vcpus", vcpus),
                ("/memory", "mib", mib),
                ("", "nics", nics),
                ("", "runStrategy", strategy),
                ("/agent", "install", install),
                ("/stop", "gracefulTimeoutSeconds", graceful),
                ("", "protected", protected),
            ];
            for (parent, name, value) in fields {
                if let Some(value) = value {
                    spec.pointer_mut(parent).unwrap()[name] = value;
                }
            }
            spec
        },
    );
    specs.prop_filter("protected from its own end", |spec| {
        spec["protected"] != true || validate(&parse(spec.clone())).is_ok()
    })
}

fn defaults() -> impl Strategy<Value = VmDefaults> {
    let defaults = (
        prop::option::of(0..=3600u32),
        prop::option::of(any::<bool>()),
        prop::option::of(300..=7200u64),
        prop::option::of(0..=7200u64),
    );
    defaults.prop_map(|(graceful, persistent, idle, keep_stopped)| VmDefaults {
        persistent,
        idle_timeout_seconds: idle,
        keep_stopped_seconds: keep_stopped,
        ..graceful.map_or_else(VmDefaults::default, stops_after)
    })
}

/// Nobody may protect a VM that a default makes ephemeral.
fn unless_protected(
    vm: Result<Completed, Vec<FieldError>>,
    asked: &Value,
    defaults: &VmDefaults,
) -> Option<Completed> {
    let errors = match vm {
        Ok(vm) => return Some(vm),
        Err(errors) => errors,
    };
    let paths: Vec<_> = errors.iter().map(|error| &*error.path).collect();
    assert_eq!(paths, ["protected"], "{errors:?}");
    assert_eq!(asked["protected"], true);
    assert_eq!(defaults.persistent, Some(false));
    None
}

fn limits() -> impl Strategy<Value = SettingLimits> {
    // None that needs the agent: with one that forbids it there could be no VM.
    let installs = [
        BTreeSet::from([AgentInstall::Off]),
        BTreeSet::from([AgentInstall::Off, AgentInstall::On]),
    ];
    let vm = (
        prop::option::of(1..=8u16),
        prop::option::of(1..=200u16),
        prop::option::of((128..=4096u64).prop_map(MiB)),
        prop::option::of(1..=7200u64),
        prop::option::of(prop::sample::select(installs.to_vec())),
        (
            prop::option::of(Just(false)),
            prop::option::of(300..=7200u64),
            prop::option::of(0..=7200u64),
            prop::option::of(1..=7200u64),
        ),
    );
    vm.prop_map(
        |(vcpus, cpu_weight, memory_mib, ttl_seconds, install, lifetime)| SettingLimits {
            agent: AgentLimits { install },
            vm: VmLimits {
                vcpus,
                cpu_weight,
                memory_mib,
                disk_gib: None,
                ttl_seconds,
                persistent: lifetime.0,
                idle_timeout_seconds: lifetime.1,
                keep_stopped_seconds: lifetime.2,
                delete_after_seconds: lifetime.3,
            },
            per_node: PerNodeLimits::default(),
        },
    )
}

/// What an answer has of this. `onExpire` is there only beside `ttlSeconds`.
fn in_todays_words(mut asked: Value) -> Value {
    let deleted = asked["onExpire"] == "delete";
    let words = asked.as_object_mut().unwrap();
    let ttl = words.get("ttlSeconds").cloned();
    if deleted {
        words.remove("ttlSeconds");
        words.extend(
            ttl.clone()
                .map(|ttl| ("deleteAfterSeconds".to_owned(), ttl)),
        );
    }
    if deleted || ttl.is_none() {
        words.remove("onExpire");
    }
    asked
}

proptest! {
    /// Whoever asks gets what he said or nothing, and no more than any level allows. Whatever is
    /// refused was said, except for an end that nobody can guess.
    #[test]
    fn no_vm_is_beyond_a_limit(asked in asked(), all in prop::array::uniform3(limits())) {
        let origins = [SettingOrigin::Project, SettingOrigin::Node, SettingOrigin::Fleet];
        let levels: Vec<_> = (origins.iter().zip(&all))
            .map(|(origin, limits)| Level::new(*origin, None, Some(limits)))
            .collect();
        match resolve(&parse(asked.clone()), &levels) {
            Ok(vm) => {
                let mut complete = serde_json::to_value(&vm.spec).unwrap();
                let before = complete.clone();
                merge(&mut complete, in_todays_words(asked));
                prop_assert_eq!(&complete, &before);
                for limits in all.iter().map(|all| all.vm) {
                    let VmLimits { vcpus, cpu_weight, memory_mib, ttl_seconds, .. } = limits;
                    prop_assert!(vcpus.is_none_or(|most| vm.spec.vcpus() <= most));
                    prop_assert!(cpu_weight.is_none_or(|most| vm.spec.cpu_weight() <= most));
                    prop_assert!(memory_mib.is_none_or(|most| vm.spec.memory() <= most));
                    let end = vm.spec.lifetime().end().map_or(u64::MAX, |(after, _)| after);
                    prop_assert!(ttl_seconds.is_none_or(|most| end <= most));
                    let Lifetime::Ephemeral { idle, keep_stopped, delete_after } = vm.spec.lifetime() else {
                        prop_assert_eq!(limits.persistent, None);
                        continue;
                    };
                    for (timer, most) in [
                        (idle, limits.idle_timeout_seconds),
                        (keep_stopped, limits.keep_stopped_seconds),
                        (delete_after, limits.delete_after_seconds),
                    ] {
                        prop_assert!(most.is_none_or(|most| timer.is_some_and(|timer| timer <= most)));
                    }
                }
                let mut installs = all.iter().filter_map(|all| all.agent.install.as_ref());
                let install = vm.spec.agent.install.unwrap();
                prop_assert!(installs.all(|allowed| allowed.contains(&install)));
                let again = resolve(&vm.spec, &levels).unwrap();
                prop_assert_eq!(again.spec, vm.spec);
            }
            Err(errors) => for error in errors {
                if error.path == "protected" {
                    // Only a VM that stays can be protected.
                    prop_assert!(all.iter().any(|all| all.vm.persistent.is_some()));
                    continue;
                }
                prop_assert_eq!(error.code, code::OVER_LIMIT);
                let pointer = format!("/{}", error.path.replace('.', "/"));
                let was_said = asked.pointer(&pointer).is_some();
                let is_end = ["ttlSeconds", "deleteAfterSeconds"].contains(&&*error.path);
                // Whoever names only a stop time has said it, too.
                let has_end = ["ttlSeconds", "onExpire"].iter().any(|word| asked.get(word).is_some());
                let stays = error.path == "persistent" && has_end;
                prop_assert!(was_said || is_end || stays, "{}", error.path);
            },
        }
    }

    /// Nothing that somebody said is changed, everything else has a value and an origin, and doing
    /// it again changes nothing.
    #[test]
    fn a_resolved_spec_is_complete(asked in asked(), of_project in defaults()) {
        let levels = project(&of_project);
        let vm = resolve(&parse(asked.clone()), &levels);
        let Some(vm) = unless_protected(vm, &asked, &of_project) else {
            return Ok(());
        };
        let complete = serde_json::to_value(&vm.spec).unwrap();
        let mut merged = complete.clone();
        let asked = in_todays_words(asked);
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
        limits in limits(),
        of_a_guest in any::<bool>(),
        how in 0..4,
    ) {
        let guest = Asker::Guest { persistent: true, max_ttl_seconds: u64::MAX, reach: Reach::Internet, cpu_weight: 100 };
        let asker = if of_a_guest { guest } else { Asker::Person };
        let vm = roost_spec::resolve(&parse(first.clone()), asker, &project(&then));
        let Some(vm) = unless_protected(vm, &first, &then) else {
            return Ok(());
        };
        let mut read = serde_json::to_value(&vm.spec).unwrap();
        merge(&mut read, second.clone());
        let (spec, edited) = (parse(second.clone()), parse(read));
        let change = match how {
            0 => SpecChange::Patch(&second),
            1 => SpecChange::Put(&spec),
            2 => SpecChange::Declared(&spec),
            _ => SpecChange::Put(&edited),
        };
        let is_edited = how == 3;
        let levels = [Level::new(SettingOrigin::Project, Some(&now), Some(&limits))];
        let write = |vm: &Completed| roost_spec::rewrite(vm, change, asker, &levels, Millis(0));
        let once = match write(&vm) {
            Ok(once) => once,
            Err(errors) if errors.iter().any(|error| error.code == code::OVER_LIMIT) => return Ok(()),
            Err(errors) => {
                // Only what belongs to the former lifetime of the VM can be in the way.
                let known = [
                    "idleTimeoutSeconds", "keepStoppedSeconds", "deleteAfterSeconds",
                    "ttlSeconds", "onExpire", "protected", "nics.lan.reach", "nics.wan.reach",
                ];
                let known = |error: &FieldError| known.contains(&&*error.path);
                prop_assert!(errors.iter().all(known), "{errors:?}");
                let asked = roost_spec::resolve(&spec, asker, &[]).unwrap();
                // Two ways to say when the VM is deleted are one too many, also if both say the same.
                let says_twice = is_edited && second["onExpire"] == "delete";
                let is_other = vm.spec.lifetime() != asked.spec.lifetime();
                prop_assert!(says_twice || is_other, "{errors:?}");
                return Ok(());
            }
        };
        let is_named = second.pointer("/nics/lan/reach").is_some();
        // A whole spec takes back a choice by leaving it out.
        let is_kept = how == 0 || vm.origins.contains_key("nics.lan.reach");
        let of_lan = |vm: &Completed| vm.spec.nics().get(&lan()).map(NicSpec::reach);
        if let (false, true, Some(before), Some(after)) =
            (is_named, is_kept, of_lan(&vm), of_lan(&once))
        {
            prop_assert!(after <= before, "{before} to {after}");
        }
        if let (1 | 2, None, Some(before)) = (how, second.get("nics"), vm.spec.reach()) {
            prop_assert!(once.spec.reach() <= Some(before), "{before} to {:?}", once.spec.reach());
        }
        prop_assert_eq!(write(&once), Ok(once));
    }
}
