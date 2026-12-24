use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
};

use berth_auth::SignedPayload;
use berth_caps::{Cap, CapSet};
use berth_spec::{DiskSource, ImageRef, PlacementSpec, PlacementTarget, Strategy, VmSpec};
use berth_types::{Arch, GiB, ImageFormat, MiB, Millis, Name, NodeId, Sha256, UnixMillis};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{NodeRecord, Roster};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Capacity {
    pub vcpus: u32,
    pub memory: MiB,
    pub disk: GiB,
}

/// What a node says about itself, signed by it. Pools, labels and explicit-only come from the
/// roster instead, so a node cannot attract VMs by claiming them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeAdvert {
    pub schema: u16,
    /// Rises with every advert of the node, so an old one cannot replace a newer one.
    pub seq: u64,
    pub node: NodeId,
    pub at: UnixMillis,
    pub arch: Arch,
    pub capacity: Capacity,
    pub free: Capacity,
    pub caps: CapSet,
    /// Always `none` until capabilities are proven by tests on the node.
    pub evidence: String,
    pub images: BTreeSet<Sha256>,
    pub storage: Vec<StorageAdvert>,
    pub version: String,
}

impl SignedPayload for NodeAdvert {
    const DOMAIN: &'static str = "berth/advert/v1";
    const MAX_LEN: usize = 256 << 10;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StorageAdvert {
    pub name: Name,
    pub free: GiB,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ImageFacts {
    pub digest: Sha256,
    pub format: ImageFormat,
    pub arch: Option<Arch>,
    /// In bytes.
    pub size: u64,
    /// In bytes.
    pub virtual_size: u64,
}

impl ImageFacts {
    /// The smallest disk that holds the image.
    pub fn disk_size(&self) -> GiB {
        GiB(self.virtual_size.div_ceil(1 << 30))
    }
}

/// What a node must have to run a spec, derived the same way everywhere.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Requirements {
    pub arch: Option<Arch>,
    pub capacity: Capacity,
    pub caps: CapSet,
    pub images: BTreeSet<ImageRef>,
    /// Disk needed in each storage pool.
    pub storage: Vec<StorageAdvert>,
}

/// `images` has the facts of every image that the spec names. The size of a disk on an image that
/// is missing there counts as nothing here, and the node that knows the image checks it.
pub fn requirements(spec: &VmSpec, images: &BTreeMap<ImageRef, ImageFacts>) -> Requirements {
    let mut arch = spec.arch;
    let mut wanted = BTreeSet::new();
    let mut storage = BTreeMap::new();
    for disk in spec.disks.values() {
        let size = match &disk.source {
            // It has its place already, so it takes nothing new.
            DiskSource::Volume(_) => continue,
            DiskSource::Blank => disk.size,
            DiskSource::Image(image) => {
                let facts = images.get(image);
                arch = arch.or(facts.and_then(|facts| facts.arch));
                wanted.insert(
                    facts.map_or_else(|| image.clone(), |facts| ImageRef::Digest(facts.digest)),
                );
                disk.size.or(facts.map(ImageFacts::disk_size))
            }
        };
        let sum: &mut GiB = storage.entry(disk.storage.clone()).or_default();
        *sum = sum.saturating_add(size.unwrap_or_default());
    }

    let mut caps = CapSet::from([
        Cap::BootUefi,
        Cap::PersistentNvram,
        Cap::SmbiosIdentity,
        Cap::VmGenId,
    ]);
    if !spec.disks.is_empty() {
        caps.insert(Cap::DiskSerial);
    }
    if !spec.nics.is_empty() {
        caps.insert(Cap::StableMac);
    }
    Requirements {
        arch,
        capacity: Capacity {
            vcpus: spec.cpu.vcpus.into(),
            memory: spec.memory.mib,
            disk: storage.values().copied().fold(GiB(0), GiB::saturating_add),
        },
        caps,
        images: wanted,
        storage: (storage.into_iter())
            .map(|(name, free)| StorageAdvert { name, free })
            .collect(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub node: NodeId,
    /// The verified advert, or why there is none.
    pub offer: Result<NodeAdvert, String>,
    /// How far the node is from the requester, or from the VM that `prefer.near` names.
    pub rtt: Option<Millis>,
    /// Refusals and boot failures of this node in the last hour.
    pub recent_failures: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Decision {
    /// Best first.
    pub chosen: Vec<ScoredNode>,
    pub rejected: Vec<RejectedNode>,
}

/// Every term is 0 to 1000 and higher is better, so the choice can be explained.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ScoredNode {
    pub node: NodeId,
    pub name: Name,
    pub total: u32,
    /// Weight 40: the smallest free fraction left of what the VM needs, or its inverse to pack.
    pub headroom: u32,
    /// Weight 30: how many of the images the node already has.
    pub cached: u32,
    /// Weight 20: close to the requester, or to the VM named by `near`.
    pub near: u32,
    /// Weight 10: few recent failures.
    pub history: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RejectedNode {
    pub node: NodeId,
    pub name: Name,
    pub reasons: Vec<String>,
}

/// Filters, then scores. Deterministic, so the same offers always give the same decision. Leaves out
/// candidates that are not in the roster.
pub fn decide(
    requirements: &Requirements,
    placement: &PlacementSpec,
    candidates: &[Candidate],
    roster: &Roster,
) -> Decision {
    let mut decision = Decision::default();
    for candidate in candidates {
        let Some(record) = roster.node(&candidate.node) else {
            continue;
        };
        let mut reasons = unsuitable(placement, requirements.arch, record);
        match &candidate.offer {
            Ok(offer) if offer.node == record.id => {
                reasons.extend(shortages(requirements, offer));
                if reasons.is_empty() {
                    let scored = score(requirements, placement, candidate, offer, record);
                    decision.chosen.push(scored);
                    continue;
                }
            }
            Ok(_) => reasons.push("sent the offer of another node".to_owned()),
            Err(why) => reasons.push(why.clone()),
        }
        decision.rejected.push(RejectedNode {
            node: record.id,
            name: record.name.clone(),
            reasons,
        });
    }
    (decision.chosen).sort_by_key(|scored| (Reverse(scored.total), scored.node));
    decision.rejected.sort_by_key(|rejected| rejected.node);
    decision
}

/// Why the VM may not go to the node, whatever the node offers.
fn unsuitable(placement: &PlacementSpec, arch: Option<Arch>, record: &NodeRecord) -> Vec<String> {
    let mut reasons = Vec::new();
    let named = match &placement.target {
        PlacementTarget::Auto => false,
        PlacementTarget::Node(name) => {
            if *name != record.name {
                reasons.push(format!("the VM must go to the node {name}"));
            }
            *name == record.name
        }
        PlacementTarget::Pool(pool) => {
            if !record.pools.contains(pool) {
                reasons.push(format!("is not in the pool {pool}"));
            }
            false
        }
    };
    if record.explicit_only && !named {
        reasons.push("takes only VMs that name it".to_owned());
    }
    let require = &placement.require;
    let archs: BTreeSet<Arch> = arch.into_iter().chain(require.arch).collect();
    for arch in archs.into_iter().filter(|arch| *arch != record.arch) {
        reasons.push(format!("is {} and not {arch}", record.arch));
    }
    for (key, value) in &require.node_labels.0 {
        if record.labels.0.get(key) != Some(value) {
            reasons.push(format!("lacks the label {key}={value}"));
        }
    }
    if require.not_on.contains(&record.name) {
        reasons.push("is excluded by name".to_owned());
    }
    reasons
}

/// What the VM needs and the node does not offer.
fn shortages(requirements: &Requirements, offer: &NodeAdvert) -> Vec<String> {
    let short = |what: &str, needed: u64, free: u64| {
        (needed > free).then(|| format!("needs {needed} {what} and has {free} free"))
    };
    let (needed, free) = (&requirements.capacity, &offer.free);
    let mut reasons = vec![
        short("vCPUs", needed.vcpus.into(), free.vcpus.into()),
        short("MiB of memory", needed.memory.0, free.memory.0),
        short("GiB of disk", needed.disk.0, free.disk.0),
    ];
    reasons.extend(requirements.storage.iter().map(|needed| {
        let name = &needed.name;
        match offer.storage.iter().find(|pool| pool.name == *name) {
            Some(pool) => {
                let what = format!("GiB in the storage pool {name}");
                short(&what, needed.free.0, pool.free.0)
            }
            None => Some(format!("has no storage pool {name}")),
        }
    }));
    let mut reasons: Vec<_> = reasons.into_iter().flatten().collect();
    let missing = requirements.caps.difference(&offer.caps);
    reasons.extend(missing.map(|cap| format!("lacks {cap}")));
    reasons
}

const FULL: u32 = 1000;

fn per_mille(part: u64, whole: u64) -> u32 {
    let share = u128::from(part) * u128::from(FULL) / u128::from(whole.max(1));
    u32::try_from(share).unwrap_or(FULL).min(FULL)
}

fn score(
    requirements: &Requirements,
    placement: &PlacementSpec,
    candidate: &Candidate,
    offer: &NodeAdvert,
    record: &NodeRecord,
) -> ScoredNode {
    let (needed, free, all) = (&requirements.capacity, &offer.free, &offer.capacity);
    let taken: [(u64, u64, u64); 3] = [
        (needed.vcpus.into(), free.vcpus.into(), all.vcpus.into()),
        (needed.memory.0, free.memory.0, all.memory.0),
        (needed.disk.0, free.disk.0, all.disk.0),
    ];
    // A full disk says nothing about a VM that needs none.
    let left = (taken.iter())
        .filter(|(needed, ..)| *needed > 0)
        .map(|(needed, free, all)| per_mille(free - needed, *all))
        .min()
        .unwrap_or(FULL);
    let headroom = match placement.prefer.strategy {
        Strategy::Balanced => left,
        Strategy::Pack => FULL - left,
    };

    let images = &requirements.images;
    let held = images
        .iter()
        .filter(|image| matches!(image, ImageRef::Digest(digest) if offer.images.contains(digest)));
    let cached = match images.len() {
        0 => FULL,
        all => per_mille(held.count() as u64, all as u64),
    };
    let near = (candidate.rtt).map_or(0, |rtt| FULL - per_mille(rtt.0, 100));
    let history = FULL.saturating_sub(candidate.recent_failures.saturating_mul(250));
    ScoredNode {
        node: record.id,
        name: record.name.clone(),
        total: (40 * headroom + 30 * cached + 20 * near + 10 * history) / 100,
        headroom,
        cached,
        near,
        history,
    }
}

#[cfg(test)]
mod tests {
    use proptest::{
        prelude::{Just, any, prop, prop_assert, prop_assert_eq, prop_oneof, proptest},
        strategy::Strategy as Generator,
    };
    use serde_json::json;

    use super::*;
    use crate::{
        RosterOp,
        testing::{ATTIC, CELLAR, HOME, Lab, NOBODY, NOW, name, node},
    };

    fn capacity(vcpus: u32, memory: u64, disk: u64) -> Capacity {
        Capacity {
            vcpus,
            memory: MiB(memory),
            disk: GiB(disk),
        }
    }

    fn advert(n: u8) -> NodeAdvert {
        NodeAdvert {
            schema: 1,
            seq: 1,
            node: node(n),
            at: NOW,
            arch: Arch::X86_64,
            capacity: capacity(8, 8192, 100),
            free: capacity(8, 8192, 100),
            caps: Cap::ALL.iter().copied().collect(),
            evidence: "none".into(),
            images: BTreeSet::new(),
            storage: vec![StorageAdvert {
                name: name("default"),
                free: GiB(100),
            }],
            version: "0.1.0".into(),
        }
    }

    fn candidate(n: u8) -> Candidate {
        Candidate {
            node: node(n),
            offer: Ok(advert(n)),
            rtt: Some(Millis(0)),
            recent_failures: 0,
        }
    }

    fn spec(json: serde_json::Value) -> VmSpec {
        serde_json::from_value(json).unwrap()
    }

    fn debian() -> Sha256 {
        Sha256::of(b"debian")
    }

    /// Two vCPUs, 2 GiB of memory and a disk of 10 GiB on the image `debian`.
    fn needs() -> Requirements {
        let facts = ImageFacts {
            digest: debian(),
            format: ImageFormat::Qcow2,
            arch: Some(Arch::X86_64),
            size: 1,
            virtual_size: 3 << 30,
        };
        let web = json!({
            "disks": { "root": { "source": { "image": "debian" }, "size": 10 } },
            "nics": { "lan": {} },
        });
        let images = [(ImageRef::Name(name("debian")), facts)].into();
        requirements(&spec(web), &images)
    }

    /// The home node takes only VMs that name it.
    fn lab() -> Lab {
        let mut lab = Lab::new();
        for (n, called, explicit_only) in [(HOME, "home", true), (CELLAR, "cellar", false)] {
            let op = RosterOp::SetNode {
                node: node(n),
                name: name(called),
                labels: serde_json::from_value(json!({ "disk": "ssd" })).unwrap(),
                pools: [name("ssd")].into(),
                explicit_only,
            };
            lab.push(HOME, op);
        }
        lab
    }

    fn placement(json: serde_json::Value) -> PlacementSpec {
        serde_json::from_value(json).unwrap()
    }

    fn all() -> Vec<Candidate> {
        [HOME, ATTIC, CELLAR].map(candidate).into()
    }

    fn chosen(decision: &Decision) -> Vec<&str> {
        let mut names: Vec<_> = decision.chosen.iter().map(|s| s.name.as_str()).collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn a_spec_says_what_a_node_must_have() {
        let image = |digest: &str, arch, gib: u64| ImageFacts {
            digest: Sha256::of(digest.as_bytes()),
            format: ImageFormat::Raw,
            arch,
            size: 1,
            virtual_size: (gib << 30) - 1,
        };
        let images = BTreeMap::from([
            (
                ImageRef::Name(name("debian")),
                image("debian", Some(Arch::Aarch64), 3),
            ),
            (ImageRef::Name(name("tools")), image("tools", None, 1)),
        ]);
        let needs = requirements(
            &spec(json!({
                "cpu": { "vcpus": 4 },
                "memory": { "mib": 1024 },
                "disks": {
                    "a": { "source": { "image": "debian" } },
                    "b": { "source": { "image": "tools" }, "size": 5, "storage": "fast" },
                    "c": { "source": "blank", "size": 7 },
                    "d": { "source": { "volume": "old" }, "storage": "slow" },
                    "e": { "source": { "image": "unknown" } },
                },
            })),
            &images,
        );
        assert_eq!(needs.arch, Some(Arch::Aarch64));
        assert_eq!(needs.capacity, capacity(4, 1024, 15));
        let storage: Vec<_> = (needs.storage.iter())
            .map(|pool| (pool.name.as_str(), pool.free.0))
            .collect();
        assert_eq!(storage, [("default", 10), ("fast", 5)]);
        let known = |text: &str| ImageRef::Digest(Sha256::of(text.as_bytes()));
        let unknown = ImageRef::Name(name("unknown"));
        assert_eq!(
            needs.images,
            [known("debian"), known("tools"), unknown].into()
        );
        assert!(needs.caps.contains(&Cap::DiskSerial));
        assert!(!needs.caps.contains(&Cap::StableMac));

        let empty = requirements(&spec(json!({ "arch": "x86_64" })), &images);
        assert_eq!(empty.arch, Some(Arch::X86_64));
        assert_eq!(empty.capacity.disk, GiB(0));
        assert!(empty.storage.is_empty());
    }

    #[test]
    fn the_spec_and_the_roster_decide_which_nodes_are_asked() {
        let lab = lab();
        let table = [
            (json!({}), vec!["attic", "cellar"]),
            (json!({ "target": { "node": "home" } }), vec!["home"]),
            (json!({ "target": { "node": "attic" } }), vec!["attic"]),
            (json!({ "target": { "node": "barn" } }), vec![]),
            (json!({ "target": { "pool": "rack" } }), vec!["attic"]),
            (json!({ "target": { "pool": "ssd" } }), vec!["cellar"]),
            (
                json!({ "require": { "nodeLabels": { "disk": "ssd" } } }),
                vec!["cellar"],
            ),
            (
                json!({ "require": { "nodeLabels": { "disk": "hdd" } } }),
                vec![],
            ),
            (json!({ "require": { "notOn": ["cellar"] } }), vec!["attic"]),
            (json!({ "require": { "arch": "aarch64" } }), vec![]),
        ];
        for (json, expected) in table {
            let decision = decide(&needs(), &placement(json.clone()), &all(), lab.roster());
            assert_eq!(chosen(&decision), expected, "{json}");
            assert_eq!(decision.chosen.len() + decision.rejected.len(), 3);
            assert!(
                decision
                    .rejected
                    .iter()
                    .all(|node| !node.reasons.is_empty())
            );
        }
        let mut arm = needs();
        arm.arch = Some(Arch::Aarch64);
        let decision = decide(&arm, &placement(json!({})), &all(), lab.roster());
        assert!(decision.chosen.is_empty());
    }

    #[test]
    fn a_node_that_lacks_something_is_rejected_with_the_reason() {
        type Bend = fn(&mut NodeAdvert);
        let table: [(Bend, &str); 7] = [
            (|a| a.free.vcpus = 1, "needs 2 vCPUs and has 1 free"),
            (
                |a| a.free.memory = MiB(2047),
                "needs 2048 MiB of memory and has 2047 free",
            ),
            (
                |a| a.free.disk = GiB(9),
                "needs 10 GiB of disk and has 9 free",
            ),
            (
                |a| a.storage[0].free = GiB(9),
                "needs 10 GiB in the storage pool default and has 9 free",
            ),
            (|a| a.storage.clear(), "has no storage pool default"),
            (
                |a| {
                    a.caps.remove(&Cap::StableMac);
                },
                "lacks abi.mac",
            ),
            (|a| a.node = node(CELLAR), "sent the offer of another node"),
        ];
        let lab = lab();
        let decide =
            |candidate| decide(&needs(), &placement(json!({})), &[candidate], lab.roster());
        for (bend, reason) in table {
            let mut offer = advert(ATTIC);
            bend(&mut offer);
            let decision = decide(Candidate {
                offer: Ok(offer),
                ..candidate(ATTIC)
            });
            assert!(decision.chosen.is_empty(), "{reason}");
            assert_eq!(decision.rejected[0].reasons, [reason]);
        }
        let silent = decide(Candidate {
            offer: Err("did not answer in time".into()),
            ..candidate(ATTIC)
        });
        assert_eq!(silent.rejected[0].reasons, ["did not answer in time"]);
        assert_eq!(decide(candidate(NOBODY)), Decision::default());

        let mut exact = advert(ATTIC);
        exact.free = needs().capacity;
        exact.storage[0].free = GiB(10);
        let exact = decide(Candidate {
            offer: Ok(exact),
            ..candidate(ATTIC)
        });
        assert_eq!(exact.chosen[0].headroom, 0);
    }

    #[test]
    fn the_better_node_comes_first() {
        type Bend = fn(&mut Candidate);
        fn offer(candidate: &mut Candidate) -> &mut NodeAdvert {
            candidate.offer.as_mut().unwrap()
        }
        let table: [(&str, Bend); 4] = [
            ("headroom", |c| offer(c).free.memory = MiB(4096)),
            ("cached", |c| offer(c).images.clear()),
            ("near", |c| c.rtt = Some(Millis(50))),
            ("history", |c| c.recent_failures = 1),
        ];
        let lab = lab();
        for (term, worsen) in table {
            for (worse, better) in [(0, "cellar"), (1, "attic")] {
                let mut candidates = [candidate(ATTIC), candidate(CELLAR)];
                for candidate in &mut candidates {
                    offer(candidate).images.insert(debian());
                }
                worsen(&mut candidates[worse]);
                let spec = placement(json!({}));
                let decision = decide(&needs(), &spec, &candidates, lab.roster());
                assert_eq!(decision.chosen[0].name.as_str(), better, "{term}");
                assert!(decision.chosen[0].total > decision.chosen[1].total);
            }
        }
    }

    #[test]
    fn every_term_of_the_score_is_explained() {
        let lab = lab();
        let mut attic = candidate(ATTIC);
        let offer = attic.offer.as_mut().unwrap();
        offer.free = capacity(6, 6144, 90);
        attic.rtt = Some(Millis(25));
        attic.recent_failures = 2;
        let scored = |strategy: &str| {
            let spec = placement(json!({ "prefer": { "strategy": strategy } }));
            let candidates = std::slice::from_ref(&attic);
            decide(&needs(), &spec, candidates, lab.roster()).chosen[0].clone()
        };
        let balanced = scored("balanced");
        // Half of the vCPUs and of the memory are left, and 80 of 100 GiB of disk.
        assert_eq!((balanced.headroom, balanced.cached), (500, 0));
        assert_eq!((balanced.near, balanced.history), (750, 500));
        assert_eq!(balanced.total, (40 * 500 + 20 * 750 + 10 * 500) / 100);
        attic.offer.as_mut().unwrap().free = capacity(8, 6144, 90);
        let spec = placement(json!({ "prefer": { "strategy": "pack" } }));
        let packed = decide(&needs(), &spec, std::slice::from_ref(&attic), lab.roster());
        assert_eq!(packed.chosen[0].headroom, 500);

        let mut diskless = needs();
        diskless.capacity.disk = GiB(0);
        diskless.storage.clear();
        let offer = attic.offer.as_mut().unwrap();
        (offer.free.memory, offer.free.disk) = (MiB(8192), GiB(0));
        let decision = decide(&diskless, &placement(json!({})), &[attic], lab.roster());
        assert_eq!(decision.chosen[0].headroom, 750);
    }

    fn some_candidate() -> impl Generator<Value = Candidate> {
        let node = prop_oneof![Just(ATTIC), Just(CELLAR), Just(HOME), Just(NOBODY)];
        let free = (any::<u32>(), any::<u64>(), any::<u64>());
        let all = (any::<u32>(), any::<u64>(), any::<u64>());
        let rest = (any::<bool>(), prop::option::of(any::<u64>()), any::<u32>());
        (node, free, all, rest).prop_map(|(n, free, all, (cached, rtt, recent_failures))| {
            let mut offer = advert(n);
            offer.free = capacity(free.0, free.1, free.2);
            offer.capacity = capacity(all.0, all.1, all.2);
            if cached {
                offer.images.insert(debian());
            }
            Candidate {
                node: offer.node,
                offer: Ok(offer),
                rtt: rtt.map(Millis),
                recent_failures,
            }
        })
    }

    proptest! {
        /// Nodes write the numbers, so any number has to be fine.
        #[test]
        fn scores_stay_in_range_for_any_advert(
            candidates in prop::collection::vec(some_candidate(), 0..5),
            pack: bool,
        ) {
            let lab = Lab::new();
            let strategy = if pack { "pack" } else { "balanced" };
            let spec = placement(json!({ "prefer": { "strategy": strategy } }));
            let decision = decide(&needs(), &spec, &candidates, lab.roster());
            for node in &decision.chosen {
                let terms = [node.total, node.headroom, node.cached, node.near, node.history];
                prop_assert!(terms.into_iter().all(|term| term <= FULL));
            }
            prop_assert!(decision.chosen.is_sorted_by_key(|node| Reverse(node.total)));
        }

        #[test]
        fn the_order_of_the_offers_does_not_matter(
            order in Just(vec![HOME, ATTIC, CELLAR]).prop_shuffle(),
            slow in 0..3usize,
        ) {
            let lab = Lab::new();
            let offers = |order: &[u8]| -> Vec<_> {
                let slow = [HOME, ATTIC, CELLAR][slow];
                order.iter().map(|n| Candidate {
                    rtt: Some(Millis(if *n == slow { 90 } else { 0 })),
                    ..candidate(*n)
                }).collect()
            };
            let spec = PlacementSpec::default();
            let sorted = decide(&needs(), &spec, &offers(&[HOME, ATTIC, CELLAR]), lab.roster());
            prop_assert_eq!(decide(&needs(), &spec, &offers(&order), lab.roster()), sorted);
        }
    }
}
