#![allow(clippy::unwrap_used)]

mod common;

use std::fmt::Write as _;

use common::{QCOW2, bare, facts, lower, name, next_port, volume, with_disk};
use proptest::prelude::*;
use roost_backend_qemu::{QemuArgv, QemuFacts, QemuHvfLower, QemuLower};
use roost_caps::{Cap, Need, PlatformFacts};
use roost_lower::{Arg, LaunchPlan, Lower, LowerInput, NativePlan, SocketFile, props};
use roost_spec::{ResolvedForward, ResolvedNic, ResolvedVmSpec};
use roost_types::{Arch, DeviceSlot, ImageFormat, Mac, MiB, Protocol, Reach, UnixMillis, VmId};
use uuid::Uuid;

fn arm() -> PlatformFacts<QemuFacts> {
    // The fixture came from an x86 host using an ARM system emulator. A native ARM build
    // has KVM even if the probing process may only use qtest.
    let probe = include_str!("data/probe-virt-11.1.2.jsonl")
        .replace(r#""present": false"#, r#""present": true"#);
    QemuLower::interpret(&props::host(Arch::Aarch64), probe.as_bytes()).unwrap()
}

fn arm_guest() -> ResolvedVmSpec {
    let mut spec = with_disk(bare(), "root", None);
    spec.arch = Arch::Aarch64;
    spec.has.clear();
    spec
}

fn refused(spec: &ResolvedVmSpec, facts: &PlatformFacts<QemuFacts>) -> Vec<(String, Need)> {
    let rejections = QemuLower::lower(&LowerInput { spec, facts }).unwrap_err().0;
    let reasons = rejections.into_iter();
    reasons.map(|reason| (reason.path, reason.needs)).collect()
}

fn with_nic(mut spec: ResolvedVmSpec, forwards: &[(Protocol, u16, u16)]) -> ResolvedVmSpec {
    let slot = DeviceSlot::nic(&name("lan"));
    let port = next_port(&spec);
    let forwards = forwards.iter().map(|&(protocol, host, guest_port)| {
        let host = format!("127.0.0.1:{host}").parse().unwrap();
        ResolvedForward {
            protocol,
            host,
            guest_port,
        }
    });
    spec.nics.push(ResolvedNic {
        slot: slot.clone(),
        reach: Reach::Lan,
        forwards: forwards.collect(),
    });
    let identity = &mut spec.identity;
    let mac = Mac::new([2, 0, 0, 0, 0, port]);
    identity.macs.insert(slot.clone(), mac);
    identity.ports.insert(slot, port);
    spec
}

fn print(arg: &Arg) -> String {
    match arg {
        Arg::Lit(text) => text.clone(),
        Arg::Fd(slot) | Arg::FdSet(slot) => format!("<{slot}>"),
        Arg::RuntimePath(socket) => format!("<{}>", socket.file_name()),
        Arg::Joined(parts) => parts.iter().map(print).collect(),
    }
}

/// Everything that the plan decides, one argument to a line.
fn render(plan: &LaunchPlan<QemuArgv>) -> String {
    let mut text = String::new();
    let mut args = plan.native.args.iter().map(print).peekable();
    while let Some(arg) = args.next() {
        let value = args.next_if(|value| !value.starts_with('-'));
        writeln!(text, "{arg} {}", value.unwrap_or_default()).unwrap();
    }
    for sidecar in &plan.sidecars {
        let argv: Vec<_> = sidecar.argv.iter().map(print).collect();
        writeln!(text, "{:?}: {}", sidecar.program, argv.join(" ")).unwrap();
    }
    for (index, resource) in plan.resources.iter().enumerate() {
        writeln!(text, "fd {}: {:?}", 3 + index, resource.kind).unwrap();
    }
    if let Some(net) = &plan.net {
        writeln!(text, "net: {} {:?}", net.mac, net.forwards).unwrap();
    }
    writeln!(text, "{:?}", plan.limits).unwrap();
    writeln!(text, "{:?}", plan.pin()).unwrap();
    text.lines()
        .map(|line| format!("{}\n", line.trim_end()))
        .collect()
}

/// A change to a golden file of a released revision means that existing VMs no longer start.
macro_rules! golden {
    ($($name:ident: $spec:expr,)*) => {$(
        #[test]
        fn $name() {
            insta::assert_snapshot!(stringify!($name), render(&lower(&$spec)));
        }
    )*};
}

golden! {
    golden_bare: bare(),
    golden_blank_disk: with_disk(bare(), "data", None),
    golden_overlay_on_qcow2: with_disk(bare(), "root", QCOW2),
    golden_overlay_on_raw: with_disk(bare(), "root", Some((2, ImageFormat::Raw))),
    golden_two_disks_on_one_image: with_disk(with_disk(bare(), "a", QCOW2), "b", QCOW2),
    golden_read_only_disk: {
        let mut spec = with_disk(with_disk(bare(), "root", QCOW2), "tools", QCOW2);
        spec.disks[1].read_only = true;
        spec
    },
    golden_boot_order: {
        let mut spec = with_disk(with_disk(with_disk(bare(), "a", None), "b", None), "c", None);
        spec.disks[1].boot_order = Some(2);
        spec.disks[2].boot_order = Some(1);
        spec
    },
    golden_root_disk_boots_first: {
        let mut spec = with_disk(with_disk(with_disk(bare(), "data", None), "iso", None), "root", QCOW2);
        spec.disks[1].boot_order = Some(1);
        spec
    },
    golden_nic: with_nic(bare(), &[]),
    golden_forwards: with_nic(
        with_disk(bare(), "root", QCOW2),
        &[(Protocol::Tcp, 2222, 22), (Protocol::Udp, 5353, 53)],
    ),
    golden_seed: {
        let mut spec = with_nic(with_disk(bare(), "root", QCOW2), &[]);
        spec.seed = Some(volume(200));
        spec
    },
    golden_clone: {
        let mut spec = with_nic(with_disk(bare(), "root", QCOW2), &[]);
        spec.vm = VmId::new(UnixMillis(2), [9; 10]);
        spec.identity.smbios_uuid = Uuid::from_bytes([0x33; 16]);
        spec.identity.vmgenid = Uuid::from_bytes([0x44; 16]);
        spec.identity.macs.values_mut().for_each(|mac| *mac = Mac::new([2, 9, 9, 9, 9, 9]));
        spec.identity.disk_serials.values_mut().for_each(|serial| *serial = "CLONE".into());
        spec
    },
    golden_removed_disk_keeps_its_port_free: {
        let mut spec = with_nic(with_disk(with_disk(bare(), "a", None), "b", None), &[]);
        let removed = spec.disks.remove(0).slot;
        spec.identity.disk_serials.remove(&removed);
        spec.identity.ports.remove(&removed);
        spec
    },
    golden_sixteen_disks: (0..16).fold(with_nic(bare(), &[]), |spec, index| {
        with_disk(spec, &format!("d{index}"), None)
    }),
    golden_named_cpu: {
        let mut spec = bare();
        spec.cpu_model = "EPYC-v4".parse().unwrap();
        spec.vcpus = 16;
        spec.memory = MiB(65536);
        spec
    },
    golden_nested: ResolvedVmSpec { nested: true, ..bare() },
}

#[test]
fn a_disk_that_came_later_is_not_tried_before_one_that_was_there() {
    let mut spec = with_disk(with_disk(bare(), "backup", None), "system", None);
    let sequence = |spec: &ResolvedVmSpec| -> Vec<_> {
        let disks = spec.boot_sequence().into_iter();
        disks.map(|disk| disk.slot.to_string()).collect()
    };
    assert_eq!(sequence(&spec), ["disk-backup", "disk-system"]);
    let ports = [("disk-system", 0), ("disk-backup", 1)];
    spec.identity.ports = ports
        .map(|(slot, port)| (slot.parse().unwrap(), port))
        .into();
    assert_eq!(sequence(&spec), ["disk-system", "disk-backup"]);
}

#[test]
fn no_field_of_a_spec_is_ignored() {
    props::every_field_counts::<QemuLower>(&facts()).unwrap();
}

#[test]
fn what_the_host_lacks_is_named() {
    let mut spec = bare();
    spec.cpu_model = "Skylake-Server-v5".parse().unwrap();
    let mut facts = facts();
    let cpu = Need::CpuModel("Skylake-Server-v5".into());
    assert_eq!(refused(&spec, &facts), [("cpu.model".to_owned(), cpu)]);

    facts.host.kvm = false;
    facts.native.machines.clear();
    let host = |what: &str| (String::new(), Need::HostConfig(what.into()));
    let kvm = host("/dev/kvm is missing or not accessible");
    let machine = host("the VMM has no machine pc-q35-11.1 (this is QEMU 11.1.2)");
    assert_eq!(refused(&spec, &facts), [kvm, machine]);
}

/// In system mode roostd has no access to KVM, and only the launcher does.
#[test]
fn a_host_without_usable_cpu_models_only_loses_the_named_ones() {
    // The probe had no KVM, or KVM can provide none of the models in full.
    for models in [None, Some([].into())] {
        let mut facts = facts();
        facts.native.cpu_models = models;
        let mut spec = bare();
        let input = LowerInput {
            spec: &spec,
            facts: &facts,
        };
        props::audit::<QemuLower>(&input).unwrap().unwrap();
        props::every_field_counts::<QemuLower>(&facts).unwrap();
        spec.cpu_model = "EPYC-v4".parse().unwrap();
        let cpu = Need::Cap(Cap::CpuModels);
        assert_eq!(refused(&spec, &facts), [("cpu.model".to_owned(), cpu)]);
    }
}

/// The host decides which of the two names the CPU's virtualization has.
#[test]
fn a_guest_gets_nesting_only_if_its_spec_says_so() {
    let mut facts = facts();
    let cpu = |spec: &ResolvedVmSpec, facts: &PlatformFacts<QemuFacts>| {
        let plan = props::audit::<QemuLower>(&LowerInput { spec, facts });
        let args = plan.unwrap().unwrap().native.args;
        let flag = args.iter().position(|arg| print(arg) == "-cpu").unwrap();
        print(&args[flag + 1])
    };
    let off = "host,svm=off,vmx=off";
    let nested = ResolvedVmSpec {
        nested: true,
        ..bare()
    };
    for (vendor, on) in [
        ("AuthenticAMD", "host,svm=on,enforce=on"),
        ("GenuineIntel", "host,vmx=on,enforce=on"),
    ] {
        facts.host.cpu.vendor = vendor.into();
        assert_eq!((&*cpu(&bare(), &facts), &*cpu(&nested, &facts)), (off, on));
    }

    facts.host.nesting = false;
    assert_eq!(cpu(&bare(), &facts), off);
    let need = Need::Cap(Cap::Nested);
    assert_eq!(refused(&nested, &facts), [("cpu.nested".to_owned(), need)]);
}

#[test]
fn a_host_that_cannot_weigh_its_vms_says_so() {
    let mut facts = facts();
    let weighs = |facts: &PlatformFacts<QemuFacts>| {
        let offer = QemuLower::declared(facts).offer(facts);
        offer.has(Cap::CpuWeight)
    };
    assert_eq!(weighs(&facts), Ok(()));
    facts.host.weighs_cpus = false;
    let why = weighs(&facts).unwrap_err();
    assert!(why.contains("no control group"), "{why}");
}

#[test]
fn nothing_from_a_spec_can_become_an_option() {
    let mut spec = with_disk(bare(), "root", None);
    let slot = spec.disks[0].slot.clone();
    let paths = |spec: &ResolvedVmSpec| {
        let reasons = refused(spec, &facts()).into_iter();
        reasons.map(|(path, _)| path).collect::<Vec<_>>()
    };
    for serial in [
        "",
        "@",
        "a,b",
        "a\"b",
        "123456789012345678901",
        "roost-seed",
    ] {
        let serials = &mut spec.identity.disk_serials;
        serials.insert(slot.clone(), serial.into());
        assert_eq!(
            paths(&spec),
            ["identity.disk_serials.disk-root"],
            "{serial}"
        );
    }
}

#[test]
fn a_vm_without_an_identity_has_the_same_hardware_for_the_rest() {
    let mut spec = with_nic(with_disk(bare(), "root", QCOW2), &[]);
    let with = lower(&spec);
    spec.has.clear();
    let without = lower(&spec);
    assert_eq!((without.abi.smbios_uuid, without.abi.vmgenid), (None, None));
    assert_eq!(without.abi.pci, with.abi.pci);
    let mut gone = with.native.args;
    for arg in &without.native.args {
        let position = gone.iter().position(|known| known == arg).unwrap();
        gone.remove(position);
    }
    // One `-device` of several is gone, and nobody can tell which.
    let uuid = Arg::Lit(spec.identity.smbios_uuid.to_string());
    let device = Arg::Lit("-device".into());
    let [option, value, generation, last] = &gone[..] else {
        panic!("{gone:?}");
    };
    assert_eq!(
        [option, value, last],
        [&Arg::Lit("-uuid".into()), &uuid, &device]
    );
    assert!(format!("{generation:?}").contains("vmgenid"));
}

/// A guest calls its first disk `vda`, and people write such names down.
#[test]
fn a_seed_is_the_last_device_and_moves_no_other() {
    let mut spec = with_nic(with_disk(bare(), "root", QCOW2), &[]);
    let without = lower(&spec).abi.pci;
    spec.seed = Some(volume(200));
    let mut pci = lower(&spec).abi.pci;
    let last = pci.iter().max_by_key(|device| device.addr.bus).unwrap();
    assert_eq!(last.slot.to_string(), "seed");
    pci.retain(|device| without.contains(device));
    assert_eq!(pci, without);
}

#[test]
fn ports_must_exist_and_belong_to_one_device() {
    let mut spec = with_disk(with_disk(bare(), "a", None), "b", None);
    let slot = spec.disks[0].slot.clone();
    spec.identity.ports.insert(slot.clone(), 1);
    let path = |spec: &ResolvedVmSpec| refused(spec, &facts()).swap_remove(0).0;
    assert_eq!(path(&spec), "identity.ports");
    spec.identity.ports.insert(slot, 60);
    assert_eq!(path(&spec), "identity.ports.disk-a");
}

fn change(plan: &QemuArgv, from: &str, to: &str) -> QemuArgv {
    let change = |arg: &Arg| match arg {
        Arg::Lit(text) => Arg::Lit(text.replace(from, to)),
        Arg::Joined(parts) => Arg::Joined(
            parts
                .iter()
                .map(|part| match part {
                    Arg::Lit(text) => Arg::Lit(text.replace(from, to)),
                    other => other.clone(),
                })
                .collect(),
        ),
        other => other.clone(),
    };
    QemuArgv {
        args: plan.args.iter().map(change).collect(),
    }
}

fn hvf() -> PlatformFacts<QemuFacts> {
    hvf_with("")
}

fn hvf_with(extra: &str) -> PlatformFacts<QemuFacts> {
    let mut host = props::host(Arch::Aarch64);
    host.kvm = false;
    host.weighs_cpus = false;
    let probe = include_str!("data/probe-virt-11.1.2.jsonl")
        .lines()
        .take(4)
        .chain([r#"{"return":{"running":false,"status":"prelaunch"},"id":"hvf"}"#])
        .collect::<Vec<_>>()
        .join("\n");
    QemuHvfLower::interpret(&host, format!("{probe}\n{extra}").as_bytes()).unwrap()
}

#[test]
fn hvf_nesting_requires_a_paused_el2_machine_and_an_explicit_request() {
    let mut spec = arm_guest();
    spec.nested = true;
    for answer in [
        "",
        r#"{"return":false,"id":"el2"}"#,
        r#"{"error":{},"id":"el2"}"#,
        r#"{"return":"true","id":"el2"}"#,
    ] {
        let facts = hvf_with(answer);
        let offer = QemuHvfLower::declared(&facts).offer(&facts);
        assert!(offer.has(Cap::Nested).unwrap_err().contains("EL2"));
        let denied = QemuHvfLower::lower(&LowerInput {
            spec: &spec,
            facts: &facts,
        })
        .unwrap_err();
        assert!(denied.0.iter().any(|r| r.needs == Need::Cap(Cap::Nested)));
        assert!(
            QemuHvfLower::declared(&facts)
                .effective()
                .contains(&Cap::NestedOff)
        );
    }
    let facts = hvf_with(r#"{"return":true,"id":"el2"}"#);
    for nested in [true, false] {
        spec.nested = nested;
        let plan = props::audit::<QemuHvfLower>(&LowerInput {
            spec: &spec,
            facts: &facts,
        })
        .unwrap()
        .unwrap();
        assert_eq!(plan.abi.nested, nested);
        assert_eq!(QemuHvfLower::readback(&plan.native).unwrap().nested, nested);
        let option = if nested {
            "virtualization=on"
        } else {
            "virtualization=off"
        };
        for wrong in [
            "virtualization=auto",
            "virtualization=on,virtualization=off",
        ] {
            QemuHvfLower::readback(&change(&plan.native, option, wrong)).unwrap_err();
        }
    }
}

#[test]
fn hvf_uses_only_inherited_files_and_a_virtio_console() {
    let facts = hvf();
    let spec = arm_guest();
    let plan = props::audit::<QemuHvfLower>(&LowerInput {
        facts: &facts,
        spec: &spec,
    })
    .unwrap()
    .unwrap();
    assert!(plan.net.is_none() && plan.sidecars.is_empty());
    for (from, to) in [
        ("hvf", "tcg"),
        ("gic-version=3", "gic-version=3,dump-guest-core=off"),
        ("console.0", "console.1"),
        ("virtconsole", "serial"),
        ("memory-backend-ram", "memory-backend-memfd"),
    ] {
        QemuHvfLower::readback(&change(&plan.native, from, to)).unwrap_err();
    }
    QemuLower::readback(&plan.native).unwrap_err();
    insta::assert_snapshot!("golden_hvf", render(&plan));
    let mut spec = with_disk(spec, "data", None);
    props::audit::<QemuHvfLower>(&LowerInput {
        facts: &facts,
        spec: &spec,
    })
    .unwrap()
    .unwrap();
    spec.seed = Some(volume(3));
    let seed = props::audit::<QemuHvfLower>(&LowerInput {
        facts: &facts,
        spec: &spec,
    })
    .unwrap()
    .unwrap();
    assert!(render(&seed).contains("roost-seed"));
}

#[test]
fn hvf_accepts_only_raw_disks_and_keeps_placement_and_running_capabilities_in_sync() {
    let facts = hvf();
    let offer = QemuHvfLower::declared(&facts).offer(&facts);
    let raw = arm_guest();
    let plan = QemuHvfLower::lower(&LowerInput {
        spec: &raw,
        facts: &facts,
    })
    .unwrap();
    let running = plan.native.caps();
    for cap in [Cap::DiskOverlay, Cap::DiskGrow] {
        assert!(offer.has(cap).unwrap_err().contains("QEMU/HVF"));
        assert!(!running.contains(&cap));
    }
    for cap in [
        Cap::DiskSerial,
        Cap::Pause,
        Cap::Reset,
        Cap::AcpiShutdown,
        Cap::SerialConsole,
    ] {
        offer.has(cap).unwrap();
        assert!(running.contains(&cap), "{cap}");
    }
    let kvm = arm();
    let offer = QemuLower::declared(&kvm).offer(&kvm);
    for base in [QCOW2, Some((2, ImageFormat::Raw))] {
        let spec = with_disk(arm_guest(), "data", base);
        let rejected = QemuHvfLower::lower(&LowerInput {
            spec: &spec,
            facts: &facts,
        })
        .unwrap_err();
        assert!(
            rejected
                .0
                .iter()
                .any(|r| r.path == "disks.data.source" && r.needs == Need::Cap(Cap::DiskOverlay))
        );
        let plan = QemuLower::lower(&LowerInput {
            spec: &spec,
            facts: &kvm,
        })
        .unwrap();
        for cap in [Cap::DiskOverlay, Cap::DiskGrow] {
            offer.has(cap).unwrap();
            assert!(plan.native.caps().contains(&cap));
        }
    }
}

#[test]
fn a_running_guest_has_only_what_its_own_accelerator_gives() {
    let kvm = QemuLower::lower(&LowerInput {
        spec: &arm_guest(),
        facts: &arm(),
    });
    let hvf = QemuHvfLower::lower(&LowerInput {
        spec: &arm_guest(),
        facts: &hvf(),
    });
    let (kvm, hvf) = (kvm.unwrap().native, hvf.unwrap().native);
    assert!(kvm.caps().contains(&Cap::DiskGrow));
    assert!(hvf.caps().contains(&Cap::Pause) && !hvf.caps().contains(&Cap::DiskGrow));
    for (native, own) in [(&kvm, "kvm"), (&hvf, "hvf")] {
        for other in ["tcg", "nvmm", ""] {
            assert!(
                change(native, own, other).caps().is_empty(),
                "{own} {other}"
            );
        }
    }
    let mut silent = kvm;
    silent.args.retain(|arg| *arg != Arg::Lit("-accel".into()));
    assert!(silent.caps().is_empty());
}

#[test]
fn hvf_refuses_unavailable_devices_and_acceleration() {
    let mut facts = hvf();
    let report = QemuHvfLower::declared(&facts);
    assert_eq!(facts.limits.max_nics, 0);
    for cap in [
        Cap::PortForward,
        Cap::DirectKernel,
        Cap::StableMac,
        Cap::ReachLan,
        Cap::ReachInternet,
        Cap::VsockChannel,
        Cap::CpuWeight,
        Cap::SmbiosIdentity,
        Cap::CpuModels,
        Cap::Nested,
        Cap::VmGenId,
    ] {
        assert!(!report.effective().contains(&cap), "{cap:?}");
    }
    let refused = |spec: &ResolvedVmSpec, facts: &PlatformFacts<QemuFacts>| {
        QemuHvfLower::lower(&LowerInput { spec, facts }).unwrap_err()
    };
    let spec = with_nic(arm_guest(), &[(Protocol::Tcp, 2022, 22)]);
    assert!(
        refused(&spec, &facts)
            .0
            .iter()
            .any(|r| r.needs == Need::Cap(Cap::StableMac))
    );
    refused(&arm_guest(), &arm());
    let probe = include_bytes!("data/probe-virt-11.1.2.jsonl");
    QemuHvfLower::interpret(&facts.host, probe).unwrap_err();
    facts.host.arch = Arch::X86_64;
    assert!(!QemuHvfLower::declared(&facts).blocked.is_empty());
    facts.host.arch = Arch::Aarch64;
    facts.native.machines.clear();
    refused(&arm_guest(), &facts);
}

#[test]
fn virt_has_a_pl011_console_and_two_full_flash_banks() {
    let facts = arm();
    let spec = arm_guest();
    let input = LowerInput {
        spec: &spec,
        facts: &facts,
    };
    let plan = props::audit::<QemuLower>(&input).unwrap().unwrap();
    assert_eq!(plan.abi.machine.as_str(), "virt-11.1");
    assert_eq!(plan.abi.firmware.code_size, 64 << 20);
    assert_eq!(plan.abi.firmware.vars_size, 64 << 20);
    for (from, to) in [
        ("virt-11.1", "virt"),
        ("virtualization=off", "virtualization=on"),
        ("gic-version=3", "gic-version=2"),
        ("chardev:serial", "none"),
        ("host", "max"),
    ] {
        QemuLower::readback(&change(&plan.native, from, to)).unwrap_err();
    }
    insta::assert_snapshot!("golden_virt", render(&plan));
}

#[test]
fn a_qemu_build_without_kvm_is_unavailable_even_with_the_device() {
    let host = props::host(Arch::Aarch64);
    assert!(host.kvm);
    let probe = include_bytes!("data/probe-virt-11.1.2.jsonl");
    let facts = QemuLower::interpret(&host, probe).unwrap();
    assert!(refused(&arm_guest(), &facts).iter().any(
        |(_, need)| matches!(need, Need::HostConfig(reason) if reason.contains("KVM accelerator"))
    ));
}

#[test]
fn virt_respects_the_guest_and_host_requirements() {
    let mut facts = arm();
    let report = QemuLower::declared(&facts);
    let caps = report.effective();
    assert!(caps.contains(&Cap::NestedOff));
    assert!(caps.contains(&Cap::PersistentNvram));
    for cap in [
        Cap::Nested,
        Cap::CpuModels,
        Cap::VmGenId,
        Cap::SmbiosIdentity,
    ] {
        assert!(!caps.contains(&cap));
    }
    let mut spec = arm_guest();
    spec.has.insert(Cap::VmGenId);
    spec.has.insert(Cap::SmbiosIdentity);
    spec.nested = true;
    spec.cpu_model = "EPYC-v4".parse().unwrap();
    let failures = refused(&spec, &facts);
    for cap in [
        Cap::Nested,
        Cap::CpuModels,
        Cap::VmGenId,
        Cap::SmbiosIdentity,
    ] {
        assert!(
            failures.iter().any(|(_, need)| *need == Need::Cap(cap)),
            "{failures:?}"
        );
    }
    assert_eq!(
        refused(&bare(), &facts),
        [("arch".into(), Need::Arch(Arch::X86_64))]
    );
    facts.host.kvm = false;
    assert!(
        refused(&arm_guest(), &facts).iter().any(
            |(_, need)| matches!(need, Need::HostConfig(reason) if reason.contains("/dev/kvm"))
        )
    );
    facts.host.kvm = true;
    facts.native.machines.clear();
    assert!(
        refused(&arm_guest(), &facts).iter().any(
            |(_, need)| matches!(need, Need::HostConfig(reason) if reason.contains("virt-11.1"))
        )
    );
}

#[test]
fn readback_sees_a_wrong_rendering() {
    let spec = with_nic(with_disk(bare(), "root", QCOW2), &[]);
    let plan = lower(&spec);
    for (from, to) in [
        ("pc-q35-11.1", "pc-q35-11.0"),
        ("host", "max"),
        ("cpus=2,sockets=1,cores=2", "cpus=3,sockets=1,cores=3"),
        ("SERIAL0", "SERIAL1"),
        ("02:00:00", "02:00:01"),
        ("11111111-", "11111112-"),
        ("22222222-", "22222223-"),
        ("3653632", "4096"),
        ("\"0x2.4\"", "\"0x3.0\""),
        (
            "port-4\",\"driver\":\"virtio-net",
            "port-3\",\"driver\":\"virtio-net",
        ),
    ] {
        let wrong = change(&plan.native, from, to);
        let read = QemuLower::readback(&wrong);
        assert_ne!(read.as_ref(), Ok(&plan.abi), "{from} to {to}");
    }
    for (from, to) in [
        ("\"backing\":null,", ""),
        ("\"backing\":\"base-0\"", "\"backing\":\"other\""),
        ("/dev/fdset/", "/etc/"),
        ("\"driver\":\"file\"", "\"driver\":\"nbd\""),
        ("virtio-rng-pci", "vfio-pci"),
        ("monitor-qmp", "secret"),
        ("-rtc", "-fw_cfg"),
        ("cores=2", "cores=1"),
        ("host,svm=off,vmx=off", "host"),
        ("svm=off", "svm=on"),
        (",vmx=off", ""),
        ("vmx=off", "vmx=on"),
        ("vmx=off", "vmx=off,enforce=on"),
        ("size=2048M", "size=1024M"),
        ("smm=off", "smm=on"),
        ("hpet=off,", ""),
        ("driftfix=slew", "driftfix=none"),
        ("panic=shutdown", "panic=pause"),
        ("disable_s3=1", "disable_s3=0"),
        ("\"netdev\":\"net-0\"", "\"netdev\":\"net-1\""),
    ] {
        let wrong = change(&plan.native, from, to);
        assert_ne!(wrong, plan.native, "{from} is not in the plan");
        QemuLower::readback(&wrong).unwrap_err();
    }

    let mut spec = bare();
    spec.cpu_model = "EPYC-v4".parse().unwrap();
    let named = lower(&spec).native;
    let mut spec = bare();
    spec.nested = true;
    let nested = lower(&spec).native;
    for (plan, to) in [(&named, "enforce=off"), (&nested, "vmx=on")] {
        QemuLower::readback(&change(plan, "enforce=on", to)).unwrap_err();
    }
    let wrong = change(&nested, ",enforce=on", "");
    QemuLower::readback(&wrong).unwrap_err();
}

#[test]
fn a_new_disk_moves_no_other_device() {
    let small = with_nic(with_disk(bare(), "root", QCOW2), &[]);
    let large = with_disk(small.clone(), "data", None);
    let (small, large) = (lower(&small).abi, lower(&large).abi);
    assert_ne!(small.digest(), large.digest());
    for device in small.pci {
        assert!(large.pci.contains(&device), "{device:?} moved");
    }
}

proptest! {
    #[test]
    fn plans_hold_what_they_claim(spec in props::spec(Arch::X86_64)) {
        let facts = facts();
        let input = LowerInput { spec: &spec, facts: &facts };
        let plan = props::audit::<QemuLower>(&input).map_err(TestCaseError::fail)?;
        let plan = plan.expect("a complete spec was refused");
        let paths = plan.native.args.iter().filter(|arg| match arg {
            Arg::Joined(parts) => parts.contains(&Arg::RuntimePath(SocketFile::Net)),
            _ => false,
        });
        prop_assert_eq!(paths.count(), spec.nics.len());
    }

    #[test]
    fn an_x86_machine_list_cannot_run_arm_guests(spec in props::spec(Arch::Aarch64)) {
        let native = facts().native;
        for arch in [Arch::X86_64, Arch::Aarch64] {
            let facts = props::facts::<QemuLower>(arch, native.clone());
            let input = LowerInput { spec: &spec, facts: &facts };
            prop_assert_eq!(props::audit::<QemuLower>(&input), Ok(None));
        }
    }

    #[test]
    fn arm_plans_hold_what_they_claim(mut spec in props::spec(Arch::Aarch64)) {
        spec.nested = false;
        spec.cpu_model = roost_spec::CpuModel::Host;
        spec.has.remove(&Cap::VmGenId);
        spec.has.remove(&Cap::SmbiosIdentity);
        let facts = arm();
        let input = LowerInput { spec: &spec, facts: &facts };
        let plan = props::audit::<QemuLower>(&input).map_err(TestCaseError::fail)?;
        prop_assert!(plan.is_some());
    }

    #[test]
    fn strange_arguments_and_probes_never_panic(
        args in proptest::collection::vec("-(device|blockdev|smp|m|object|cpu)|.*", 0..8),
        probe in proptest::collection::vec(any::<u8>(), 0..200),
    ) {
        let args = args.into_iter().map(Arg::Lit).collect();
        let _ = QemuLower::readback(&QemuArgv { args });
        let _ = QemuLower::interpret(&props::host(Arch::X86_64), &probe);
    }
}
