//! Which capabilities a spec asks for. Placement, the node and the backends all start from here.

use std::collections::BTreeMap;

use roost_caps::{Cap, Needs, Offer, Rejection};
use roost_types::{Arch, DeviceSlot, MiB, Name, Reach};

use crate::{
    AgentSpec, CompleteSpec, CpuModel, CpuSpec, DiskSource, DiskSpec, FieldError, FirmwareKind,
    FirmwareSpec, MemorySpec, NicSpec, PlacementPrefer, PlacementRequire, PlacementSpec,
    ResolvedDisk, ResolvedNic, ResolvedVmSpec, RunStrategy, StopSpec, VmSpec,
};

/// Every pattern here names all fields, so that a new one does not compile before somebody has
/// decided what it needs of a backend.
impl CompleteSpec {
    pub fn needs(&self) -> Needs {
        self.needs_for_images(self.portable_arm64())
    }

    pub fn materialize_images<'a>(&self, offers: impl Iterator<Item = &'a Offer> + Clone) -> bool {
        if self.portable_arm64() {
            return true;
        }
        if !self
            .disks
            .values()
            .any(|disk| matches!(disk.source, DiskSource::Image(_)))
        {
            return false;
        }
        let required = self.placement.require.backend.as_ref();
        let mut matching = offers.filter(|offer| required.is_none_or(|id| id == &offer.backend));
        if !matching.clone().any(|offer| {
            offer.has(Cap::DiskOverlay).is_err() && offer.has(Cap::DiskMaterialize).is_ok()
        }) {
            return false;
        }
        let needs = self.needs();
        !matching.any(|offer| offer.refuse(&needs).0.is_empty())
    }

    pub fn needs_on<'a>(&self, offers: impl Iterator<Item = &'a Offer> + Clone) -> Needs {
        self.needs_for_images(self.materialize_images(offers))
    }

    fn needs_for_images(&self, materialize: bool) -> Needs {
        self.disk_needs(Some(if materialize {
            Cap::DiskMaterialize
        } else {
            Cap::DiskOverlay
        }))
    }

    // Only the node knows which volumes are overlays and which have already been copied.
    pub fn needs_with_volumes(&self) -> Needs {
        self.disk_needs(None)
    }

    fn disk_needs(&self, image: Option<Cap>) -> Needs {
        let VmSpec {
            arch,
            // What has a default is asked for below, where it has a value.
            cpu:
                CpuSpec {
                    vcpus: _,
                    model: _,
                    nested: _,
                    // A VM runs as well where nobody can weigh it, and its status says so. Whoever
                    // insists on it requires the capability.
                    weight: _,
                },
            memory: MemorySpec { mib: _ },
            firmware:
                FirmwareSpec {
                    kind,
                    // No release has it yet, so `validate` refuses it.
                    secure_boot: _,
                },
            disks,
            nics: _,
            cloud_init,
            agent: AgentSpec { install: _ },
            run_strategy: _,
            // Without a power button, whoever stops the VM is asked to force it.
            stop: StopSpec {
                graceful_timeout_seconds: _,
            },
            // Up to the host's service manager.
            autostart: _,
            // What roostd does when the time of the VM is up.
            ttl_seconds: _,
            on_expire: _,
            // Only roost itself deletes a VM.
            protected: _,
            placement:
                PlacementSpec {
                    profile: _,
                    target: _,
                    require:
                        PlacementRequire {
                            // These say which node, and not what it has to be able to do.
                            backend,
                            arch: _,
                            node_labels: _,
                            not_on: _,
                            capabilities,
                        },
                    // Only orders the nodes that can run the VM.
                    prefer:
                        PlacementPrefer {
                            backend: prefer_backend,
                            near: _,
                            strategy: _,
                        },
                },
            delegate,
        } = &**self;
        let mut needs = hardware(&Hardware {
            arch: *arch,
            vcpus: self.vcpus(),
            memory: self.memory(),
            cpu_model: self.cpu_model(),
            nested: self.nested(),
            firmware: *kind,
        });
        if cloud_init.is_some() {
            needs.ask(Cap::CloudInit, "cloudInit");
        }
        needs.backend.clone_from(backend);
        needs.prefer_backend.clone_from(prefer_backend);
        for (name, disk) in disks {
            let DiskSpec {
                source,
                // Made by roost, whatever the backend is.
                size: _,
                storage: _,
                // Every VMM can attach a disk so. Conformance writes to one from a guest.
                read_only: _,
                boot_order,
            } = disk;
            let backing = match source {
                DiskSource::Image(_) => image,
                DiskSource::Volume(_) | DiskSource::Blank => None,
            };
            add_disk(&mut needs, name.as_str(), boot_order.is_some(), backing);
        }
        if *kind == FirmwareKind::Uefi {
            if starts_from_image(disks) {
                needs.wish(Cap::PersistentNvram, "firmware.kind");
            } else {
                needs.ask(Cap::PersistentNvram, "firmware.kind");
            }
        }
        for (name, nic) in self.nics() {
            let NicSpec {
                // A choice among roost's own networks.
                network: _,
                // Chosen or not, the guest sees one that stays the same.
                mac: _,
                // Has a default, and is asked for with it.
                reach: _,
                forwards,
            } = nic;
            add_nic(&mut needs, name.as_str(), nic.reach(), !forwards.is_empty());
        }
        match self.run_strategy() {
            // Without `GuestPanicEvent` a VM that crashed stays off, and its status says so. Without
            // this one, a VM would start again that its user shut down.
            RunStrategy::RerunOnFailure => needs.ask(Cap::GuestShutdownEvent, "runStrategy"),
            RunStrategy::Always | RunStrategy::Manual | RunStrategy::Halted => {}
        }
        if delegate.is_some() {
            needs.ask(Cap::VsockChannel, "delegate");
        }
        if self.installs_agent() {
            // Without it nobody hears the agent, and the VM works as one that has none.
            needs.wish(Cap::VsockChannel, "agent.install");
        }
        if self.portable_arm64() {
            // A guest that observes one of these identities can bind its installation to it.
            for cap in [Cap::SmbiosIdentity, Cap::VmGenId] {
                needs.wishes.remove(&cap);
            }
            needs.ask(Cap::PersistentNvram, "firmware.kind");
            needs.ask(Cap::SerialConsole, "placement.profile");
            if self.installs_agent() {
                needs.ask(Cap::VsockChannel, "agent.install");
                needs.ask(Cap::CloudInit, "agent.install");
            }
        }
        for key in capabilities {
            needs.ask_key(key, "placement.require.capabilities");
        }
        needs
    }
}

impl ResolvedVmSpec {
    /// The same as [`CompleteSpec::needs`] for everything that a guest sees, and what the VM has
    /// already. How the VM is run is not part of a resolved spec.
    pub fn needs(&self) -> Needs {
        let Self {
            vm: _,
            name: _,
            generation: _,
            arch,
            vcpus,
            cpu_model,
            nested,
            memory,
            firmware,
            nvram: _,
            // Comes on top of every limit.
            seed,
            disks,
            nics,
            has,
            identity: _,
        } = self;
        let mut needs = hardware(&Hardware {
            arch: Some(*arch),
            vcpus: *vcpus,
            memory: *memory,
            cpu_model,
            nested: *nested,
            firmware: *firmware,
        });
        if seed.is_some() {
            needs.ask(Cap::CloudInit, "cloudInit");
        }
        // Whether it is more than that follows from where the disks come from, which nobody sees here
        // any more. `has` knows it.
        if *firmware == FirmwareKind::Uefi {
            needs.wish(Cap::PersistentNvram, "firmware.kind");
        }
        for disk in disks {
            let ResolvedDisk {
                slot,
                volume: _,
                // Follows from `base`.
                format: _,
                base,
                size: _,
                read_only: _,
                boot_order,
            } = disk;
            add_disk(
                &mut needs,
                name_of(slot),
                boot_order.is_some(),
                base.is_some().then_some(Cap::DiskOverlay),
            );
        }
        for nic in nics {
            let ResolvedNic {
                slot,
                reach,
                forwards,
            } = nic;
            add_nic(&mut needs, name_of(slot), *reach, !forwards.is_empty());
        }
        needs.keep(has);
        needs
    }
}

impl From<Rejection> for FieldError {
    fn from(rejection: Rejection) -> Self {
        Self::unsupported(rejection.path, rejection.hint)
    }
}

struct Hardware<'a> {
    arch: Option<Arch>,
    vcpus: u16,
    memory: MiB,
    cpu_model: &'a CpuModel,
    nested: bool,
    firmware: FirmwareKind,
}

fn hardware(hardware: &Hardware<'_>) -> Needs {
    let mut needs = Needs {
        arch: hardware.arch,
        vcpus: hardware.vcpus,
        memory: hardware.memory,
        ..Needs::default()
    };
    match hardware.firmware {
        FirmwareKind::Uefi => needs.ask(Cap::BootUefi, "firmware.kind"),
        FirmwareKind::Linux => needs.ask(Cap::DirectKernel, "firmware.kind"),
    }
    // A guest that never had one does well without: its system makes up a machine ID, and binds nothing
    // to what is not there. It must only never lose it.
    needs.wish(Cap::SmbiosIdentity, "");
    // Says something only to a guest that remembers another one. So a copy of a VM needs what the
    // original had, and a guest that goes on from saved memory would need it in any case: it does not
    // boot, and nothing else tells it to draw new random numbers.
    needs.wish(Cap::VmGenId, "");
    // A VM goes on when roostd restarts.
    needs.ask(Cap::ReadoptAfterControllerCrash, "");
    match hardware.cpu_model {
        CpuModel::Host => {}
        model @ (CpuModel::Common(_) | CpuModel::Named(_)) => {
            needs.ask(Cap::CpuModels, "cpu.model");
            needs.cpu_model = Some(model.to_string());
        }
    }
    // Nobody gets nesting without a word, so whoever cannot keep it away has to say so.
    let nesting = if hardware.nested {
        Cap::Nested
    } else {
        Cap::NestedOff
    };
    needs.ask(nesting, "cpu.nested");
    needs
}

/// A system from an image finds the UEFI variables empty when it boots first, so it can at every other
/// boot too: firmware then looks for the loader where removable media have it. What somebody installed
/// may be known only to a variable, and it can be on any volume. On a blank disk next to an image is
/// most likely data, unless the VM is to boot from it. An image that nobody can write to is the
/// installer.
fn starts_from_image(disks: &BTreeMap<Name, DiskSpec>) -> bool {
    let has_order = disks.values().any(|disk| disk.boot_order.is_some());
    let boots = |disk: &&DiskSpec| !disk.read_only && disk.boot_order.is_some() == has_order;
    let mut from_image = false;
    for disk in disks.values().filter(boots) {
        match disk.source {
            DiskSource::Image(_) => from_image = true,
            DiskSource::Blank if !has_order => {}
            DiskSource::Blank | DiskSource::Volume(_) => return false,
        }
    }
    from_image
}

fn add_disk(needs: &mut Needs, name: &str, ordered: bool, backing: Option<Cap>) {
    needs.disks = needs.disks.saturating_add(1);
    needs.ask(Cap::DiskSerial, format!("disks.{name}"));
    if let Some(cap) = backing {
        needs.ask(cap, format!("disks.{name}.source"));
    }
    if ordered {
        needs.ask(Cap::BootOrder, format!("disks.{name}.bootOrder"));
    }
}

fn add_nic(needs: &mut Needs, name: &str, reach: Reach, forwarded: bool) {
    if forwarded {
        needs.ask(Cap::PortForward, format!("nics.{name}.forwards"));
    }
    needs.nics = needs.nics.saturating_add(1);
    needs.ask(Cap::StableMac, format!("nics.{name}"));
    let limit = match reach {
        Reach::Internet => Some(Cap::ReachInternet),
        Reach::Lan => Some(Cap::ReachLan),
        // There is nothing to keep from the guest that a host could fail to keep.
        Reach::All => None,
    };
    if let Some(limit) = limit {
        needs.ask(limit, format!("nics.{name}.reach"));
    }
}

/// The name in the spec of the disk or network interface in a slot.
fn name_of(slot: &DeviceSlot) -> &str {
    let slot = slot.as_str();
    slot.split_once('-').map_or(slot, |(_, name)| name)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::{Value, json};

    use super::*;

    fn needs(spec: Value) -> Needs {
        CompleteSpec::built_in(serde_json::from_value(spec).unwrap()).needs()
    }

    #[test]
    fn direct_linux_boot_needs_neither_firmware_nor_variable_storage() {
        let spec = json!({ "firmware": { "kind": "linux" } });
        let direct = needs(spec.clone());
        assert_eq!(direct.caps[&Cap::DirectKernel], "firmware.kind");
        for cap in [Cap::BootUefi, Cap::PersistentNvram] {
            assert!(!direct.caps.contains_key(&cap));
            assert!(!direct.wishes.contains_key(&cap));
        }
        let mut spec: VmSpec = serde_json::from_value(spec).unwrap();
        spec.cloud_init = Some(Default::default());
        spec.nics = serde_json::from_value(json!({
            "lan": { "forwards": { "ssh": { "guestPort": 22 } } }
        }))
        .unwrap();
        crate::validate(&spec).unwrap();
        let extra = CompleteSpec::built_in(spec).needs();
        assert_eq!(extra.caps[&Cap::CloudInit], "cloudInit");
        assert_eq!(extra.caps[&Cap::PortForward], "nics.lan.forwards");
    }

    #[test]
    fn portable_arm_linux_is_offline_by_default_and_asks_for_no_backend_specific_identity() {
        let portable = json!({"placement":{"profile":"arm64-linux-v1"}});
        let complete = CompleteSpec::built_in(serde_json::from_value(portable.clone()).unwrap());
        assert!(complete.portable_arm64());
        assert!(complete.nics().is_empty());
        assert!(!complete.installs_agent());
        let agent =
            needs(json!({"placement":{"profile":"arm64-linux-v1"}, "agent":{"install":"on"}}));
        assert_eq!(agent.caps[&Cap::VsockChannel], "agent.install");
        assert_eq!(agent.caps[&Cap::CloudInit], "agent.install");
        assert_eq!(complete.run_strategy(), RunStrategy::Manual);
        let required = complete.needs();
        assert_eq!(required.arch, Some(Arch::Aarch64));
        for cap in [
            Cap::SerialConsole,
            Cap::PersistentNvram,
            Cap::BootUefi,
            Cap::NestedOff,
        ] {
            assert!(required.caps.contains_key(&cap));
        }
        for cap in [Cap::SmbiosIdentity, Cap::VmGenId, Cap::VsockChannel] {
            assert!(!required.wishes.contains_key(&cap));
        }
        for (patch, path) in [
            (json!({"arch":"x86_64"}), "arch"),
            (json!({"cpu":{"nested":true}}), "cpu.nested"),
            (json!({"firmware":{"kind":"linux"}}), "firmware.kind"),
            (
                json!({"placement":{"require":{"capabilities":["identity.vmgenid"]}}}),
                "placement.require.capabilities",
            ),
        ] {
            let mut spec = portable.clone();
            crate::merge(&mut spec, patch);
            let errors = crate::validate(&serde_json::from_value(spec).unwrap()).unwrap_err();
            assert!(errors.iter().any(|e| e.path == path));
        }
    }

    #[test]
    fn a_backend_is_required_or_preferred() {
        let spec = json!({"placement":{"require":{"backend":"qemu"}}});
        let strict = needs(spec);
        assert_eq!(strict.backend.unwrap().as_str(), "qemu");
        assert_eq!(strict.prefer_backend, None);
        let spec = json!({"placement":{"prefer":{"backend":"vz"}}});
        let soft = needs(spec);
        assert_eq!(soft.backend, None);
        assert_eq!(soft.prefer_backend.unwrap().as_str(), "vz");
        let both = json!({"placement":{"require":{"backend":"qemu"}, "prefer":{"backend":"vz"}}});
        let vm: VmSpec = serde_json::from_value(both).unwrap();
        assert!(
            crate::validate(&vm)
                .unwrap_err()
                .iter()
                .any(|e| e.path == "placement.prefer.backend")
        );
        let old = serde_json::to_value(PlacementSpec::default()).unwrap();
        assert!(old["require"].get("backend").is_none() && old["prefer"].get("backend").is_none());
    }

    #[test]
    fn each_field_asks_for_its_own_capability() {
        let bare = json!({ "nics": {}, "runStrategy": "always" });
        let plain = needs(bare.clone());
        let base: BTreeSet<_> = plain.caps.keys().copied().collect();
        assert_eq!((plain.arch, plain.cpu_model), (None, None));
        for (spec, cap, field) in [
            (
                json!({ "disks": { "root": { "source": "blank" } } }),
                Cap::DiskSerial,
                "disks.root",
            ),
            (
                json!({ "nics": { "lan": { "reach": "all" } } }),
                Cap::StableMac,
                "nics.lan",
            ),
            (
                json!({ "cpu": { "model": "EPYC-v4" } }),
                Cap::CpuModels,
                "cpu.model",
            ),
            (
                json!({ "cpu": { "nested": true } }),
                Cap::Nested,
                "cpu.nested",
            ),
            (
                json!({ "runStrategy": "rerunOnFailure" }),
                Cap::GuestShutdownEvent,
                "runStrategy",
            ),
            (
                json!({ "delegate": { "privileges": ["vm.create"] } }),
                Cap::VsockChannel,
                "delegate",
            ),
            (
                json!({ "placement": { "require": { "capabilities": ["identity.vmgenid"] } } }),
                Cap::VmGenId,
                "placement.require.capabilities",
            ),
        ] {
            let mut one = bare.clone();
            crate::merge(&mut one, spec);
            let needs = needs(one);
            let more: Vec<_> = needs
                .caps
                .iter()
                .filter(|(cap, _)| !base.contains(cap))
                .map(|(cap, field)| (*cap, field.as_str()))
                .collect();
            assert_eq!(more, [(cap, field)]);
        }
    }

    /// A host that cannot keep it from getting further must not run it.
    #[test]
    fn an_interface_asks_for_the_limit_of_its_reach() {
        let limits = [Cap::ReachInternet, Cap::ReachLan];
        for (reach, limit) in [
            (json!(null), Some(Cap::ReachLan)),
            (json!("internet"), Some(Cap::ReachInternet)),
            (json!("lan"), Some(Cap::ReachLan)),
            (json!("all"), None),
        ] {
            let needs = needs(json!({ "nics": { "web": { "reach": reach } } }));
            let mut asked = needs.caps.iter().filter(|(cap, _)| limits.contains(cap));
            let expected = limit.map(|limit| (limit, "nics.web.reach"));
            let first = asked.next().map(|(cap, field)| (*cap, field.as_str()));
            assert_eq!((first, asked.next()), (expected, None));
        }
    }

    #[test]
    fn a_vm_asks_for_nesting_or_for_the_promise_that_there_is_none() {
        for (spec, asked, other) in [
            (json!({}), Cap::NestedOff, Cap::Nested),
            (
                json!({ "cpu": { "nested": false } }),
                Cap::NestedOff,
                Cap::Nested,
            ),
            (
                json!({ "cpu": { "nested": true } }),
                Cap::Nested,
                Cap::NestedOff,
            ),
        ] {
            let needs = needs(spec);
            assert_eq!(needs.caps[&asked], "cpu.nested");
            assert!(!needs.caps.contains_key(&other) && !needs.wishes.contains_key(&other));
        }
    }

    #[test]
    fn only_a_vm_that_is_to_get_the_agent_wishes_for_a_way_to_it() {
        for (install, is_wished) in [("on", true), ("off", false)] {
            let needs = needs(json!({ "agent": { "install": install } }));
            assert_eq!(needs.wishes.contains_key(&Cap::VsockChannel), is_wished);
            assert!(!needs.caps.contains_key(&Cap::VsockChannel));
        }
    }

    #[test]
    fn the_first_disk_that_asks_is_named() {
        let blank = json!({ "source": "blank" });
        let first = json!({ "source": "blank", "bootOrder": 1 });
        let needs = needs(json!({ "disks": { "a": blank, "b": first, "c": first } }));
        assert_eq!(needs.disks, 3);
        assert_eq!(needs.caps[&Cap::DiskSerial], "disks.a");
        assert_eq!(needs.caps[&Cap::BootOrder], "disks.b.bootOrder");
        assert!(!needs.caps.contains_key(&Cap::DiskOverlay));
    }

    #[test]
    fn a_disk_from_an_image_asks_for_an_overlay() {
        let image = json!({ "source": { "image": "debian13" } });
        let needs = needs(json!({ "disks": { "root": image } }));
        assert_eq!(needs.caps[&Cap::DiskOverlay], "disks.root.source");
    }

    #[test]
    fn a_portable_image_needs_a_node_that_can_give_it_an_independent_disk() {
        let image = json!({ "source": { "image": "debian13" } });
        let needs = needs(json!({
            "disks": { "root": image },
            "placement": {"profile": "arm64-linux-v1"}
        }));
        assert_eq!(needs.caps[&Cap::DiskMaterialize], "disks.root.source");
        assert!(!needs.caps.contains_key(&Cap::DiskOverlay));
    }

    #[test]
    fn only_a_system_that_somebody_installs_needs_uefi_variables_that_stay() {
        let blank = json!({ "source": "blank" });
        let image = json!({ "source": { "image": "debian13" } });
        let installer = json!({ "source": { "image": "installer" }, "readOnly": true });
        let volume = json!({ "source": { "volume": "old" } });
        let order = |mut disk: Value, order: u8| {
            disk["bootOrder"] = order.into();
            disk
        };
        for (disks, is_needed) in [
            (json!({}), true),
            (json!({ "root": blank }), true),
            (json!({ "root": blank, "cd": installer }), true),
            (json!({ "root": volume }), true),
            (json!({ "root": volume, "tools": image }), true),
            (
                json!({ "root": order(blank.clone(), 2), "cd": order(image.clone(), 1) }),
                true,
            ),
            (json!({ "root": image }), false),
            (json!({ "root": image, "data": blank }), false),
            (
                json!({ "root": order(image.clone(), 1), "data": volume }),
                false,
            ),
        ] {
            let needs = needs(json!({ "disks": disks }));
            let (needed, wished) = (&needs.caps, &needs.wishes);
            assert_eq!(needed.contains_key(&Cap::PersistentNvram), is_needed);
            assert_eq!(wished.contains_key(&Cap::PersistentNvram), !is_needed);
        }
    }
}
