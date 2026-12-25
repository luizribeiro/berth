use std::collections::{BTreeMap, BTreeSet};

use berth_types::Arch;
use serde::{Deserialize, Serialize};

use crate::{
    BackendId, Cap, CapSet, Limits, Need, Needs, Rejection, Rejections, catalogue::known_pairs,
    known_caps,
};

/// What a backend can do on one host, as every node of the fleet may know it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Offer {
    pub backend: BackendId,
    pub arch: Arch,
    #[serde(deserialize_with = "known_caps")]
    pub caps: CapSet,
    /// Why the host lacks what the backend has elsewhere, by the key of the capability.
    pub lacking: BTreeMap<String, String>,
    /// Pairs that one VM cannot use together.
    #[serde(deserialize_with = "known_pairs")]
    pub conflicts: Vec<(Cap, Cap)>,
    pub limits: Limits,
    pub cpu_models: BTreeSet<String>,
    /// Why no VM can run here at all.
    pub blocked: Vec<String>,
}

impl Offer {
    /// Everything that a VM needs and that is not there. Placement, the node and every backend ask
    /// this one question, so they cannot answer it differently.
    pub fn refuse(&self, needs: &Needs) -> Rejections {
        let mut rejections = self.compare(needs);
        // All the rest follows from these.
        let is_of_the_host =
            |why: &Rejection| matches!(why.needs, Need::HostConfig(_) | Need::Arch(_));
        if rejections.0.iter().any(is_of_the_host) {
            rejections.0.retain(is_of_the_host);
        }
        rejections
    }

    /// What a change of a VM asks for on top of what the VM needed before, and that is not there. So
    /// the owner of a VM that this host cannot run any more can change everything else.
    pub fn refuse_more(&self, before: &Needs, after: &Needs) -> Rejections {
        self.compare(after).beyond(&self.compare(before))
    }

    fn compare(&self, needs: &Needs) -> Rejections {
        let Needs {
            arch,
            caps,
            vcpus,
            memory,
            disks,
            nics,
            cpu_model,
        } = needs;
        let Limits {
            max_vcpus,
            max_memory,
            max_disks,
            max_nics,
        } = self.limits;
        let mut rejections = Rejections::default();
        for why in &self.blocked {
            rejections.push("", Need::HostConfig(why.clone()), no_vm(why));
        }
        if let Some(arch) = arch.filter(|arch| *arch != self.arch) {
            let hint = format!("this host runs {} guests and not {arch}", self.arch);
            rejections.push("arch", Need::Arch(arch), hint);
        }

        let vcpus = (u64::from(*vcpus), max_vcpus.into());
        let disks = (u64::from(*disks), max_disks.into());
        let nics = (u64::from(*nics), max_nics.into());
        for (path, (wanted, max), name) in [
            ("cpu.vcpus", vcpus, "vCPUs"),
            ("memory.mib", (memory.0, max_memory.0), "MiB of memory"),
            ("disks", disks, "disks"),
            ("nics", nics, "network interfaces"),
        ] {
            if wanted > max {
                let hint = format!("a VM can have at most {max} {name} here");
                let name = name.to_owned();
                rejections.push(path, Need::Limit { name, wanted, max }, hint);
            }
        }
        for (&cap, path) in caps {
            if let Err(why) = self.has(cap) {
                rejections.push(path, Need::Cap(cap), why);
            }
        }
        for (first, second) in &self.conflicts {
            if let (Some(path), true) = (caps.get(first), caps.contains_key(second)) {
                let backend = &self.backend;
                let hint =
                    format!("the backend {backend} cannot have {first} and {second} in one VM");
                rejections.push(path, Need::Combination([*first, *second].into()), hint);
            }
        }
        if let Some(model) = cpu_model
            && (self.caps.contains(&Cap::CpuModels) || !self.blocked.is_empty())
            && !self.cpu_models.contains(model)
        {
            let hint = format!(
                "this host cannot provide every feature of a {model} CPU; name another model, or \
                 leave out cpu.model"
            );
            rejections.push("cpu.model", Need::CpuModel(model.clone()), hint);
        }
        rejections
    }

    /// Whether a VM on this host can use something, and if not, why.
    pub fn has(&self, cap: Cap) -> Result<(), String> {
        if self.caps.contains(&cap) {
            return Ok(());
        }
        if let Some(why) = self.blocked.first() {
            return Err(no_vm(why));
        }
        let why = self.lacking.get(cap.key()).map(String::as_str);
        Err(cap.lack(&format!("the backend {}", self.backend), why))
    }
}

fn no_vm(why: &str) -> String {
    format!("this host cannot run VMs: {why}")
}

#[cfg(test)]
mod tests {
    use berth_types::{MiB, SemVer};

    use super::*;
    use crate::{CapReport, CpuFacts, HostFacts, PlatformFacts, Unavailability};

    fn facts() -> PlatformFacts {
        PlatformFacts {
            backend: "test".parse().unwrap(),
            vmm_version: SemVer::new(1, 0, 0),
            host: HostFacts {
                arch: Arch::X86_64,
                kernel: "6.18.0".into(),
                kvm: true,
                nested: false,
                cpu: CpuFacts {
                    vendor: "AuthenticAMD".into(),
                    model: "Test".into(),
                    threads: 8,
                },
                memory: MiB(8192),
            },
            limits: Limits {
                max_vcpus: 8,
                max_memory: MiB(4096),
                max_disks: 2,
                max_nics: 1,
            },
            native: (),
        }
    }

    fn report() -> CapReport {
        let mut report = CapReport::new(Cap::ALL.iter().copied().collect(), facts().limits);
        report.cpu_models.insert("EPYC-v4".into());
        report
    }

    fn needs() -> Needs {
        let mut needs = Needs {
            arch: Some(Arch::X86_64),
            vcpus: 8,
            memory: MiB(4096),
            disks: 2,
            nics: 1,
            cpu_model: Some("EPYC-v4".into()),
            ..Needs::default()
        };
        needs.ask(Cap::BootUefi, "firmware.kind");
        needs.ask(Cap::CpuModels, "cpu.model");
        needs.ask(Cap::CpuModels, "never.named");
        needs
    }

    fn refusals(report: &CapReport, needs: &Needs) -> Vec<(String, String)> {
        let rejections = report.offer(&facts()).refuse(needs).0.into_iter();
        rejections.map(|why| (why.path, why.hint)).collect()
    }

    #[test]
    fn each_need_is_refused_by_the_field_that_asks_for_it() {
        assert_eq!(refusals(&report(), &needs()), []);
        type Bend = fn(&mut CapReport, &mut Needs);
        let table: [(Bend, &str, &str); 9] = [
            (|_, n| n.vcpus = 9, "cpu.vcpus", "at most 8 vCPUs"),
            (|_, n| n.memory.0 += 1, "memory.mib", "at most 4096 MiB"),
            (|_, n| n.disks = 3, "disks", "at most 2 disks"),
            (|_, n| n.nics = 2, "nics", "at most 1 network interfaces"),
            (
                |_, n| n.arch = Some(Arch::Aarch64),
                "arch",
                "x86_64 guests and not aarch64",
            ),
            (
                |_, n| n.cpu_model = Some("Skylake-v5".into()),
                "cpu.model",
                "every feature of a Skylake-v5 CPU",
            ),
            (
                |r, _| {
                    r.caps.remove(&Cap::BootUefi);
                },
                "firmware.kind",
                "the backend test cannot boot a guest through UEFI firmware",
            ),
            (
                |r, _| {
                    let why = Unavailability::NotKnown("KVM does not answer".into());
                    r.unavailable.insert(Cap::CpuModels, why);
                },
                "cpu.model",
                "on this host: berth could not find out, because KVM does not answer",
            ),
            (
                |r, _| r.conflicts.push((Cap::BootUefi, Cap::CpuModels)),
                "firmware.kind",
                "cannot have boot.uefi and cpu.models in one VM",
            ),
        ];
        for (bend, path, reason) in table {
            let (mut report, mut needs) = (report(), needs());
            bend(&mut report, &mut needs);
            let refusals = refusals(&report, &needs);
            assert_eq!(refusals.len(), 1, "{refusals:?}");
            assert_eq!(refusals[0].0, path);
            assert!(refusals[0].1.contains(reason), "{refusals:?}");
        }
    }

    #[test]
    fn a_change_is_refused_only_for_what_it_adds() {
        let mut too_large = needs();
        too_large.vcpus = 10;
        let changed = |report: &CapReport, change: fn(&mut Needs)| {
            let mut after = too_large.clone();
            change(&mut after);
            let offer = report.offer(&facts());
            let refused = offer.refuse_more(&too_large, &after).0.into_iter();
            refused.map(|why| why.path).collect::<Vec<_>>()
        };
        let mut lacking = report();
        lacking.caps.remove(&Cap::BootUefi);
        let mut blocked = report();
        let kvm = Unavailability::MissingDevice("/dev/kvm".into());
        blocked.blocked.push(kvm);
        for report in [lacking, blocked] {
            for less in [
                (|_| {}) as fn(&mut Needs),
                |needs| needs.vcpus = 9,
                |needs| needs.memory = MiB(1),
                |needs| needs.cpu_model = None,
            ] {
                assert_eq!(changed(&report, less), [""; 0]);
            }
            for (more, path) in [
                ((|needs| needs.vcpus = 11) as fn(&mut Needs), "cpu.vcpus"),
                (|needs| needs.nics = 2, "nics"),
                (|needs| needs.ask(Cap::DirectKernel, "a.field"), "a.field"),
                (
                    |needs| needs.cpu_model = Some("Nonsense-v9".into()),
                    "cpu.model",
                ),
            ] {
                let report = CapReport {
                    caps: &report.caps - &[Cap::DirectKernel].into(),
                    ..report.clone()
                };
                assert_eq!(changed(&report, more), [path]);
            }
        }
    }

    #[test]
    fn a_host_without_kvm_names_that_and_no_field() {
        let mut report = report();
        let kvm = Unavailability::MissingDevice("/dev/kvm".into());
        report.blocked.push(kvm);
        assert!(report.effective().is_empty());
        let reason = "this host cannot run VMs: /dev/kvm is missing or not accessible";
        assert_eq!(
            refusals(&report, &needs()),
            [(String::new(), reason.to_owned())]
        );
        let offer = report.offer(&facts());
        assert_eq!(offer.refuse(&needs()).to_string(), reason);
        assert_eq!(offer.has(Cap::Reset), Err(reason.to_owned()));
    }

    /// Whoever reads that a capability is missing on a host, and not why, looks in the wrong place.
    #[test]
    fn a_capability_that_is_declared_and_not_offered_comes_with_the_reason() {
        let mut report = report();
        for cap in [Cap::BootUefi, Cap::Pause] {
            report.caps.remove(&cap);
            report.experimental.insert(cap);
        }
        let offer = report.offer(&facts());
        for (cap, reason) in [
            (
                Cap::Pause,
                "cannot pause a guest on this host: it is experimental",
            ),
            (
                Cap::PersistentNvram,
                "on this host: it needs boot.uefi, which is missing",
            ),
        ] {
            let why = offer.has(cap).unwrap_err();
            assert!(why.contains(reason), "{why}");
        }
        let without_reason = Cap::ALL.iter().filter(|cap| offer.has(**cap).is_err());
        let without_reason = without_reason.filter(|cap| !offer.lacking.contains_key(cap.key()));
        assert_eq!(without_reason.count(), 0);
    }

    /// Nodes of this release go on sending it. A field that comes later needs a default that promises
    /// nothing.
    #[test]
    fn an_offer_of_the_first_release_still_parses() {
        let offer: Offer = serde_json::from_str(
            r#"{
                "backend": "qemu", "arch": "x86_64",
                "caps": ["boot.uefi", "lifecycle.pause"],
                "lacking": {"cpu.models": "the host has no KVM"},
                "conflicts": [["boot.uefi", "lifecycle.pause"]],
                "limits": {"max_vcpus": 8, "max_memory": 4096, "max_disks": 2, "max_nics": 1},
                "cpuModels": ["EPYC-v4"],
                "blocked": []
            }"#,
        )
        .unwrap();
        assert_eq!(offer.has(Cap::Pause), Ok(()));
        assert_eq!(offer.limits.max_disks, 2);
    }

    #[test]
    fn an_offer_of_a_newer_release_still_parses() {
        let mut json = serde_json::to_value(report().offer(&facts())).unwrap();
        json["caps"] = serde_json::json!(["snapshot.memory", "boot.uefi"]);
        json["conflicts"] = serde_json::json!([["snapshot.memory", "boot.uefi"]]);
        json["lacking"] = serde_json::json!({ "snapshot.memory": "no space" });
        json["queues"] = serde_json::json!(4);
        let offer: Offer = serde_json::from_value(json).unwrap();
        assert_eq!(offer.caps, [Cap::BootUefi].into());
        assert!(offer.conflicts.is_empty());
    }
}
