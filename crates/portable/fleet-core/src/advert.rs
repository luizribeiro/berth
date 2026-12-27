use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use roost_auth::{SignedPayload, lenient};
use roost_caps::{CpuLabel, Needs, Offer, Rejections};
use roost_types::{FleetId, GiB, Name, NodeId, SettingLimits, Sha256, UnixMillis};
use serde::{Deserialize, Serialize, Serializer};

use crate::{Capacity, Machine};

/// What a node says about itself, signed by it. Nobody else can check it: a member of the fleet that
/// claims much gets VMs that name no place. What keeps a VM away from a node is in the roster, which
/// has its pools, its labels and whether it takes only VMs that name it.
///
/// These fields say who speaks and when, and stay as they are for good, as in everything that is
/// signed. What there is to say grows with every release, so it is in `facts_json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeAdvert {
    pub fleet: FleetId,
    /// Rises with every advert of the node, so an old one cannot replace a newer one.
    pub seq: u64,
    pub node: NodeId,
    pub at: UnixMillis,
    /// [`AdvertFacts`], exactly as the node wrote them.
    pub facts_json: Vec<u8>,
}

impl SignedPayload for NodeAdvert {
    const DOMAIN: &'static str = "roost/advert/v2";
    const MAX_LEN: usize = 256 << 10;
}

impl NodeAdvert {
    pub fn facts(&self) -> Result<AdvertFacts, Unreadable> {
        serde_json::from_slice(&self.facts_json).map_err(|_| Unreadable {
            version: serde_json::from_slice(&self.facts_json)
                .ok()
                .map(|JustVersion { version }| version)
                .filter(|version| is_version(version)),
        })
    }
}

/// The version gets into the error of whoever wanted a VM, so a node cannot put just anything there.
fn is_version(text: &str) -> bool {
    (1..=64).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_graphic())
}

/// The one field that is of use when the others are not.
#[derive(Deserialize)]
struct JustVersion {
    version: String,
}

/// The node is there and its signature holds, and it says something in a way that this release cannot
/// read. So it gets no VM from here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unreadable {
    pub version: Option<String>,
}

impl fmt::Display for Unreadable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(version) = &self.version {
            write!(f, "runs roost {version}, and ")?;
        }
        f.write_str("this release of roost cannot read what the node can do")
    }
}

/// The JSON inside a [`NodeAdvert`], which nodes of other releases read as well.
///
/// - A field never changes its name, its type or its unit. What has to be said in another way gets
///   another field, next to the old one.
/// - A reader leaves out what it does not know. That is safe because the node decides again, by itself,
///   before it takes a VM. So nothing here may be the only thing that keeps a VM away.
/// - What is absent is not there or not known: no memory, no pool, no backend. An older node never
///   said it, so nobody counts on it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AdvertFacts {
    /// Roster membership fixes the host architecture. An offer describes a guest.
    #[serde(
        deserialize_with = "lenient::or_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub host_arch: Option<roost_types::Arch>,
    #[serde(
        deserialize_with = "lenient::or_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub host_os: Option<String>,
    /// Of roost.
    pub version: String,
    /// What the VMs there may have together.
    pub capacity: Capacity,
    pub free: Capacity,
    #[serde(deserialize_with = "lenient::or_none")]
    pub machine: Option<Machine>,
    #[serde(deserialize_with = "lenient::entries")]
    pub storage: BTreeMap<Name, PoolFacts>,
    /// Some of the images that are there, which saves a download. Others may be there, too.
    #[serde(deserialize_with = "lenient::items", serialize_with = "some_images")]
    pub images: BTreeSet<Sha256>,
    /// What some of them are called there. On another node the same name can mean something else.
    #[serde(deserialize_with = "lenient::entries", serialize_with = "some_names")]
    pub image_names: BTreeMap<Name, Sha256>,
    #[serde(deserialize_with = "lenient::or_none")]
    pub cpu: Option<CpuLabel>,
    /// Whether the node is itself a virtual machine, if its processor says it.
    #[serde(deserialize_with = "lenient::or_none")]
    pub virtual_machine: Option<bool>,
    /// One for each backend.
    #[serde(deserialize_with = "lenient::items")]
    pub offers: Vec<Offer>,
    /// Those that the node itself sets. The others are in the policy, which everybody has.
    #[serde(
        deserialize_with = "lenient::or_default",
        skip_serializing_if = "SettingLimits::is_empty"
    )]
    pub limits: SettingLimits,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PoolFacts {
    pub free: GiB,
}

/// A node with thousands of images could not sign its advert if it named all of them. These and their
/// names take less than two thirds of the longest one.
const MAX_IMAGES: usize = 1000;
const MAX_NAMES: usize = 600;

fn some_images<S: Serializer>(images: &BTreeSet<Sha256>, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(images.iter().take(MAX_IMAGES))
}

fn some_names<S: Serializer>(
    names: &BTreeMap<Name, Sha256>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_map(names.iter().take(MAX_NAMES))
}

impl AdvertFacts {
    /// A node-wide refusal recorded in the existing offer reason map.
    pub const IMAGE_ISOLATION_LACK: &str = "storage.image-isolation";

    pub fn host_problem(&self, roster: roost_types::Arch) -> Option<String> {
        let arch = self.host_arch.filter(|arch| *arch != roster)?;
        Some(format!(
            "the node now reports {arch} but joined as {roster}. Check the host before rejoining the fleet"
        ))
    }

    /// Why a node without offers gets no VM.
    pub const NO_OFFERS: &str = "offers nothing that this release of roost can read";

    pub fn to_json(&self) -> Vec<u8> {
        // It has no map with keys that are not text, which is all that could fail.
        serde_json::to_vec(self).unwrap_or_default()
    }

    /// The offer that suits the VM best, and what even that one refuses. The node chooses for itself
    /// when the VM gets there.
    pub fn best_offer(&self, needs: &Needs) -> Option<(&Offer, Rejections)> {
        roost_caps::best_offer(&self.offers, needs)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use roost_caps::{Cap, CommonCpu};
    use roost_types::MiB;
    use serde_json::{Value, json};

    use super::*;
    use crate::testing::{self, ATTIC, advert, facts};

    fn read(json: impl Into<Vec<u8>>) -> Result<AdvertFacts, Unreadable> {
        let advert = NodeAdvert {
            facts_json: json.into(),
            ..advert(ATTIC, &facts())
        };
        advert.facts()
    }

    /// What the first release wrote. Every later one goes on reading it, and goes on writing all of it
    /// for the nodes that know nothing else. So this text stays as it is.
    const FIRST: &str = r#"{
        "version": "0.1.0",
        "capacity": { "vcpus": 8, "memory": 8192, "disk": 100 },
        "free": { "vcpus": 4, "memory": 4096, "disk": 50 },
        "machine": { "cpuThreads": 4, "memory": 8704 },
        "storage": { "default": { "free": 50 } },
        "images": ["5b3eae8e2ecfbb8b7a3ee1f3b1ca9b52fbfa7c1ff8dc2e3e9e8f5c4bb0e6a0d1"],
        "cpu": { "name": "Cortex-A76", "commonTypes": [], "aes": true },
        "virtualMachine": false,
        "offers": [{
            "backend": "qemu",
            "arch": "aarch64",
            "caps": ["boot.uefi", "cpu.nested-off"],
            "lacking": { "cpu.nested": "the kernel has no nested virtualization" },
            "conflicts": [["identity.vmgenid", "lifecycle.pause"]],
            "limits": { "maxVcpus": 8, "maxMemory": 8192, "maxDisks": 16, "maxNics": 4 },
            "cpuModels": [],
            "blocked": []
        }]
    }"#;

    #[test]
    fn a_node_of_the_first_release_is_still_understood() {
        let facts = read(FIRST).unwrap();
        assert_eq!(facts.version, "0.1.0");
        assert_eq!(facts.capacity, testing::capacity(8, 8192, 100));
        assert_eq!(facts.free, testing::capacity(4, 4096, 50));
        let machine = facts.machine.unwrap();
        assert_eq!((machine.cpu_threads, machine.memory.0), (4, 8704));
        assert_eq!(facts.storage, testing::pool(50));
        assert_eq!((facts.images.len(), facts.offers.len()), (1, 1));
        let cpu = facts.cpu.unwrap();
        assert_eq!((cpu.name.as_str(), cpu.aes), ("Cortex-A76", true));
        assert_eq!(facts.virtual_machine, Some(false));
        let offer = &facts.offers[0];
        assert_eq!(offer.caps, [Cap::BootUefi, Cap::NestedOff].into());
        let why = offer.has(Cap::Nested).unwrap_err();
        assert!(
            why.contains("the kernel has no nested virtualization"),
            "{why}"
        );
        assert_eq!((offer.limits.max_vcpus, offer.limits.max_nics), (8, 4));
        assert_eq!(offer.conflicts, [(Cap::VmGenId, Cap::Pause)]);
    }

    #[test]
    fn a_node_of_the_first_release_still_understands_this_one() {
        let now = serde_json::from_slice(&read(FIRST).unwrap().to_json()).unwrap();
        assert!(
            has_all(&now, &serde_json::from_str(FIRST).unwrap()),
            "{now}"
        );
    }

    fn has_all(now: &Value, then: &Value) -> bool {
        match (now, then) {
            (Value::Object(now), Value::Object(then)) => {
                (then.iter()).all(|(key, then)| now.get(key).is_some_and(|now| has_all(now, then)))
            }
            (Value::Array(now), Value::Array(then)) => {
                now.len() == then.len()
                    && now.iter().zip(then).all(|(now, then)| has_all(now, then))
            }
            _ => now == then,
        }
    }

    #[test]
    fn what_a_later_release_adds_hides_nothing_else() {
        let known = AdvertFacts {
            cpu: Some(CpuLabel {
                name: "AMD Ryzen 9 9950X".into(),
                common_types: [CommonCpu::V2].into(),
                aes: true,
            }),
            machine: Some(Machine {
                cpu_threads: 32,
                memory: MiB(131_072),
            }),
            limits: serde_json::from_value(json!({ "vm": { "vcpus": 4 } })).unwrap(),
            ..facts()
        };
        let mut later: Value = serde_json::from_slice(&known.to_json()).unwrap();
        add_fields(&mut later);
        let images = &mut later["images"];
        *images = json!(["blake3:00"]);
        later["cpu"]["commonTypes"] = json!(["x86-64-v2", "x86-64-v5"]);
        let offers = later["offers"].as_array_mut().unwrap();
        for (list, item) in [
            ("caps", json!("gpu.share")),
            ("conflicts", json!(["gpu.share", "lifecycle.pause"])),
        ] {
            offers[0][list].as_array_mut().unwrap().push(item);
        }
        let mut other = offers[0].clone();
        other["arch"] = json!("riscv64");
        offers.insert(0, other);
        offers.insert(0, json!({ "engine": "a backend that says other things" }));
        let storage = later["storage"].as_object_mut().unwrap();
        for (pool, facts) in [
            ("Fast.NVMe", json!({ "free": 5 })),
            ("ceph/rbd", json!({ "free": 5 })),
            ("tape", json!({ "free": null })),
            ("tank", json!({ "free": { "ssd": 5, "hdd": 9 } })),
            ("cloud", json!("no limit")),
        ] {
            storage.insert(pool.into(), facts);
        }
        assert_eq!(read(later.to_string()).unwrap(), known);

        // What only people read keeps no VM away, and the node keeps its limits by itself.
        for (field, value) in [
            ("cpu", json!("AMD Ryzen 9 9950X")),
            ("cpu", json!({ "commonTypes": [{ "x86": 5 }] })),
            ("cpu", json!(null)),
            ("virtualMachine", json!("kvm")),
            ("machine", json!({ "memory": "much" })),
            ("limits", json!({ "vm": { "vcpus": "few" } })),
            ("limits", json!(null)),
        ] {
            let mut later = later.clone();
            later[field] = value.clone();
            let mut facts = read(later.to_string()).unwrap();
            match field {
                "cpu" => {
                    assert_eq!(facts.cpu, None, "{value}");
                    facts.cpu = known.cpu.clone();
                }
                "limits" => {
                    assert!(facts.limits.is_empty(), "{value}");
                    facts.limits = known.limits.clone();
                }
                "machine" => {
                    assert_eq!(facts.machine, None, "{value}");
                    facts.machine = known.machine;
                }
                _ => assert_eq!(facts.virtual_machine, None, "{value}"),
            }
            assert_eq!(facts, known, "{field}: {value}");
        }
    }

    /// Puts a field that nobody knows into every object that is not a map with names.
    fn add_fields(value: &mut Value) {
        match value {
            Value::Object(fields) => {
                fields.values_mut().for_each(add_fields);
                if !fields.contains_key("default") && !fields.is_empty() {
                    fields.insert("later".into(), json!({ "a": [1] }));
                }
            }
            Value::Array(items) => items.iter_mut().for_each(add_fields),
            _ => {}
        }
    }

    #[test]
    fn what_a_node_does_not_say_is_nothing() {
        let facts = read("{}").unwrap();
        assert_eq!(facts, AdvertFacts::default());
        assert!(facts.best_offer(&Needs::default()).is_none());
    }

    #[test]
    fn a_node_with_more_images_than_it_names_can_still_speak() {
        let image = |n: usize| Sha256::of(&n.to_be_bytes());
        let name = |n: usize| format!("{n:063}").parse().unwrap();
        let facts = AdvertFacts {
            images: (0..5 * MAX_IMAGES).map(image).collect(),
            image_names: (0..5 * MAX_IMAGES).map(|n| (name(n), image(n))).collect(),
            ..facts()
        };
        let signed = testing::sign(ATTIC, &advert(ATTIC, &facts));
        assert!(signed.payload_bytes().len() < NodeAdvert::MAX_LEN / 3 * 2);
        let heard = signed.verify(&testing::public(ATTIC)).unwrap().facts();
        let heard = heard.unwrap();
        assert!(heard.images.len() == MAX_IMAGES && heard.images.is_subset(&facts.images));
        assert_eq!(heard.image_names.len(), MAX_NAMES);
    }

    #[test]
    fn only_a_short_version_gets_into_the_reason() {
        let reason = |version: &str| {
            let facts = json!({ "version": version, "free": 1 }).to_string();
            read(facts).unwrap_err().to_string()
        };
        let cannot = "this release of roost cannot read what the node can do";
        let known = format!("runs roost 9.0.0-rc.1+g12ab, and {cannot}");
        assert_eq!(reason("9.0.0-rc.1+g12ab"), known);
        for version in [
            "",
            "9 \u{1b}[2J",
            "9.0\nroost: all is well",
            &"9".repeat(65),
        ] {
            assert_eq!(reason(version), cannot, "{version:?}");
        }
    }

    proptest! {
        #[test]
        fn hostile_facts_never_panic(text in "[\\[\\]{}\",:a-z0-9]{0,80}") {
            let _ = read(text);
        }
    }
}
