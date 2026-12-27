use berth_lower::props;
use berth_spec::{FirmwareKind, ResolvedVmSpec};
use berth_types::{ImageFormat, Reach};

use super::*;

const PROBE: &[u8] = br#"{"minMemoryMiB":4,"maxVcpus":64,"maxMemoryMiB":524288,"minVcpus":1}"#;

fn facts() -> PlatformFacts<VzFacts> {
    let mut host = props::host(Arch::Aarch64);
    host.cpu.threads = 8;
    host.kvm = false;
    VzLower::interpret(&host, PROBE).unwrap()
}

fn guest() -> ResolvedVmSpec {
    let mut spec = props::example(Arch::Aarch64);
    spec.firmware = FirmwareKind::Linux;
    spec.has.clear();
    spec.seed = None;
    for disk in &mut spec.disks {
        disk.base = None;
        disk.format = ImageFormat::Raw;
    }
    spec.disks[0].read_only = true;
    spec.nics[0].reach = Reach::All;
    spec.nics[0].forwards.clear();
    spec
}

#[test]
fn nesting_requires_both_an_explicit_request_and_a_positive_probe() {
    let mut spec = guest();
    let mut probe: serde_json::Value = serde_json::from_slice(PROBE).unwrap();
    let host = facts().host;
    let legacy = VzLower::lower(&LowerInput {
        spec: &spec,
        facts: &facts(),
    })
    .unwrap();
    assert!(
        !serde_json::to_string(&legacy.native)
            .unwrap()
            .contains("nested")
    );
    spec.nested = true;
    for explicit in [false, true] {
        if explicit {
            probe["nested"] = false.into();
        }
        let facts = VzLower::interpret(&host, &serde_json::to_vec(&probe).unwrap()).unwrap();
        assert!(!VzLower::declared(&facts).effective().contains(&Cap::Nested));
        let refusal = VzLower::lower(&LowerInput {
            spec: &spec,
            facts: &facts,
        })
        .unwrap_err();
        assert!(refusal.to_string().contains("cpu.nested"));
    }
    probe["nested"] = true.into();
    let mut facts = VzLower::interpret(&host, &serde_json::to_vec(&probe).unwrap()).unwrap();
    let available = VzLower::declared(&facts).effective();
    assert!(available.contains(&Cap::Nested) && available.contains(&Cap::NestedOff));
    spec.nested = false;
    let off = VzLower::lower(&LowerInput {
        spec: &spec,
        facts: &facts,
    })
    .unwrap();
    assert_eq!(off, legacy);
    assert!(!off.native.args().contains(&Arg::Lit("--nested".into())));
    assert!(off.native.caps().contains(&Cap::NestedOff));
    assert!(!off.native.caps().contains(&Cap::Nested));

    spec.nested = true;
    facts.native.efi = true;
    for firmware in [FirmwareKind::Linux, FirmwareKind::Uefi] {
        spec.firmware = firmware;
        let plan = props::audit::<VzLower>(&LowerInput {
            spec: &spec,
            facts: &facts,
        })
        .unwrap()
        .unwrap();
        assert!(plan.abi.nested && VzLower::readback(&plan.native).unwrap().nested);
        assert!(plan.native.args().contains(&Arg::Lit("--nested".into())));
        assert!(plan.native.caps().contains(&Cap::Nested));
        assert!(!plan.native.caps().contains(&Cap::NestedOff));
        assert_ne!(plan.pin(), off.pin());
        let mut launch = plan.render(&props::context(&spec)).unwrap();
        let mut downgraded = plan.native;
        downgraded.nested = false;
        launch.vmm = downgraded.process();
        assert!(berth_lower::native_plan::<VzLower>(&launch).is_err());
    }
}

#[test]
fn a_seed_is_the_last_read_only_device_and_is_pinned_to_its_volume() {
    let mut facts = facts();
    facts.native.seed = true;
    facts.native.efi = true;
    let mut spec = guest();
    spec.seed = props::example(Arch::Aarch64).seed;
    for firmware in [FirmwareKind::Linux, FirmwareKind::Uefi] {
        spec.firmware = firmware;
        let plan = props::audit::<VzLower>(&LowerInput {
            spec: &spec,
            facts: &facts,
        })
        .unwrap()
        .unwrap();
        let args = plan.native.args();
        assert_eq!(
            args[args.len() - 4..],
            [
                Arg::Lit("--disk".into()),
                Arg::Lit(SEED_SERIAL.into()),
                Arg::Lit("ro".into()),
                Arg::Fd(slot_name("seed"))
            ]
        );
        let mut resources = plan.resources;
        plan.native.validate_resources(&resources).unwrap();
        let seed = resources.pop().unwrap();
        assert!(plan.native.validate_resources(&resources).is_err());
        resources.push(LaunchResource {
            kind: LaunchResourceKind::Seed { volume: spec.nvram },
            ..seed
        });
        assert!(plan.native.validate_resources(&resources).is_err());
    }
    spec.identity
        .disk_serials
        .insert(spec.disks[0].slot.clone(), SEED_SERIAL.into());
    assert!(
        VzLower::lower(&LowerInput {
            spec: &spec,
            facts: &facts
        })
        .is_err()
    );
}

#[test]
fn pause_is_bound_to_a_capable_helper() {
    let spec = guest();
    let lower = |probe| {
        let facts = VzLower::interpret(&facts().host, probe).unwrap();
        let offered = VzLower::declared(&facts).effective();
        let plan = VzLower::lower(&LowerInput {
            spec: &spec,
            facts: &facts,
        })
        .unwrap();
        assert_eq!(
            plan.native.caps().contains(&Cap::Pause),
            offered.contains(&Cap::Pause)
        );
        plan
    };
    let legacy = lower(PROBE);
    assert!(!legacy.native.caps().contains(&Cap::Pause));
    assert!(
        !serde_json::to_string(&legacy.native)
            .unwrap()
            .contains("pause")
    );
    let mut probe: serde_json::Value = serde_json::from_slice(PROBE).unwrap();
    probe["pause"] = true.into();
    let current = lower(&serde_json::to_vec(&probe).unwrap());
    assert!(current.native.caps().contains(&Cap::Pause));
    assert_eq!(current.pin(), legacy.pin());
    let context = props::context(&spec);
    assert_ne!(
        current.render(&context).unwrap().native_digest,
        legacy.render(&context).unwrap().native_digest,
    );
}

#[test]
fn only_usable_guest_transports_are_offered_and_rendered() {
    let mut facts = facts();
    let mut spec = guest();
    let lower = |spec: &ResolvedVmSpec, facts: &PlatformFacts<VzFacts>| {
        VzLower::lower(&LowerInput { spec, facts })
    };
    let legacy = lower(&spec, &facts).unwrap().native;
    assert!(!legacy.caps().contains(&Cap::VsockChannel));
    assert!(!serde_json::to_string(&legacy).unwrap().contains("vsock"));
    facts.native.vsock = true;
    assert!(
        VzLower::declared(&facts)
            .effective()
            .contains(&Cap::VsockChannel)
    );
    let plan = props::audit::<VzLower>(&LowerInput {
        spec: &spec,
        facts: &facts,
    })
    .unwrap()
    .unwrap();
    assert!(plan.native.caps().contains(&Cap::VsockChannel));
    assert!(plan.native.args().windows(2).any(|pair| pair
        == [
            Arg::Lit("--vsock".into()),
            Arg::RuntimePath(SocketFile::VsockBase)
        ]));
    spec.seed = Some(spec.nvram);
    spec.nics[0].forwards = props::example(Arch::Aarch64).nics.remove(0).forwards;
    let reasons = lower(&spec, &facts).unwrap_err().0;
    assert_eq!(reasons.len(), 2);
    for cap in [Cap::CloudInit, Cap::PortForward] {
        assert!(reasons.iter().any(|r| r.needs == Need::Cap(cap)));
    }
}

#[test]
fn the_bundle_must_supply_a_boot_method() {
    let mut probe: serde_json::Value = serde_json::from_slice(PROBE).unwrap();
    let host = facts().host;
    let declared = |probe: &serde_json::Value| {
        let facts = VzLower::interpret(&host, &serde_json::to_vec(probe).unwrap()).unwrap();
        VzLower::declared(&facts).effective()
    };
    probe["directKernel"] = false.into();
    assert!(declared(&probe).is_empty());
    probe["efi"] = true.into();
    assert!(declared(&probe).contains(&Cap::BootUefi));
    assert!(!declared(&probe).contains(&Cap::DirectKernel));
    probe["directKernel"] = true.into();
    assert!(declared(&probe).contains(&Cap::DirectKernel));
}

#[test]
fn firmware_mode_pins_the_machine_and_the_correct_variable_store() {
    let mut probe: serde_json::Value = serde_json::from_slice(PROBE).unwrap();
    probe["efi"] = true.into();
    let facts = VzLower::interpret(&facts().host, &serde_json::to_vec(&probe).unwrap()).unwrap();
    let offered = VzLower::declared(&facts).effective();
    for cap in [Cap::BootUefi, Cap::PersistentNvram, Cap::DirectKernel] {
        assert!(offered.contains(&cap));
    }
    let lower = |spec: &ResolvedVmSpec| {
        props::audit::<VzLower>(&LowerInput {
            spec,
            facts: &facts,
        })
        .unwrap()
    };
    let mut spec = guest();
    let direct = lower(&spec).unwrap();
    assert!(!direct.native.is_efi());
    assert!(
        !serde_json::to_string(&direct.native)
            .unwrap()
            .contains("nvram")
    );
    assert_eq!(direct.abi.firmware.vars_size, 0);
    spec.firmware = FirmwareKind::Uefi;
    spec.disks.reverse();
    let plan = lower(&spec).unwrap();
    assert!(plan.native.is_efi());
    assert_ne!(plan.abi.machine, direct.abi.machine);
    assert_eq!(plan.abi.firmware.vars_size, 128 << 10);
    assert!(!plan.native.caps().contains(&Cap::DirectKernel));
    let args = plan.native.args();
    assert_eq!(args[6], Arg::Lit("--efi-variable-store".into()));
    assert_eq!(args[7], Arg::Fd(slot_name("nvram")));
    assert_eq!(args[9], Arg::Lit("ONE".into()));
    assert_eq!(args[11], Arg::Fd(slot_name("disk-1")));
    assert_eq!(args[15], Arg::Fd(slot_name("disk-0")));
    let verify = |r: &[LaunchResource]| plan.native.validate_resources(r);
    let mut resources = plan.resources;
    verify(&resources).unwrap();
    assert!(verify(&resources[1..]).is_err());
    resources.swap(0, 1);
    assert!(verify(&resources).is_err());
    resources.swap(0, 1);
    resources[0].kind = LaunchResourceKind::Nvram {
        volume: spec.disks[0].volume,
    };
    assert!(verify(&resources).is_err());
    spec.disks[0].boot_order = Some(1);
    assert!(lower(&spec).is_none());
    spec.disks.clear();
    assert!(lower(&spec).is_none());
}

#[test]
fn placement_never_promises_unavailable_hardware_or_network_isolation() {
    let mut facts = facts();
    assert!(VzLower::interpret(&facts.host, b"{}").is_err());
    let offer = VzLower::declared(&facts).offer(&facts);
    assert_eq!(offer.arch, Arch::Aarch64);
    assert_eq!(offer.limits.max_vcpus, 8);
    assert_eq!(offer.limits.max_memory, facts.host.memory);
    assert!(
        offer
            .has(Cap::VsockChannel)
            .unwrap_err()
            .contains("serial console")
    );
    assert!(
        offer
            .has(Cap::BootUefi)
            .unwrap_err()
            .contains("firmware.kind to linux")
    );
    for cap in [
        Cap::BootUefi,
        Cap::DiskOverlay,
        Cap::ReachInternet,
        Cap::ReachLan,
        Cap::CpuWeight,
        Cap::GuestShutdownEvent,
        Cap::VsockChannel,
    ] {
        assert!(offer.has(cap).is_err());
    }
    let mut spec = guest();
    offer.refuse(&spec.needs()).into_result().unwrap();
    spec.arch = Arch::X86_64;
    let reasons = offer.refuse(&spec.needs()).to_string();
    assert!(reasons.contains("x86_64") && reasons.contains("aarch64"));
    spec.arch = Arch::Aarch64;
    spec.nics[0].reach = Reach::Lan;
    spec.cpu_model = props::named_cpu();
    let reasons = offer.refuse(&spec.needs()).to_string();
    assert!(reasons.contains("reach") && reasons.contains("cpu.model"));
    facts.host.arch = Arch::X86_64;
    assert!(VzLower::declared(&facts).effective().is_empty());
}

#[test]
fn the_runner_gets_only_raw_volumes_and_the_guest_keeps_its_identity() {
    let facts = facts();
    let mut spec = guest();
    let lower = |spec: &ResolvedVmSpec| {
        props::audit::<VzLower>(&LowerInput {
            spec,
            facts: &facts,
        })
        .unwrap()
    };
    let plan = lower(&spec).unwrap();
    let launch = plan.render(&props::context(&spec)).unwrap();
    assert!(!launch.stop.agent && launch.stop.acpi);
    assert_eq!(launch.resources.len(), 2);
    assert!(
        launch
            .resources
            .iter()
            .all(|r| matches!(r.kind, LaunchResourceKind::Volume { .. }))
    );
    assert!(launch.net.is_none() && launch.sidecars.is_empty());
    let args = plan.native.args();
    let lit = |s: &str| Arg::Lit(s.to_owned());
    assert_eq!(
        args[4..],
        [
            lit("--mac"),
            lit("02:00:00:00:00:01"),
            lit("--disk"),
            lit("ONE"),
            lit("ro"),
            Arg::Fd(slot_name("disk-0")),
            lit("--disk"),
            lit("TWO"),
            lit("rw"),
            Arg::Fd(slot_name("disk-1")),
        ]
    );
    spec.identity
        .disk_serials
        .insert(spec.disks[0].slot.clone(), "NEW".into());
    assert_ne!(lower(&spec).unwrap().pin(), plan.pin());
    spec.firmware = FirmwareKind::Uefi;
    assert!(lower(&spec).is_none());
    spec.firmware = FirmwareKind::Linux;
    spec.seed = Some(spec.nvram);
    assert!(lower(&spec).is_none());
}

#[test]
fn a_serial_number_cannot_end_up_on_another_disk() {
    let facts = facts();
    let mut spec = guest();
    spec.disks[0].read_only = false;
    let plan = VzLower::lower(&LowerInput {
        spec: &spec,
        facts: &facts,
    })
    .unwrap();
    let validate = |resources: &[LaunchResource]| plan.native.validate_resources(resources);
    let mut resources = plan.resources;
    validate(&resources).unwrap();
    assert!(validate(&resources[..1]).is_err());
    resources.swap(0, 1);
    assert!(validate(&resources).is_err());
    resources.swap(0, 1);
    for change in 0..3 {
        let mut changed = resources.clone();
        let LaunchResourceKind::Volume {
            disk,
            volume,
            writable,
            ..
        } = &mut changed[0].kind
        else {
            panic!()
        };
        match change {
            0 => *disk = spec.disks[1].slot.clone(),
            1 => *volume = spec.disks[1].volume,
            _ => *writable = false,
        }
        assert!(validate(&changed).is_err());
    }
}
