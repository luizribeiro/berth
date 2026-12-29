#![allow(clippy::unwrap_used)]

use std::{
    collections::BTreeMap,
    env,
    fmt::Write,
    path::Path,
    process::{Command, Output},
};

use roost_backend_fake::FakeLower;
use roost_backend_qemu::{QemuHvfLower, QemuLower};
use roost_backend_vz::VzLower;
use roost_caps::{Cap, Need, Needs, Offer, PlatformFacts};
use roost_conformance::target_id;
use roost_hostfx::Backend;
use roost_lower::{
    Lower, LowerInput, NativePlan,
    props::{self, Devices},
};
use roost_privd_proto::HostMode;
use roost_spec::{FirmwareKind, ResolvedVmSpec};
use roost_types::Arch;
use serde_json::{Value, json};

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
    assert!(
        !plan.native.caps().is_empty(),
        "{} does not recognize the accelerator of its own launch plan",
        L::ID
    );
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
    /// What its capabilities depend on. The page says it once for columns that share it.
    varies: &'static str,
    /// The system whose hypervisor it needs. A simulation has none, although its bench has a host.
    host_os: Option<&'static str>,
    /// Why `roost-conformance` has no cases for it, or `None` if it lists them.
    no_cases: Option<&'static str>,
    offers: Vec<Offer>,
}

const X86_GUEST: &str = "the conformance guest contains x86 instructions and expects a Q35 machine";

/// The reference configurations of a backend.
fn configurations(backend: Backend) -> Vec<Column> {
    match backend {
        Backend::Qemu => vec![
            kvm(Arch::X86_64, "KVM x86_64", X86),
            kvm(Arch::Aarch64, "KVM ARM64", ARM.as_bytes()),
            hvf(),
        ],
        Backend::Vz => vec![vz()],
        Backend::Fake => vec![
            fake(Arch::X86_64, "Fake x86_64"),
            fake(Arch::Aarch64, "Fake ARM64"),
        ],
    }
}

impl Column {
    fn cell(&self, cap: Cap) -> (&'static str, &'static str) {
        let count = self.offers.iter().filter(|o| o.caps.contains(&cap)).count();
        match count {
            _ if cap == Cap::DiskMaterialize => ("Node", "node"),
            0 if self
                .offers
                .iter()
                .any(|o| o.lacking.contains_key(cap.key())) =>
            {
                ("Unavailable", "unavailable")
            }
            0 => ("—", "no"),
            n if n == self.offers.len() => ("Yes", "yes"),
            _ => ("Varies", "varies"),
        }
    }

    fn target(&self) -> Value {
        let first = &self.offers[0];
        for offer in &self.offers {
            assert_eq!(offer.backend, first.backend);
            assert_eq!(offer.accelerator, first.accelerator);
            assert_eq!(offer.arch, first.arch);
        }
        let backend = first.backend.as_str();
        let accelerator = first.accelerator.as_deref();
        let offers: BTreeMap<_, _> = Cap::ALL
            .iter()
            .map(|&cap| (cap.key(), self.cell(cap).1))
            .collect();
        let (bench_os, cases, external) = match self.no_cases {
            None => listed_cases(&self.offers),
            Some(why) => {
                let error = report(first, &[])
                    .expect_err(&format!("{} has cases, although {why}", self.name));
                assert_eq!(error.status.code(), Some(2), "{error:?}");
                (Value::Null, vec![], vec![])
            }
        };
        let execution = match self.host_os {
            Some(host_os) => {
                assert!(bench_os.is_null() || bench_os == host_os, "{}", self.name);
                "hardware"
            }
            None => "simulation",
        };
        json!({
            "id": id(first),
            "execution": execution,
            "host_os": self.host_os,
            "bench_os": bench_os,
            "external": external,
            "backend": backend,
            "accelerator": accelerator,
            "arch": first.arch,
            "offers": offers,
            "cases": cases,
            "no_cases": self.no_cases,
        })
    }
}

fn id(offer: &Offer) -> String {
    target_id(
        offer.backend.as_str(),
        offer.accelerator.as_deref(),
        offer.arch,
    )
}

/// What `roost-conformance` lists for a backend, or how it refuses.
fn report(offer: &Offer, names: &[String]) -> Result<Value, Output> {
    let file = tempfile::NamedTempFile::new().unwrap();
    // An executed report omits the capabilities unavailable on the machine that ran it.
    let mut command = Command::new(env!("CARGO_BIN_EXE_roost-conformance"));
    command
        .arg(id(offer))
        .args(["--list", "--report"])
        .arg(file.path());
    for name in names {
        command.args(["--case", name]);
    }
    let output = command.output().unwrap();
    if !output.status.success() {
        return Err(output);
    }
    Ok(serde_json::from_reader(file).unwrap())
}

fn list(offer: &Offer, names: &[String]) -> (Value, Vec<Value>) {
    let mut report = report(offer, names).unwrap();
    assert_eq!(report["backend"], offer.backend.as_str());
    assert_eq!(report["accelerator"], json!(offer.accelerator));
    assert_eq!(report["arch"], json!(offer.arch));
    assert!(report["bench_os"].is_string());
    assert!(report["offer"].is_null());
    let rows = serde_json::from_value(report["results"].take()).unwrap();
    (report["bench_os"].take(), rows)
}

fn listed_cases(offers: &[Offer]) -> (Value, Vec<Value>, Vec<Value>) {
    let (bench_os, mut rows) = list(&offers[0], &[]);
    // A capability can be missing on one reference host and offered on another.
    let refusals: Vec<_> = Cap::ALL
        .iter()
        .filter(|&&cap| offers.iter().any(|offer| offer.has(cap).is_err()))
        .map(|cap| format!("refusal::{cap}"))
        .collect();
    if !refusals.is_empty() {
        let (_, checks) = list(&offers[0], &refusals);
        assert_eq!(checks.len(), refusals.len());
        rows.extend(checks);
    }
    let mut cases = Vec::new();
    let mut external = Vec::new();
    for row in rows {
        assert_eq!(row["status"], "not-run");
        if row["kind"] == "external" {
            external.extend_from_slice(row["shows"].as_array().unwrap());
        }
        if matches!(
            row["kind"].as_str(),
            Some("scenario" | "contract" | "negative" | "refusal")
        ) {
            assert!(
                ["shows", "refuses"]
                    .iter()
                    .any(|key| !row[*key].as_array().unwrap().is_empty()),
                "missing feature links for {}",
                row["name"]
            );
            cases.push(json!({
                "name": row["name"],
                "kind": row["kind"],
                "shows": row["shows"],
                "refuses": row["refuses"],
            }));
        }
    }
    assert!(!cases.is_empty());
    (bench_os, cases, external)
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
        varies: "**QEMU/KVM** on Linux depends on the host CPU, the KVM nesting setting and the CPU controller. The ARM64 tests use an emulated machine list.",
        host_os: Some("linux"),
        no_cases: (arch == Arch::Aarch64).then_some(X86_GUEST),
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
        varies: "**QEMU/HVF** on Apple silicon needs EL2 for nesting. Disks must be raw and the VM must stop before a disk grows.",
        host_os: Some("macos"),
        no_cases: Some(X86_GUEST),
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
        varies: "**VZ** on Apple silicon depends on the bundled helper, kernel and initramfs, and host hardware. Direct boot and EFI can coexist. VZ supports full NAT but cannot restrict access to the internet or LAN alone.",
        host_os: Some("macos"),
        no_cases: Some(X86_GUEST),
        offers: vec![
            contract::<VzLower>(&facts(true, false), Devices::Framework),
            contract::<VzLower>(&facts(false, true), Devices::Framework),
            contract::<VzLower>(&facts(true, true), Devices::Framework),
        ],
    }
}

fn fake(arch: Arch, name: &'static str) -> Column {
    let facts = FakeLower::interpret(&props::host(arch), &[]).unwrap();
    Column {
        name,
        varies: "**Fake** simulates a backend for tests. Its offers describe the simulation only.",
        host_os: None,
        no_cases: (arch == Arch::Aarch64).then_some(X86_GUEST),
        offers: vec![contract::<FakeLower>(&facts, Devices::Host)],
    }
}

/// The names that `just conformance` takes in place of a target ID.
fn shorthands(targets: &[Value]) -> BTreeMap<&str, &str> {
    let mut shorthands = BTreeMap::new();
    for target in targets.iter().filter(|t| t["no_cases"].is_null()) {
        let backend = target["backend"].as_str().unwrap();
        let id = target["id"].as_str().unwrap();
        shorthands.entry(backend).or_insert(id);
    }
    shorthands
}

#[test]
fn a_backend_stands_for_its_first_target_with_cases() {
    let targets = [
        ("both-1", "both", None),
        ("both-2", "both", None),
        ("later-1", "later", Some("no guest")),
        ("later-2", "later", None),
        ("never-1", "never", Some("no guest")),
    ]
    .map(|(id, backend, no_cases)| json!({ "id": id, "backend": backend, "no_cases": no_cases }));
    let expected = BTreeMap::from([("both", "both-1"), ("later", "later-2")]);
    assert_eq!(shorthands(&targets), expected);
}

/// The backends for guests on each system, which `roost vm restore` and the Nix modules offer. The
/// first entry is the default.
fn usable() -> BTreeMap<&'static str, Vec<&'static str>> {
    let systems = [
        ("x86_64-linux", "linux", "x86_64"),
        ("aarch64-linux", "linux", "aarch64"),
        ("aarch64-darwin", "macos", "aarch64"),
    ];
    let usable = systems.map(|(system, os, arch)| {
        let refused = |b: Backend, mode| b.refused(os, arch, mode).is_some();
        let default = Backend::default_on(os);
        let mut backends = Backend::ALL.to_vec();
        backends.retain(|b| *b != Backend::Fake);
        backends.retain(|b| !refused(*b, HostMode::User) || !refused(*b, HostMode::System));
        assert!(backends.contains(&default), "{system} refuses {default}");
        backends.sort_by_key(|b| *b != default);
        (system, backends.iter().map(|b| b.key()).collect())
    });
    usable.into()
}

#[test]
fn backend_support_is_current() {
    let mut backends = Backend::ALL.to_vec();
    // The guides start with QEMU, and nobody chooses the simulation for a host.
    backends.sort_by_key(|backend| match backend {
        Backend::Qemu => 0,
        Backend::Fake => 2,
        _ => 1,
    });
    let mut columns = Vec::new();
    for backend in backends {
        let own = configurations(backend);
        assert!(!own.is_empty(), "{backend} has no column");
        for offer in own.iter().flat_map(|column| &column.offers) {
            assert_eq!(offer.backend.as_str(), backend.key(), "see `Lower::ID`");
        }
        columns.extend(own);
    }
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
"#,
    );
    page.push_str("\n| Capability |");
    for column in &columns {
        write!(page, " {} |", column.name).unwrap();
    }
    writeln!(page, "\n| --- |{}", " --- |".repeat(columns.len())).unwrap();
    for &cap in Cap::ALL {
        write!(page, "| `{cap}` |").unwrap();
        for column in &columns {
            write!(page, " {} |", column.cell(cap).0).unwrap();
        }
        page.push('\n');
    }
    page.push_str("\n## What varies\n\n");
    let mut varies: Vec<_> = columns.iter().map(|column| column.varies).collect();
    varies.dedup();
    for what in varies {
        writeln!(page, "- {what}").unwrap();
    }
    page.push_str("\n## Capability names\n\n");
    for &cap in Cap::ALL {
        writeln!(page, "- `{cap}` — {}", cap.meta().doc).unwrap();
    }
    let targets: Vec<_> = columns.iter().map(Column::target).collect();
    let mut catalogue = json!({ "shorthands": shorthands(&targets), "targets": targets });
    catalogue.sort_all_objects();
    let catalogue = serde_json::to_string_pretty(&catalogue).unwrap() + "\n";
    let usable = serde_json::to_string_pretty(&usable()).unwrap() + "\n";
    for (file, expected) in [
        ("../../../docs/guide/backend-support.md", page),
        ("catalogue.json", catalogue),
        ("../../bin/roost/backends.json", usable),
    ] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(file);
        roost_forms::check_generated(path, &expected);
    }
}
