use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddrV4,
};

use berth_caps::{Cap, CapSet};
use berth_types::{
    Arch, DeviceSlot, Generation, GiB, ImageFormat, Mac, MiB, Name, Protocol, Sha256, VmId,
    VolumeId,
};
use data_encoding::BASE32_NOPAD;
use rand_core::CryptoRng;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{CompleteSpec, CpuModel, FirmwareKind};

/// A spec with every choice made: the only input of lowering besides platform facts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedVmSpec {
    pub vm: VmId,
    pub name: Name,
    pub generation: Generation,
    pub arch: Arch,
    pub vcpus: u16,
    pub cpu_model: CpuModel,
    /// Whether the guest may run VMs of its own.
    pub nested: bool,
    pub memory: MiB,
    pub firmware: FirmwareKind,
    pub nvram: VolumeId,
    pub seed: Option<VolumeId>,
    pub disks: Vec<ResolvedDisk>,
    pub nics: Vec<ResolvedNic>,
    /// What the VM has of its backend. Its hardware never changes by itself, so the guest sees neither
    /// less nor more than this, whatever the backend has learnt since.
    pub has: CapSet,
    pub identity: GuestIdentity,
}

impl ResolvedVmSpec {
    /// Absent for a VM that has none.
    pub fn smbios_uuid(&self) -> Option<Uuid> {
        let has_one = self.has.contains(&Cap::SmbiosIdentity);
        has_one.then_some(self.identity.smbios_uuid)
    }

    /// Absent for a VM that has none.
    pub fn vmgenid(&self) -> Option<Uuid> {
        let has_one = self.has.contains(&Cap::VmGenId);
        has_one.then_some(self.identity.vmgenid)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedDisk {
    pub slot: DeviceSlot,
    pub volume: VolumeId,
    /// Declared by whoever created the volume and never probed from its content.
    pub format: ImageFormat,
    /// The image under a copy-on-write overlay.
    pub base: Option<(Sha256, ImageFormat)>,
    /// What the guest sees.
    pub size: GiB,
    pub read_only: bool,
    pub boot_order: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedNic {
    pub slot: DeviceSlot,
    pub forwards: Vec<ResolvedForward>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedForward {
    pub protocol: Protocol,
    pub host: SocketAddrV4,
    pub guest_port: u16,
}

/// What makes this guest itself. Minted once, kept for life, and never shared with a clone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestIdentity {
    /// For the guest only if [`ResolvedVmSpec::smbios_uuid`] says so, like the next one.
    pub smbios_uuid: Uuid,
    pub vmgenid: Uuid,
    pub macs: BTreeMap<DeviceSlot, Mac>,
    pub disk_serials: BTreeMap<DeviceSlot, String>,
    /// The root port each disk and network interface sits behind, so adding one never moves another.
    /// Counted from 0; a backend adds the ports of its own devices.
    pub ports: BTreeMap<DeviceSlot, u8>,
}

/// Fills only what `existing` lacks, and forgets devices that are not in the spec. A clone passes
/// `None` and shares nothing with its source.
pub fn mint(
    existing: Option<&GuestIdentity>,
    spec: &CompleteSpec,
    rng: &mut impl CryptoRng,
) -> GuestIdentity {
    let disks: Vec<_> = spec.disks.keys().map(DeviceSlot::disk).collect();
    let nics: Vec<_> = spec.nics().keys().map(DeviceSlot::nic).collect();
    let (root, others): (Vec<_>, Vec<_>) = disks.iter().cloned().partition(DeviceSlot::is_root);

    let macs = spec
        .nics()
        .values()
        .zip(&nics)
        .map(|(nic, slot)| {
            let mac = nic
                .mac
                .or_else(|| existing?.macs.get(slot).copied())
                .unwrap_or_else(|| Mac::local_from(random(rng)));
            (slot.clone(), mac)
        })
        .collect();
    let disk_serials = disks
        .iter()
        .map(|slot| {
            let serial = existing
                .and_then(|identity| identity.disk_serials.get(slot).cloned())
                .unwrap_or_else(|| BASE32_NOPAD.encode(&random::<10>(rng)));
            (slot.clone(), serial)
        })
        .collect();
    GuestIdentity {
        smbios_uuid: existing.map_or_else(|| random_uuid(rng), |identity| identity.smbios_uuid),
        vmgenid: existing.map_or_else(|| random_uuid(rng), |identity| identity.vmgenid),
        macs,
        disk_serials,
        ports: assign_ports(existing, root.into_iter().chain(others).chain(nics)),
    }
}

/// Known devices stay where they are, and new ones take the lowest free ports.
fn assign_ports(
    existing: Option<&GuestIdentity>,
    slots: impl Iterator<Item = DeviceSlot>,
) -> BTreeMap<DeviceSlot, u8> {
    let known = existing.map(|identity| &identity.ports);
    let (kept, new): (Vec<_>, Vec<_>) =
        slots.partition(|slot| known.is_some_and(|ports| ports.contains_key(slot)));
    let mut ports: BTreeMap<_, _> = kept
        .into_iter()
        .filter_map(|slot| known?.get(&slot).map(|&port| (slot, port)))
        .collect();
    let used: BTreeSet<_> = ports.values().copied().collect();
    ports.extend(
        new.into_iter()
            .zip((0..=u8::MAX).filter(|port| !used.contains(port))),
    );
    ports
}

fn random<const N: usize>(rng: &mut impl CryptoRng) -> [u8; N] {
    let mut bytes = [0; N];
    rng.fill_bytes(&mut bytes);
    bytes
}

fn random_uuid(rng: &mut impl CryptoRng) -> Uuid {
    uuid::Builder::from_random_bytes(random(rng)).into_uuid()
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use rand::{SeedableRng, rngs::StdRng};
    use serde_json::json;

    use super::*;

    fn spec(disks: &[&str], nics: &[&str]) -> CompleteSpec {
        let disks: BTreeMap<_, _> = disks
            .iter()
            .map(|name| (*name, json!({ "source": "blank", "size": 1 })))
            .collect();
        let nics: BTreeMap<_, _> = nics.iter().map(|name| (*name, json!({}))).collect();
        let spec = json!({ "disks": disks, "nics": nics });
        CompleteSpec::built_in(serde_json::from_value(spec).unwrap())
    }

    fn rng(seed: u64) -> StdRng {
        StdRng::seed_from_u64(seed)
    }

    #[test]
    fn a_guest_finds_its_root_disk_first() {
        let identity = mint(None, &spec(&["data", "root"], &["lan"]), &mut rng(1));
        let ports: BTreeMap<_, _> = (identity.ports.iter())
            .map(|(slot, port)| (*port, slot.to_string()))
            .collect();
        let slots: Vec<_> = ports.into_values().collect();
        assert_eq!(slots, ["disk-root", "disk-data", "nic-lan"]);
    }

    #[test]
    fn an_identity_is_complete_and_well_formed() {
        let identity = mint(None, &spec(&["root", "data"], &["lan"]), &mut rng(1));
        assert_eq!(identity.smbios_uuid.get_version_num(), 4);
        assert_ne!(identity.smbios_uuid, identity.vmgenid);
        assert!(identity.macs[&"nic-lan".parse().unwrap()].is_unicast());
        for serial in identity.disk_serials.values() {
            // virtio-blk shows a guest at most 20 bytes.
            assert_eq!(serial.len(), 16);
        }
        let ports: Vec<_> = identity.ports.values().collect();
        assert_eq!(ports.len(), 3);
    }

    #[test]
    fn a_new_device_never_moves_another() {
        let before = mint(None, &spec(&["b", "c"], &["lan"]), &mut rng(1));
        let after = mint(
            Some(&before),
            &spec(&["a", "b", "c"], &["lan"]),
            &mut rng(2),
        );
        for (slot, port) in &before.ports {
            assert_eq!(after.ports[slot], *port);
        }
        assert_eq!(after.ports[&"disk-a".parse().unwrap()], 3);
        assert_eq!(after.smbios_uuid, before.smbios_uuid);

        let removed = mint(Some(&after), &spec(&["c"], &["lan"]), &mut rng(3));
        assert_eq!(removed.disk_serials.len(), 1);
        let again = mint(Some(&removed), &spec(&["c", "z"], &["lan"]), &mut rng(4));
        assert_eq!(again.ports[&"disk-z".parse().unwrap()], 0);
    }

    #[test]
    fn a_declared_mac_wins_over_a_generated_one() {
        let first = mint(None, &spec(&[], &["lan"]), &mut rng(1));
        let mac = "52:54:00:12:34:56".parse().unwrap();
        let spec = json!({ "nics": { "lan": { "mac": mac } } });
        let spec = CompleteSpec::built_in(serde_json::from_value(spec).unwrap());
        let second = mint(Some(&first), &spec, &mut rng(1));
        assert_eq!(second.macs.values().collect::<Vec<_>>(), [&mac]);
    }

    fn device_names() -> impl Strategy<Value = BTreeSet<String>> {
        prop::collection::btree_set("[a-z][a-z0-9]{0,5}", 0..8)
    }

    proptest! {
        #[test]
        fn minting_again_changes_nothing_and_clones_share_nothing(
            disks in device_names(),
            nics in device_names(),
            seed: u64,
        ) {
            let names = |set: &BTreeSet<String>| set.iter().cloned().collect::<Vec<_>>();
            let (disks, nics) = (names(&disks), names(&nics));
            let spec = spec(
                &disks.iter().map(String::as_str).collect::<Vec<_>>(),
                &nics.iter().map(String::as_str).collect::<Vec<_>>(),
            );
            let identity = mint(None, &spec, &mut rng(seed));
            prop_assert_eq!(&mint(None, &spec, &mut rng(seed)), &identity);
            prop_assert_eq!(&mint(Some(&identity), &spec, &mut rng(seed ^ 1)), &identity);

            let ports: BTreeSet<_> = identity.ports.values().collect();
            prop_assert_eq!(ports.len(), disks.len() + nics.len());

            let clone = mint(None, &spec, &mut rng(seed ^ 1));
            prop_assert_ne!(clone.smbios_uuid, identity.smbios_uuid);
            prop_assert_ne!(clone.vmgenid, identity.vmgenid);
            for (slot, mac) in &identity.macs {
                prop_assert_ne!(&clone.macs[slot], mac);
            }
            for (slot, serial) in &identity.disk_serials {
                prop_assert_ne!(&clone.disk_serials[slot], serial);
            }
        }
    }
}
