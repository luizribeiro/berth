#![allow(clippy::unwrap_used)]

use std::{env, fmt::Write, fs, path::Path};

use roost_backend_fake::FakeLower;
use roost_backend_qemu::{QemuHvfLower, QemuLower};
use roost_backend_vz::VzLower;
use roost_caps::{Cap, Need, Needs, Offer, PlatformFacts};
use roost_lower::{
    Lower, LowerInput,
    props::{self, Devices},
};
use roost_spec::{FirmwareKind, ResolvedVmSpec};
use roost_types::Arch;

const X86: &[u8] = include_bytes!("../../../backends/qemu/tests/data/probe-11.1.2.jsonl");
const ARM: &str = include_str!("../../../backends/qemu/tests/data/probe-virt-11.1.2.jsonl");

#[track_caller]
fn contract<L: Lower>(facts: &PlatformFacts<L::Facts>, devices: Devices) -> Offer {
    let offer = L::offer(facts);
    assert_eq!(offer.accelerator.as_deref(), L::ACCELERATOR);
    assert!(offer.blocked.is_empty(), "{:?}", offer.blocked);
    assert!(!offer.caps.contains(&Cap::DiskMaterialize));
    for &cap in Cap::ALL {
        let mut needs = Needs::default();
        needs.ask(cap, "placement.require.capabilities");
        let reasons = offer.refuse(&needs).0;
        if offer.caps.contains(&cap) {
            assert!(reasons.is_empty(), "{cap} was offered and then refused");
        } else {
            assert!(
                reasons
                    .iter()
                    .any(|r| r.needs == Need::Cap(cap) && !r.hint.is_empty()),
                "{} did not explain why it lacks {cap}",
                L::ID
            );
        }
    }

    let mut spec = props::offered(&offer).unwrap();
    let audit = |spec: &ResolvedVmSpec| props::audit::<L>(&LowerInput { facts, spec }).unwrap();
    let plan = audit(&spec).expect("every working probe must yield a launchable spec");
    if devices == Devices::Framework {
        assert!(!spec.nics.is_empty() && plan.net.is_none());
        assert!(!plan.abi.macs.is_empty() && plan.abi.pci.is_empty());
        assert!(!spec.identity.ports.is_empty());
        let mut moved = spec.clone();
        moved
            .identity
            .ports
            .values_mut()
            .for_each(|port| *port += 1);
        assert_eq!(audit(&moved).unwrap(), plan);
    }
    if offer.has(Cap::BootUefi).is_err() {
        assert_eq!(spec.firmware, FirmwareKind::Linux);
    }
    spec.vcpus = offer.limits.max_vcpus + 1;
    assert!(audit(&spec).is_none(), "{offer:?}");
    props::every_field_counts_with::<L>(facts, devices).unwrap();
    offer
}

#[track_caller]
fn blocked<L: Lower>(facts: &PlatformFacts<L::Facts>) {
    let report = L::declared(facts);
    assert!(!report.blocked.is_empty());
    assert!(report.effective().is_empty());
    let spec = props::example(facts.host.arch);
    assert!(
        props::audit::<L>(&LowerInput { facts, spec: &spec })
            .unwrap()
            .is_none()
    );
}

struct Column {
    name: &'static str,
    offers: Vec<Offer>,
}

impl Column {
    fn cell(&self, cap: Cap) -> &'static str {
        let count = self.offers.iter().filter(|o| o.caps.contains(&cap)).count();
        match count {
            _ if cap == Cap::DiskMaterialize => "Node",
            0 if self
                .offers
                .iter()
                .any(|o| o.lacking.contains_key(cap.key())) =>
            {
                "Unavailable"
            }
            0 => "—",
            n if n == self.offers.len() => "Yes",
            _ => "Varies",
        }
    }
}

fn kvm(arch: Arch, name: &'static str, probe: &[u8]) -> Column {
    let mut facts = QemuLower::interpret(&props::host(arch), probe).unwrap();
    // The ARM machine list was captured with an emulator on x86.
    if arch == Arch::Aarch64 {
        facts.native.kvm_present = true;
    }
    let full = contract::<QemuLower>(&facts, Devices::Host);
    facts.host.nesting = false;
    facts.host.weighs_cpus = false;
    facts.native.cpu_models = None;
    let limited = contract::<QemuLower>(&facts, Devices::Host);
    facts.host.kvm = false;
    blocked::<QemuLower>(&facts);
    Column {
        name,
        offers: vec![full, limited],
    }
}

fn hvf() -> Column {
    let mut host = props::host(Arch::Aarch64);
    host.kvm = false;
    let probe = format!(
        r#"{ARM}
{{"return":{{"running":false,"status":"prelaunch"}},"id":"hvf"}}"#
    );
    let mut facts = QemuHvfLower::interpret(&host, probe.as_bytes()).unwrap();
    let limited = contract::<QemuHvfLower>(&facts, Devices::Host);
    facts.native.hvf_el2 = true;
    let full = contract::<QemuHvfLower>(&facts, Devices::Host);
    facts.native.hvf = false;
    blocked::<QemuHvfLower>(&facts);
    Column {
        name: "HVF ARM64",
        offers: vec![full, limited],
    }
}

fn vz() -> Column {
    let mut host = props::host(Arch::Aarch64);
    host.kvm = false;
    let facts = |direct, efi| {
        let probe = serde_json::json!({
            "minMemoryMiB": 4, "maxMemoryMiB": 8192, "minVcpus": 1, "maxVcpus": 8,
            "directKernel": direct, "efi": efi, "nested": efi, "pause": efi, "vsock": efi, "seed": efi,
        });
        VzLower::interpret(&host, &serde_json::to_vec(&probe).unwrap()).unwrap()
    };
    blocked::<VzLower>(&facts(false, false));
    Column {
        name: "VZ ARM64",
        offers: vec![
            contract::<VzLower>(&facts(true, false), Devices::Framework),
            contract::<VzLower>(&facts(false, true), Devices::Framework),
            contract::<VzLower>(&facts(true, true), Devices::Framework),
        ],
    }
}

#[test]
fn backend_support_is_current() {
    let fake = FakeLower::interpret(&props::host(Arch::X86_64), &[]).unwrap();
    let columns = [
        kvm(Arch::X86_64, "KVM x86_64", X86),
        kvm(Arch::Aarch64, "KVM ARM64", ARM.as_bytes()),
        hvf(),
        vz(),
        Column {
            name: "Fake x86_64",
            offers: vec![contract::<FakeLower>(&fake, Devices::Host)],
        },
    ];
    let mut page = String::from(
        r#"---
title: Backend capabilities
description: Compare the capabilities Roost offers for QEMU with KVM or HVF, Apple VZ and the test simulator.
---

Roost generates this table from offline tests that check placement, launch plans and guest hardware identity using simulated hosts. These tests start no guests. [Compare everyday tasks](/docs/backends/) or run `roost node capabilities` to see what your hosts offer.

- **Yes** means every working configuration in the tests offers the capability. **Varies** means some offer it.
- **Unavailable** means the backend declares it but all tested configurations disable it. A dash means none declares it.
- **Node** means the host needs an isolated image worker. Check `roost storage capabilities` for pool support.

A blocked backend offers nothing. The table excludes blocked configurations.

| Capability |"#,
    );
    for column in &columns {
        write!(page, " {} |", column.name).unwrap();
    }
    writeln!(page, "\n| --- |{}", " --- |".repeat(columns.len())).unwrap();
    for &cap in Cap::ALL {
        write!(page, "| `{cap}` |").unwrap();
        for column in &columns {
            write!(page, " {} |", column.cell(cap)).unwrap();
        }
        page.push('\n');
    }
    page.push_str(r#"
## What varies

- **QEMU/KVM** on Linux depends on the host CPU, the KVM nesting setting and the CPU controller. The ARM64 tests use an emulated machine list.
- **QEMU/HVF** on Apple silicon needs EL2 for nesting. Disks must be raw and the VM must stop before a disk grows.
- **VZ** on Apple silicon depends on the bundled helper, kernel and initramfs, and host hardware. Direct boot and EFI can coexist. VZ supports full NAT but cannot restrict access to the internet or LAN alone.
- **Fake** simulates a backend for tests. Its offers describe the simulation only.

## Capability names

"#);
    for &cap in Cap::ALL {
        writeln!(page, "- `{cap}` — {}", cap.meta().doc).unwrap();
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../docs/guide/backend-support.md");
    if env::var("ROOST_UPDATE_MATRIX").as_deref() == Ok("1") {
        fs::write(&path, &page).unwrap();
    }
    assert_eq!(fs::read_to_string(path).unwrap(), page, "run `just matrix`");
}
