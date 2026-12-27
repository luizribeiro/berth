use std::collections::BTreeMap;

use roost_caps::{CapReport, Need, Rejections};
use roost_privd_proto::{LaunchResource, LaunchResourceKind, SlotName, SocketFile, VolumeFormat};
use roost_spec::ResolvedVmSpec;
use roost_types::ImageFormat;

use crate::LowerInput;

/// Everything about a spec that is the same question for every backend. Call it first in
/// [`crate::Lower::lower`], and add what only the backend knows.
pub fn check<F>(input: &LowerInput<'_, F>, report: &CapReport) -> Rejections {
    let LowerInput { spec, facts } = input;
    let mut rejections = report.offer(facts).refuse(&spec.needs());
    check_consistency(spec, &mut rejections);
    rejections
}

/// Finds what `roost_spec::mint` and the storage service should have filled in.
fn check_consistency(spec: &ResolvedVmSpec, rejections: &mut Rejections) {
    let mut lacks = |path: String, what: &str| {
        rejections.push(path, Need::ConsistentSpec, format!("the VM lacks {what}"));
    };
    let identity = &spec.identity;
    for disk in &spec.disks {
        let slot = &disk.slot;
        if !identity.disk_serials.contains_key(slot) {
            lacks(format!("identity.disk_serials.{slot}"), "a disk serial");
        }
        let expected = match disk.base {
            Some(_) => ImageFormat::Qcow2,
            None => ImageFormat::Raw,
        };
        if disk.format != expected {
            lacks(
                format!("disks.{slot}.format"),
                "a disk that is either raw or an overlay on an image",
            );
        }
    }
    for nic in &spec.nics {
        if !identity.macs.contains_key(&nic.slot) {
            lacks(format!("identity.macs.{}", nic.slot), "a MAC address");
        }
    }
    let slots = spec.disks.iter().map(|disk| &disk.slot);
    for slot in slots.chain(spec.nics.iter().map(|nic| &nic.slot)) {
        if !identity.ports.contains_key(slot) {
            lacks(format!("identity.ports.{slot}"), "a place for a device");
        }
    }
}

/// The descriptors of a VM in the order that fixes their numbers. Disk `n` is called `disk-n`. The
/// image under it is called `base-m`, where `m` is the first disk on the same image.
pub fn resources(spec: &ResolvedVmSpec, sockets: &[SocketFile]) -> Vec<LaunchResource> {
    let mut resources = Vec::new();
    let mut add = |slot: String, kind| {
        resources.push(LaunchResource {
            slot: slot_name(&slot),
            kind,
        });
    };
    add("kvm".into(), LaunchResourceKind::Kvm);
    add("firmware".into(), LaunchResourceKind::FirmwareCode);
    let nvram = LaunchResourceKind::Nvram { volume: spec.nvram };
    add("nvram".into(), nvram);
    let mut images = BTreeMap::new();
    for (index, disk) in spec.disks.iter().enumerate() {
        if let Some((digest, format)) = disk.base {
            images.entry(digest).or_insert_with(|| {
                let image = LaunchResourceKind::Image { digest, format };
                add(format!("base-{index}"), image);
            });
        }
        let format = match disk.base {
            Some((base, _)) => VolumeFormat::Overlay {
                base,
                size: disk.size,
            },
            None => VolumeFormat::Raw,
        };
        let volume = LaunchResourceKind::Volume {
            volume: disk.volume,
            disk: disk.slot.clone(),
            writable: !disk.read_only,
            format,
        };
        add(format!("disk-{index}"), volume);
    }
    if let Some(volume) = spec.seed {
        add("seed".into(), LaunchResourceKind::Seed { volume });
    }
    for &socket in sockets {
        let name = match socket {
            SocketFile::Qmp => "qmp",
            SocketFile::Events => "events",
            SocketFile::Serial => "serial",
            SocketFile::Vhost => "vhost",
            SocketFile::Net => "net",
            SocketFile::VsockBase => "vsock",
        };
        add(name.into(), LaunchResourceKind::Listener { socket });
    }
    resources
}

/// For names that this crate and the backends make up, never for input.
pub fn slot_name(name: &str) -> SlotName {
    name.parse()
        .unwrap_or_else(|_| panic!("{name:?} is not a slot name"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use proptest::prelude::*;
    use roost_caps::{Cap, CapSet, Limits, PlatformFacts};
    use roost_types::{Arch, MiB, SemVer};

    use super::*;
    use crate::props;

    fn facts() -> PlatformFacts {
        PlatformFacts {
            backend: "test".parse().unwrap(),
            vmm_version: SemVer::new(1, 0, 0),
            host: props::host(Arch::X86_64),
            limits: Limits {
                max_vcpus: 64,
                max_memory: MiB(1 << 20),
                max_disks: 16,
                max_nics: 1,
            },
            native: (),
        }
    }

    fn report(caps: CapSet) -> CapReport {
        let mut report = CapReport::new(caps, facts().limits);
        report.cpu_models.insert(props::NAMED_CPU.to_owned());
        report.nested_cpu_models.clone_from(&report.cpu_models);
        report
    }

    fn all_caps() -> CapSet {
        Cap::ALL.iter().copied().collect()
    }

    fn problems(spec: &ResolvedVmSpec, facts: &PlatformFacts, report: &CapReport) -> Vec<String> {
        let rejections = check(&LowerInput { spec, facts }, report);
        rejections.0.into_iter().map(|reason| reason.path).collect()
    }

    proptest! {
        #[test]
        fn a_complete_spec_is_only_refused_for_what_the_host_lacks(
            spec in props::spec(Arch::X86_64),
            missing in proptest::sample::subsequence(Cap::ALL, 0..=Cap::ALL.len()),
        ) {
            let mut caps = all_caps();
            prop_assert_eq!(problems(&spec, &facts(), &report(caps.clone())), [""; 0]);
            caps.retain(|cap| !missing.contains(cap));
            let report = report(caps);
            let refused = !problems(&spec, &facts(), &report).is_empty();
            let usable = report.effective();
            let needed = spec.needs().caps;
            prop_assert_eq!(refused, needed.keys().any(|cap| !usable.contains(cap)));
        }

        #[test]
        fn limits_are_named(mut spec in props::spec(Arch::X86_64)) {
            let facts = facts();
            let mut report = report(all_caps());
            report.limits.max_vcpus = spec.vcpus;
            report.limits.max_memory = spec.memory;
            prop_assert_eq!(problems(&spec, &facts, &report), [""; 0]);
            spec.vcpus += 1;
            spec.memory.0 += 1;
            prop_assert_eq!(problems(&spec, &facts, &report), ["cpu.vcpus", "memory.mib"]);
            spec.arch = Arch::Aarch64;
            prop_assert_eq!(problems(&spec, &facts, &report), ["arch"]);
        }

        #[test]
        fn a_spec_that_lost_its_identity_is_refused(mut spec in props::spec(Arch::X86_64)) {
            spec.identity.macs.clear();
            spec.identity.disk_serials.clear();
            spec.identity.ports.clear();
            let found = problems(&spec, &facts(), &report(all_caps()));
            prop_assert_eq!(found.len(), 2 * (spec.disks.len() + spec.nics.len()));
        }

        #[test]
        fn capabilities_in_conflict_are_refused_together(spec in props::spec(Arch::X86_64)) {
            let mut report = report(all_caps());
            let readopt = Cap::ReadoptAfterControllerCrash;
            report.conflicts = vec![(Cap::BootUefi, readopt), (Cap::Pause, Cap::Reset)];
            prop_assert_eq!(problems(&spec, &facts(), &report), ["firmware.kind"]);
        }

        #[test]
        fn every_resource_has_a_name_and_every_image_comes_once(
            spec in props::spec(Arch::X86_64),
        ) {
            let resources = resources(&spec, &[SocketFile::Qmp, SocketFile::Serial]);
            let slots: BTreeSet<_> = resources.iter().map(|res| &res.slot).collect();
            prop_assert_eq!(slots.len(), resources.len());
            let images: BTreeSet<_> = spec.disks.iter().filter_map(|disk| disk.base).collect();
            let expected = 3
                + spec.disks.len()
                + images.len()
                + usize::from(spec.seed.is_some())
                + 2;
            prop_assert_eq!(resources.len(), expected);
        }
    }
}
