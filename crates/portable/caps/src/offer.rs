use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
};

use berth_types::Arch;
use serde::{Deserialize, Serialize};

use crate::{
    BackendId, Cap, CapSet, Limits, Need, Needs, Rejections, catalogue::known_pairs, known,
};

/// What a backend can do on one host, as every node of the fleet may know it. Nodes of other releases
/// read this, so a field that comes later needs a default, and none ever changes its meaning.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Offer {
    pub backend: BackendId,
    /// The guest architecture accepted by this backend.
    pub arch: Arch,
    /// Absent on older nodes and on backends that expose no separate accelerator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accelerator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vmm_version: Option<String>,
    #[serde(deserialize_with = "known")]
    pub caps: CapSet,
    /// Why the host lacks what the backend has elsewhere, by the key of the capability.
    pub lacking: BTreeMap<String, String>,
    /// Pairs that one VM cannot use together.
    #[serde(deserialize_with = "known_pairs")]
    pub conflicts: Vec<(Cap, Cap)>,
    pub limits: Limits,
    pub cpu_models: BTreeSet<String>,
    /// Those of them that a guest with VMs of its own can have.
    #[serde(default)]
    pub nested_cpu_models: BTreeSet<String>,
    /// Why no VM can run here at all.
    pub blocked: Vec<String>,
}

/// A failed plan should explain why the requested backend refused the VM even
/// when another backend would have fewer objections. Equal offers keep node order.
pub fn best_offer<'a>(
    offers: impl IntoIterator<Item = &'a Offer>,
    needs: &Needs,
) -> Option<(&'a Offer, Rejections)> {
    offers
        .into_iter()
        .map(|offer| (offer, offer.refuse(needs)))
        .min_by_key(|(offer, refused)| {
            let wrong = needs
                .backend
                .as_ref()
                .is_some_and(|id| id != &offer.backend);
            let preferred = needs.prefer_backend.as_ref() == Some(&offer.backend);
            (
                wrong,
                refused.are_of_the_host(),
                refused.0.len(),
                !preferred,
                Reverse(offer.grant(needs).len()),
            )
        })
}

impl Offer {
    /// Everything that a VM needs and that is not there. Placement, the node and every backend ask
    /// this one question, so they cannot answer it differently.
    pub fn refuse(&self, needs: &Needs) -> Rejections {
        self.compare(needs).first_the_host()
    }

    /// What a change of a VM asks for on top of what the VM needed before, and that is not there. So
    /// the owner of a VM that this host cannot run any more can change everything else.
    pub fn refuse_more(&self, before: &Needs, after: &Needs) -> Rejections {
        self.compare(after).beyond(&self.compare(before))
    }

    fn compare(&self, needs: &Needs) -> Rejections {
        let Needs {
            arch,
            backend,
            prefer_backend: _,
            caps,
            // Nobody is refused for a wish.
            wishes: _,
            kept,
            unknown,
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
        if let Some(requested) = backend.as_ref().filter(|id| *id != &self.backend) {
            rejections.push(
                "placement.require.backend",
                Need::Backend(requested.clone()),
                format!(
                    "this offer runs {} but the VM requires {requested}",
                    self.backend
                ),
            );
            return rejections;
        }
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
            let has = if kept.contains(&cap) {
                self.has_still(cap)
            } else {
                self.has(cap)
            };
            if let Err(why) = has {
                rejections.push(path, Need::Cap(cap), why);
            }
        }
        for (key, path) in unknown {
            let hint = if path.is_empty() {
                format!("the VM has {key}, which only a newer release of berth knows")
            } else {
                format!("this release of berth knows no capability {key}")
            };
            rejections.push(path, Need::UnknownCap(key.clone()), hint);
        }
        for (first, second) in &self.conflicts {
            if let (Some(path), true) = (caps.get(first), caps.contains_key(second)) {
                let hint = self.not_together(*first, *second);
                rejections.push(path, Need::Combination([*first, *second].into()), hint);
            }
        }
        if let Some(model) = cpu_model
            && (self.caps.contains(&Cap::CpuModels) || !self.blocked.is_empty())
            && let Some(hint) = self.lacks_cpu(model, caps.contains_key(&Cap::Nested))
        {
            rejections.push("cpu.model", Need::CpuModel(model.clone()), hint);
        }
        rejections
    }

    fn lacks_cpu(&self, model: &str, nested: bool) -> Option<String> {
        if !self.cpu_models.contains(model) {
            return Some(format!(
                "this host cannot provide every feature of a {model} CPU; name another model, or \
                 leave out cpu.model"
            ));
        }
        (nested && !self.nested_cpu_models.contains(model)).then(|| {
            format!(
                "this host cannot promise all that the CPU {model} has for VMs in the guest; leave out \
                 cpu.model or cpu.nested"
            )
        })
    }

    /// What a VM with these needs gets here: all of them, and each wish that goes with the rest.
    pub fn grant(&self, needs: &Needs) -> CapSet {
        let mut granted: CapSet = needs.caps.keys().copied().collect();
        for &cap in needs.wishes.keys() {
            if self.lacks_for(cap, &granted).is_none() {
                granted.insert(cap);
            }
        }
        granted
    }

    /// Why this host cannot give something to a VM that has the rest already.
    pub fn lacks_for(&self, cap: Cap, granted: &CapSet) -> Option<String> {
        if let Err(why) = self.has(cap) {
            return Some(why);
        }
        self.conflicts.iter().find_map(|&(first, second)| {
            let clashes = (first == cap && granted.contains(&second))
                || (second == cap && granted.contains(&first));
            clashes.then(|| self.not_together(first, second))
        })
    }

    fn not_together(&self, first: Cap, second: Cap) -> String {
        let backend = &self.backend;
        format!("the backend {backend} cannot have {first} and {second} in one VM")
    }

    /// Whether a VM on this host can use something, and if not, why.
    pub fn has(&self, cap: Cap) -> Result<(), String> {
        self.check(cap, None)
    }

    /// The same for a VM that has it already. What others can do without it is no way out for this one.
    fn has_still(&self, cap: Cap) -> Result<(), String> {
        let instead = "the VM has had it so far, and its guest may rely on that; run it where this is \
                       there, or make a new VM from its disks";
        self.check(cap, Some(instead))
    }

    fn check(&self, cap: Cap, instead: Option<&str>) -> Result<(), String> {
        if let Some(why) = self.blocked.first() {
            return Err(no_vm(why));
        }
        if self.caps.contains(&cap) {
            return Ok(());
        }
        let why = self.lacking.get(cap.key()).map(String::as_str);
        Err(match instead {
            Some(hint) => cap.lack_or(&format!("the backend {}", self.backend), why, Some(hint)),
            None => cap.lack_on(&self.backend, &self.caps, why),
        })
    }
}

fn no_vm(why: &str) -> String {
    format!("this backend cannot run VMs: {why}")
}

#[cfg(test)]
mod tests {
    use berth_types::{MiB, SemVer};

    use super::*;
    use crate::{CapReport, CpuFacts, Granted, HostFacts, PlatformFacts, Unavailability};

    fn facts() -> PlatformFacts {
        PlatformFacts {
            backend: "test".parse().unwrap(),
            vmm_version: SemVer::new(1, 0, 0),
            host: HostFacts {
                arch: Arch::X86_64,
                kernel: "6.18.0".into(),
                kvm: true,
                virtual_machine: Some(false),
                nesting: true,
                weighs_cpus: true,
                cpu: CpuFacts {
                    vendor: "AuthenticAMD".into(),
                    name: "Test".into(),
                    features: BTreeSet::new(),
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

    #[test]
    fn a_preference_never_overrides_a_requirement() {
        let mut first = report().offer(&facts());
        first.backend = "first".parse().unwrap();
        let second = report().offer(&facts());
        let mut needs = needs();
        assert_eq!(best_offer([&first, &second], &needs).unwrap().0, &first);
        needs.prefer_backend = Some(second.backend.clone());
        assert_eq!(best_offer([&first, &second], &needs).unwrap().0, &second);
        first.caps.remove(&Cap::BootUefi);
        first.caps.remove(&Cap::CpuModels);
        needs.prefer_backend = Some(first.backend.clone());
        assert_eq!(best_offer([&first, &second], &needs).unwrap().0, &second);
        needs.backend = Some(first.backend.clone());
        let (selected, errors) = best_offer([&second, &first], &needs).unwrap();
        assert_eq!(selected, &first);
        assert_eq!(errors.0.len(), 2);
        let errors = second.refuse(&needs);
        assert_eq!(errors.0[0].path, "placement.require.backend");
        assert!(errors.0[0].hint.contains("first"));
    }

    fn refusals(report: &CapReport, needs: &Needs) -> Vec<(String, String)> {
        let rejections = report.offer(&facts()).refuse(needs).0.into_iter();
        rejections.map(|why| (why.path, why.hint)).collect()
    }

    #[test]
    fn each_need_is_refused_by_the_field_that_asks_for_it() {
        assert_eq!(refusals(&report(), &needs()), []);
        type Bend = fn(&mut CapReport, &mut Needs);
        let table: [(Bend, &str, &str); 10] = [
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
                |_, n| n.ask(Cap::Nested, "cpu.nested"),
                "cpu.model",
                "all that the CPU EPYC-v4 has for VMs in the guest",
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
    fn a_wish_is_granted_or_missed_and_never_refused() {
        let mut needs = needs();
        needs.wish(Cap::VmGenId, "");
        needs.wish(Cap::BootUefi, "never.named");
        assert_eq!(needs.wishes.len(), 1);
        let all: CapSet = [Cap::BootUefi, Cap::CpuModels, Cap::VmGenId].into();
        let granted = |report: &CapReport| report.offer(&facts()).grant(&needs);
        assert_eq!(granted(&report()), all);

        let mut lacking = report();
        lacking.caps.remove(&Cap::VmGenId);
        let mut conflicting = report();
        let conflict = (Cap::VmGenId, Cap::BootUefi);
        conflicting.conflicts.push(conflict);
        for (report, reason) in [
            (lacking, "cannot tell a guest that it is a copy"),
            (conflicting, "identity.vmgenid and boot.uefi in one VM"),
        ] {
            assert_eq!(refusals(&report, &needs), []);
            let granted = granted(&report);
            assert_eq!(granted, [Cap::BootUefi, Cap::CpuModels].into());
            let why = report.offer(&facts()).lacks_for(Cap::VmGenId, &granted);
            assert!(why.as_ref().unwrap().contains(reason), "{why:?}");
        }
    }

    #[test]
    fn a_wish_that_was_granted_is_a_need() {
        let mut needs = needs();
        needs.wish(Cap::VmGenId, "");
        needs.wish(Cap::SmbiosIdentity, "");
        needs.keep(&[Cap::VmGenId, Cap::Pause].into());
        assert_eq!(
            needs.wishes.keys().collect::<Vec<_>>(),
            [&Cap::SmbiosIdentity]
        );
        let mut report = report();
        report.caps.remove(&Cap::VmGenId);
        report.caps.remove(&Cap::SmbiosIdentity);
        let refused = refusals(&report, &needs);
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(refused[0].1.contains("the VM has had it so far"));

        needs.ask(Cap::SmbiosIdentity, "a.field");
        assert!(needs.wishes.is_empty());
        assert_eq!(refusals(&report, &needs)[0].0, "a.field");
    }

    /// The way out that others have would cost this VM what it has.
    #[test]
    fn what_a_vm_loses_is_not_refused_like_what_a_new_one_asks_for() {
        let mut report = report();
        report.caps.remove(&Cap::PersistentNvram);
        let mut new = needs();
        new.ask(Cap::PersistentNvram, "firmware.kind");
        let mut old = needs();
        old.wish(Cap::PersistentNvram, "firmware.kind");
        old.keep(&[Cap::PersistentNvram].into());
        let instead = "a VM that boots only from a writable disk";
        let new = &refusals(&report, &new)[0];
        assert!(new.0 == "firmware.kind" && new.1.contains(instead));
        let old = &refusals(&report, &old)[0];
        assert!(old.0.is_empty() && !old.1.contains(instead), "{old:?}");
        assert!(old.1.contains("make a new VM from its disks"), "{old:?}");
    }

    #[test]
    fn what_only_a_newer_release_knows_is_on_no_offer() {
        let mut needs = needs();
        needs.ask_key(&"cpu.later".parse().unwrap(), "a.field");
        needs.keep_all(&Granted {
            caps: CapSet::new(),
            unknown: ["cpu.later".to_owned(), "tpm".to_owned()].into(),
        });
        let [asked, had] = &refusals(&report(), &needs)[..] else {
            panic!("not refused");
        };
        assert_eq!(asked.0, "a.field");
        assert!(asked.1.contains("knows no capability cpu.later"));
        assert!(had.0.is_empty() && had.1.contains("the VM has tpm"));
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
        let reason = "this backend cannot run VMs: /dev/kvm is missing or not accessible";
        assert_eq!(
            refusals(&report, &needs()),
            [(String::new(), reason.to_owned())]
        );
        let offer = report.offer(&facts());
        assert_eq!(offer.refuse(&needs()).to_string(), reason);
        assert_eq!(offer.has(Cap::Reset), Err(reason.to_owned()));
        let mut cached = offer;
        cached.caps.insert(Cap::Nested);
        assert_eq!(cached.has(Cap::Nested), Err(reason.to_owned()));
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
                "limits": {"maxVcpus": 8, "maxMemory": 4096, "maxDisks": 2, "maxNics": 1},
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
