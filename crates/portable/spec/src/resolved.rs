use std::{collections::BTreeMap, net::SocketAddrV4};

use berth_caps::{Cap, CapSet};
use berth_types::{
    Arch, DeviceSlot, Generation, GiB, ImageFormat, Mac, MiB, Name, Protocol, Reach, Sha256, VmId,
    VolumeId,
};
use data_encoding::BASE32_NOPAD;
use rand_core::CryptoRng;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{CompleteSpec, CpuModel, DiskSource, DiskSpec, FirmwareKind, VmSpec};

/// The serial number of the seed, and of no other disk. A guest runs programs from the seed as root.
/// It cannot find it by the label, which anybody who can write to a disk may put on that one.
pub const SEED_SERIAL: &str = "berth-seed";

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

    /// The disks in the order in which the VM tries to boot from them: those with a boot order, the
    /// root disk, and then the others as the guest finds them. So a disk with any other name never
    /// takes the place of the system, whatever is on it.
    pub fn boot_sequence(&self) -> Vec<&ResolvedDisk> {
        let mut disks: Vec<_> = self.disks.iter().collect();
        disks.sort_by_key(|disk| self.identity.turn(&disk.slot, disk.boot_order));
        disks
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
    pub reach: Reach,
    pub forwards: Vec<ResolvedForward>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedForward {
    pub protocol: Protocol,
    pub host: SocketAddrV4,
    pub guest_port: u16,
}

/// What makes this guest itself. Minted once and kept for life, except for the network cards of a VM
/// that gets another system ([`mint_with_cards`]). A copy of the VM shares only the ports.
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

impl GuestIdentity {
    /// A device that the spec had lost and that the guest still has from `earlier`. It moves only if
    /// another one has its port by now.
    pub fn take_back(&mut self, slot: &DeviceSlot, earlier: &Self) {
        if self.ports.contains_key(slot) {
            return;
        }
        let device = || slot.clone();
        (self.macs).extend(earlier.macs.get(slot).map(|&mac| (device(), mac)));
        let serial = earlier.disk_serials.get(slot);
        (self.disk_serials).extend(serial.map(|serial| (device(), serial.clone())));
        let port = earlier.ports.get(slot).copied();
        let port = port.filter(|port| !self.ports.values().any(|taken| taken == port));
        self.ports.extend(port.map(|port| (device(), port)));
    }

    /// When the VM tries to boot from the disk, for [`ResolvedVmSpec::boot_sequence`].
    fn turn(&self, disk: &DeviceSlot, boot_order: Option<u8>) -> impl Ord + use<> {
        let order = boot_order.map_or(u16::MAX, u16::from);
        (order, !disk.is_root(), self.ports.get(disk).copied())
    }

    /// The disk with the system that the VM boots, or that an installer writes.
    pub fn system_disk<'a>(&self, spec: &'a VmSpec) -> Option<&'a Name> {
        let mut disks: Vec<_> = spec.disks.iter().collect();
        disks.sort_by_key(|(name, disk)| self.turn(&DeviceSlot::disk(name), disk.boot_order));
        let is_image = |disk: &DiskSpec| matches!(disk.source, DiskSource::Image(_));
        // Whoever gives another disk a later turn than an image is about to fill that one from it.
        let is_filled = |disk: &DiskSpec| disk.boot_order.is_some() && !is_image(disk);
        let is_installer = |at: usize, disk: &DiskSpec| {
            let later = &disks[at + 1..];
            disk.boot_order.is_some()
                && is_image(disk)
                && later.iter().any(|(_, disk)| is_filled(disk))
        };
        let mut disks = disks.iter().enumerate();
        let system = disks.find(|(at, (_, disk))| !disk.read_only && !is_installer(*at, disk));
        system.map(|(_, (name, _))| *name)
    }

    /// For a guest that wakes up in its own past, as after a restore. By this it notices that what it
    /// takes for new was there before, such as its random numbers.
    #[must_use]
    pub fn back_in_time(self, rng: &mut impl CryptoRng) -> Self {
        Self {
            vmgenid: random_uuid(rng),
            ..self
        }
    }
}

/// Fills only what `existing` lacks, and forgets devices that are not in the spec. For a new VM that
/// is a copy of another one there is [`mint_copy`].
pub fn mint(
    existing: Option<&GuestIdentity>,
    spec: &CompleteSpec,
    rng: &mut impl CryptoRng,
) -> GuestIdentity {
    mint_in_place(existing, existing, spec, rng)
}

/// For a copy of a VM. It shares nothing with the original by which anybody could take one for the
/// other. Its devices are where the original has them, because the system on its disks knows them by
/// that: Linux names network interfaces after their place.
pub fn mint_copy(
    original: &GuestIdentity,
    spec: &CompleteSpec,
    rng: &mut impl CryptoRng,
) -> GuestIdentity {
    mint_in_place(None, Some(original), spec, rng)
}

/// Gives a VM the network cards of the `former` one that its system ran in. The settings of a system
/// may name a card by its address, as those that cloud-init writes do, or by its place.
///
/// The former VM may still be there, and then both have the same address. A network in which they
/// could meet has to see to it that they do not. In the network `user` every VM is alone.
pub fn mint_with_cards(
    former: &GuestIdentity,
    own: &GuestIdentity,
    spec: &CompleteSpec,
    rng: &mut impl CryptoRng,
) -> GuestIdentity {
    let mut known = own.clone();
    known
        .macs
        .retain(|_, mac| former.macs.values().all(|other| other != mac));
    let nics = spec.nics();
    let declared: Vec<_> = nics.values().filter_map(|nic| nic.mac).collect();
    let (chosen, open): (Vec<_>, Vec<_>) = nics.iter().partition(|(_, nic)| nic.mac.is_some());
    let slots = open.into_iter().chain(chosen);
    let slots: Vec<_> = slots.map(|(name, _)| DeviceSlot::nic(name)).collect();
    // Whoever made the VM may have given the card another name, which the system never sees.
    let mut renamed: Vec<_> = (former.macs.keys())
        .filter(|slot| !slots.contains(slot))
        .collect();
    renamed.sort_by_key(|slot| former.ports.get(slot));
    let mut renamed = renamed.into_iter();
    for slot in slots {
        let is_there = former.macs.contains_key(&slot);
        let Some(old) = is_there.then_some(&slot).or_else(|| renamed.next()) else {
            continue;
        };
        if let Some(mac) = former.macs.get(old).filter(|mac| !declared.contains(mac)) {
            known.macs.insert(slot.clone(), *mac);
        }
        if let Some(port) = former.ports.get(old) {
            let disks = spec.disks.keys().map(DeviceSlot::disk);
            let mut disks: Vec<_> = disks
                .filter_map(|disk| Some((*known.ports.get(&disk)?, disk)))
                .collect();
            disks.sort();
            let is_taken = disks.iter().any(|(taken, _)| taken == port);
            known.ports.retain(|_, taken| taken != port);
            known.ports.insert(slot, *port);
            if is_taken {
                // The guest numbers them in this order, and the VM may boot by it.
                for (_, disk) in &disks {
                    known.ports.remove(disk);
                }
                for (_, disk) in disks {
                    let free =
                        (0..PORTS).find(|port| known.ports.values().all(|used| used != port));
                    known.ports.extend(free.map(|port| (disk, port)));
                }
            }
        }
    }
    mint(Some(&known), spec, rng)
}

/// The devices that `places` has stay where they are there.
fn mint_in_place(
    existing: Option<&GuestIdentity>,
    places: Option<&GuestIdentity>,
    spec: &CompleteSpec,
    rng: &mut impl CryptoRng,
) -> GuestIdentity {
    let mut disks: Vec<_> = spec.disks.keys().map(DeviceSlot::disk).collect();
    // Guests number their disks in the order of the ports, and firmware that nobody can give an order
    // tries them so.
    disks.sort_by_key(|slot| !slot.is_root());
    let nics: Vec<_> = spec.nics().keys().map(DeviceSlot::nic).collect();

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
        ports: assign_ports(places, &disks, &nics),
    }
}

/// More than a spec can have devices, and no more than any machine has.
const PORTS: u8 = 32;

/// Known devices stay where they are, or a system would find its disks and its network under other
/// names. A VM tries its disks in the order of their ports if nobody says otherwise, so a new one goes
/// behind all others, even if one that is gone has left a free port in front of them: what is on it
/// must not start in place of the system. If there is none behind them, it takes the last free one.
fn assign_ports(
    existing: Option<&GuestIdentity>,
    disks: &[DeviceSlot],
    nics: &[DeviceSlot],
) -> BTreeMap<DeviceSlot, u8> {
    let known = |slot: &DeviceSlot| existing?.ports.get(slot).copied();
    let all = disks.iter().chain(nics);
    let mut ports: BTreeMap<_, _> = all
        .filter_map(|slot| Some((slot.clone(), known(slot)?)))
        .collect();
    let last = disks.iter().filter_map(known).max();
    let behind = last.map_or(0, |port| port.saturating_add(1));
    let new_disks = disks.iter().map(|slot| (slot, behind));
    let new = new_disks.chain(nics.iter().map(|slot| (slot, 0)));
    for (slot, from) in new.filter(|(slot, _)| known(slot).is_none()) {
        let mut tried = (from..PORTS).chain((0..from).rev());
        let free = tried.find(|port| ports.values().all(|used| used != port));
        ports.extend(free.map(|port| (slot.clone(), port)));
    }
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
    use std::collections::BTreeSet;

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
        assert!(again.ports[&"disk-z".parse().unwrap()] > before.ports[&"disk-c".parse().unwrap()]);
    }

    #[test]
    fn a_device_that_comes_back_is_the_same_and_moves_only_for_another() {
        let first = mint(None, &spec(&["data", "root"], &["lan"]), &mut rng(1));
        let all: Vec<DeviceSlot> = first.ports.keys().cloned().collect();
        let back = |now: &GuestIdentity| {
            let mut now = now.clone();
            all.iter().for_each(|slot| now.take_back(slot, &first));
            now
        };
        let less = mint(Some(&first), &spec(&["root"], &[]), &mut rng(2));
        assert_eq!(back(&less), first);

        let taken = mint(Some(&less), &spec(&["other", "root"], &[]), &mut rng(3));
        let all = spec(&["data", "other", "root"], &["lan"]);
        let now = mint(Some(&back(&taken)), &all, &mut rng(4));
        let ports: BTreeSet<_> = now.ports.values().collect();
        assert_eq!(ports.len(), 4);
        for (slot, serial) in &first.disk_serials {
            assert_eq!(&now.disk_serials[slot], serial);
        }
        assert_eq!(now.macs, first.macs);
    }

    #[test]
    fn a_new_disk_never_takes_the_place_of_the_system() {
        let first = mint(None, &spec(&["data", "system"], &["lan"]), &mut rng(1));
        let mut now = mint(Some(&first), &spec(&["system"], &["lan"]), &mut rng(2));
        let system: DeviceSlot = "disk-system".parse().unwrap();
        // Two others take turns, so that there is always one behind which the next one goes.
        let names: Vec<_> = (0..100).map(|n| format!("a{n:02}")).collect();
        for pair in names.windows(2) {
            let disks = [pair[0].as_str(), &pair[1], "system"];
            for disks in [&disks[..], &disks[1..]] {
                now = mint(Some(&now), &spec(disks, &["lan"]), &mut rng(3));
                assert_eq!(now.ports[&system], first.ports[&system]);
                let ports: BTreeSet<_> = now.ports.values().collect();
                assert_eq!(ports.len(), disks.len() + 1);
                assert!(ports.iter().all(|port| **port < PORTS));
                let mut disks = now
                    .ports
                    .iter()
                    .filter(|(slot, _)| !slot.as_str().starts_with("nic"));
                assert!(disks.all(|(slot, port)| *slot == system || *port > now.ports[&system]));
            }
        }
    }

    #[test]
    fn a_copy_has_its_devices_where_the_original_has_them() {
        let first = mint(None, &spec(&["root"], &["lan"]), &mut rng(1));
        let spec = spec(&["data", "root"], &["lan"]);
        let grown = mint(Some(&first), &spec, &mut rng(2));
        assert_eq!(grown.ports[&"disk-data".parse().unwrap()], 2);
        assert_eq!(mint_copy(&grown, &spec, &mut rng(3)).ports, grown.ports);
    }

    #[test]
    fn a_system_finds_its_network_cards_in_another_vm() {
        let slot = |name: &str| -> DeviceSlot { name.parse().unwrap() };
        let former = mint(None, &spec(&["root"], &["lan", "wan"]), &mut rng(1));
        let now = |seed: u64, disks: &[&str], nics: &[&str]| {
            let spec = spec(disks, nics);
            let own = mint(None, &spec, &mut rng(seed));
            let now = mint_with_cards(&former, &own, &spec, &mut rng(seed + 100));
            assert_eq!(now.smbios_uuid, own.smbios_uuid);
            assert_eq!(now.vmgenid, own.vmgenid);
            assert_eq!(now.disk_serials, own.disk_serials);
            let macs: BTreeSet<_> = now.macs.values().collect();
            let ports: BTreeSet<_> = now.ports.values().collect();
            assert_eq!(macs.len(), nics.len());
            assert_eq!(ports.len(), nics.len() + disks.len());
            now
        };
        // The names of the cards are for people, and the system knows only their addresses.
        let more = now(2, &["a", "b", "root"], &["eth0", "eth1", "wan"]);
        for (new, old) in [("nic-eth0", "nic-lan"), ("nic-wan", "nic-wan")] {
            assert_eq!(more.macs[&slot(new)], former.macs[&slot(old)]);
            assert_eq!(more.ports[&slot(new)], former.ports[&slot(old)]);
        }
        let less = now(3, &["root"], &["wan"]);
        assert_eq!(less.macs[&slot("nic-wan")], former.macs[&slot("nic-wan")]);
        assert_eq!(now(4, &["root"], &[]).macs, BTreeMap::new());
    }

    #[test]
    fn a_network_card_leaves_the_disks_in_their_order() {
        let former = mint(None, &spec(&["root"], &["lan"]), &mut rng(1));
        let spec = spec(&["a", "b", "root"], &["lan"]);
        let own = mint(None, &spec, &mut rng(2));
        let now = mint_with_cards(&former, &own, &spec, &mut rng(3));
        let mut places: Vec<_> = now.ports.iter().collect();
        places.sort_by_key(|(_, port)| **port);
        let order: Vec<_> = places.iter().map(|(slot, _)| slot.as_str()).collect();
        assert_eq!(order, ["disk-root", "nic-lan", "disk-a", "disk-b"]);
    }

    #[test]
    fn a_vm_boots_from_the_disk_with_its_system() {
        let blank = json!({ "source": "blank" });
        let image = json!({ "source": { "image": "debian13" } });
        let volume = json!({ "source": { "volume": "old" } });
        let cd = json!({ "source": { "image": "installer" }, "readOnly": true });
        let order = |disk: &serde_json::Value, order: u8| {
            let mut disk = disk.clone();
            disk["bootOrder"] = order.into();
            disk
        };
        for (disks, system) in [
            (json!({}), None),
            (json!({ "cd": cd }), None),
            (json!({ "root": image, "a": volume }), "root".into()),
            (json!({ "root": blank, "cd": order(&cd, 1) }), "root".into()),
            (
                json!({ "root": order(&blank, 2), "cd": order(&image, 1) }),
                "root".into(),
            ),
            (
                json!({ "root": order(&image, 1), "data": blank }),
                "root".into(),
            ),
            (
                json!({ "root": order(&image, 1), "old": order(&image, 2) }),
                "root".into(),
            ),
            (
                json!({ "root": blank, "system": order(&volume, 1) }),
                "system".into(),
            ),
        ] {
            let spec = json!({ "disks": disks });
            let spec = CompleteSpec::built_in(serde_json::from_value(spec).unwrap());
            let identity = mint(None, &spec, &mut rng(1));
            let found: Option<&str> = identity.system_disk(&spec).map(Name::as_str);
            assert_eq!(found, system, "{disks}");
        }

        // One that came later is behind the others, whatever its name is.
        let first = mint(None, &spec(&["os"], &[]), &mut rng(1));
        let both = spec(&["data", "os"], &[]);
        let identity = mint(Some(&first), &both, &mut rng(2));
        assert_eq!(identity.system_disk(&both).map(Name::as_str), Some("os"));
    }

    #[test]
    fn a_declared_mac_wins_over_a_generated_one() {
        let first = mint(None, &spec(&[], &["lan"]), &mut rng(1));
        let mac = "52:54:00:12:34:56".parse().unwrap();
        let spec = json!({ "nics": { "lan": { "mac": mac } } });
        let spec = CompleteSpec::built_in(serde_json::from_value(spec).unwrap());
        let second = mint(Some(&first), &spec, &mut rng(1));
        assert_eq!(second.macs.values().collect::<Vec<_>>(), [&mac]);

        // Also over that of a former VM, and no other card has it then.
        let nics = json!({ "a": {}, "lan": { "mac": mac } });
        let spec = CompleteSpec::built_in(serde_json::from_value(json!({ "nics": nics })).unwrap());
        for former in [&first, &second] {
            let own = mint(None, &spec, &mut rng(2));
            let now = mint_with_cards(former, &own, &spec, &mut rng(3));
            assert_eq!(now.macs[&"nic-lan".parse().unwrap()], mac);
            assert_ne!(now.macs[&"nic-a".parse().unwrap()], mac);
        }
        let nics = json!({ "a": { "mac": first.macs.values().next() }, "lan": {} });
        let spec = CompleteSpec::built_in(serde_json::from_value(json!({ "nics": nics })).unwrap());
        let own = mint(None, &spec, &mut rng(2));
        assert_eq!(
            mint_with_cards(&first, &own, &spec, &mut rng(3)).macs,
            own.macs
        );
        // And a card without one has what the system knows.
        let nics = json!({ "a": { "mac": mac }, "b": {} });
        let spec = CompleteSpec::built_in(serde_json::from_value(json!({ "nics": nics })).unwrap());
        let own = mint(None, &spec, &mut rng(2));
        let now = mint_with_cards(&first, &own, &spec, &mut rng(3));
        let known = first.macs.values().next().unwrap();
        assert_eq!(now.macs[&"nic-b".parse().unwrap()], *known);
    }

    fn device_names() -> impl Strategy<Value = BTreeSet<String>> {
        prop::collection::btree_set("[a-z][a-z0-9]{0,5}", 0..8)
    }

    proptest! {
        #[test]
        fn minting_again_changes_nothing_and_a_copy_can_be_told_apart(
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

            let clone = mint_copy(&identity, &spec, &mut rng(seed ^ 1));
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
