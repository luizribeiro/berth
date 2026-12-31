use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use roost_caps::{BackendId, Needs, Offer};
use roost_spec::{
    CompleteSpec, Completed, DiskSource, FieldError, ImageRef, Level, Lifetime, PlacementSpec,
    PlacementTarget, Strategy, VmSize, if_not_persistent, lifetime_within, over_limit,
};
use roost_types::{Arch, GiB, ImageFormat, MiB, Millis, Name, NodeId, SettingOrigin, Sha256};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{AdvertFacts, NodeRecord, Roster};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct Capacity {
    /// More than the CPU threads of the node if it gives them out more than once.
    pub vcpus: u32,
    pub memory: MiB,
    /// In the storage pool `default`. Every other pool is counted by itself.
    pub disk: GiB,
}

/// What a node has once, however often it is given out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct Machine {
    /// Of its CPUs, as many as its system may use.
    pub cpu_threads: u16,
    pub memory: MiB,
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Requirements {
    /// Of the backend and the host that run it.
    pub needs: Needs,
    pub(crate) image_boot: Option<Arc<Completed>>,
    pub capacity: Capacity,
    pub images: BTreeSet<ImageRef>,
    /// Disk needed in each storage pool.
    pub storage: BTreeMap<Name, GiB>,
    /// What counts against the limits of the node. A disk that nobody knows the size of here counts
    /// as nothing, and the node compares it.
    pub size: VmSize,
    /// How long the VM lives where the limits of a node keep it from staying, if nobody asked for a
    /// persistent one.
    pub(crate) otherwise: Option<Lifetime>,
}

impl Requirements {
    /// Each node cuts a default to its own limits, so only what somebody chose can be too much, or
    /// what these levels of the fleet demand.
    #[must_use]
    pub fn with_defaults(mut self, completed: &Completed, levels: &[Level<'_>]) -> Self {
        self.size = self.size.chosen(&completed.origins, levels);
        let is_default = completed.stays_by_default();
        self.otherwise = is_default.then(|| if_not_persistent(levels));
        if !self.images.is_empty() {
            self.image_boot = Some(Arc::new(completed.clone()));
        }
        self
    }

    /// A fallback that drops the network or automatic restarts should not end the quote window.
    #[must_use]
    pub fn without_fallback(&self) -> Self {
        Self {
            image_boot: None,
            ..self.clone()
        }
    }

    pub fn may_run_on(&self, placement: &PlacementSpec, record: &NodeRecord) -> bool {
        wrong_arch(&self.needs, record).is_none() && unsuitable(placement, record).is_empty()
    }

    /// What the VM takes on a node with these limits. Only a default gets smaller there, because more
    /// than that is refused.
    fn within(&self, facts: &AdvertFacts) -> Self {
        let limits = &facts.limits.vm;
        let mut own = self.clone();
        if let Some(boot) = &self.image_boot
            && let Some(fitted) = boot.for_image_host(facts.offers.iter(), None)
        {
            own.needs = fitted.spec.needs_on(facts.offers.iter());
            own.needs.arch = self.needs.arch;
        }
        own.size.lifetime = lifetime_within(self.size.lifetime, self.otherwise, limits);
        let Capacity { vcpus, memory, .. } = &mut own.capacity;
        *vcpus = (limits.vcpus).map_or(*vcpus, |most| (*vcpus).min(most.into()));
        *memory = (limits.memory_mib).map_or(*memory, |most| (*memory).min(most));
        own
    }
}

/// `images` has the facts of every image that the spec names. The size of a disk on an image that
/// is missing there counts as nothing here, and the node that knows the image checks it.
pub fn requirements(spec: &CompleteSpec, images: &BTreeMap<ImageRef, ImageFacts>) -> Requirements {
    let mut needs = spec.needs();
    let mut wanted = BTreeSet::new();
    let mut storage = BTreeMap::new();
    for disk in spec.disks.values() {
        let size = match &disk.source {
            // It has its place already, so it takes nothing new.
            DiskSource::Volume(_) => continue,
            DiskSource::Blank => disk.size,
            DiskSource::Image(image) => {
                let facts = images.get(image);
                needs.arch = needs.arch.or(facts.and_then(|facts| facts.arch));
                wanted.insert(
                    facts.map_or_else(|| image.clone(), |facts| ImageRef::Digest(facts.digest)),
                );
                disk.size.or(facts.map(ImageFacts::disk_size))
            }
        };
        let sum: &mut GiB = storage.entry(disk.storage.clone()).or_default();
        *sum = sum.saturating_add(size.unwrap_or_default());
    }

    let named = storage.values().copied().fold(GiB(0), GiB::saturating_add);
    Requirements {
        needs,
        image_boot: None,
        size: VmSize::of(spec, Some(named)),
        otherwise: None,
        capacity: Capacity {
            vcpus: spec.vcpus().into(),
            memory: spec.memory(),
            disk: (storage.get(&Name::default_storage()).copied()).unwrap_or_default(),
        },
        images: wanted,
        storage,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub node: NodeId,
    /// From its verified advert, or why there is none.
    pub facts: Result<AdvertFacts, String>,
    /// How far the node is from the requester, or from the VM that `prefer.near` names.
    pub rtt: Option<Millis>,
    /// How often the node could not be reached lately.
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
    /// The backend this node would use, when known at planning time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<BackendId>,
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
    /// Weight 10: how much of what the VM should have and can do without it gets there.
    pub wishes: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RejectedNode {
    pub node: NodeId,
    pub name: Name,
    pub reasons: Vec<String>,
    /// Those of the reasons that no time changes: what the backend or the host cannot do, and what
    /// the limits of the node do not allow.
    #[serde(default)]
    pub unsupported: Vec<FieldError>,
    /// The VM may not go there, whatever the node can do.
    #[serde(default)]
    pub excluded: bool,
}

impl Decision {
    /// Leaves only the node that has the VM already, whether or not it has room for another one.
    pub fn held_by(self, holder: &NodeRecord) -> Self {
        let (own, others): (Vec<_>, Vec<_>) =
            (self.chosen.into_iter()).partition(|scored| scored.node == holder.id);
        let mut own = own.into_iter().next().unwrap_or_else(|| ScoredNode {
            backend: None,
            node: holder.id,
            name: holder.name.clone(),
            total: 0,
            headroom: 0,
            cached: 0,
            near: 0,
            history: 0,
            wishes: 0,
        });
        // A repeated request knows the holder but the roster does not carry the VM's ABI pin.
        own.backend = None;
        let others = others.into_iter().map(|scored| RejectedNode {
            node: scored.node,
            name: scored.name,
            reasons: vec![format!("the VM is on {} already", holder.name)],
            unsupported: Vec::new(),
            excluded: false,
        });
        let mut rejected = self.rejected;
        rejected.retain(|node| node.node != holder.id);
        rejected.extend(others);
        rejected.sort_by_key(|rejected| rejected.node);
        Self {
            chosen: vec![own],
            rejected,
        }
    }

    /// What the VM asks for and no node can do. Empty if a node that is only full, or that did not
    /// answer, may still take the VM later.
    pub fn unsupported(&self) -> Vec<FieldError> {
        let mut asked = self
            .rejected
            .iter()
            .filter(|node| !node.excluded)
            .peekable();
        if !self.chosen.is_empty() || asked.peek().is_none() {
            return Vec::new();
        }
        let mut all: Vec<FieldError> = Vec::new();
        for node in asked {
            if node.unsupported.is_empty() {
                return Vec::new();
            }
            for reason in &node.unsupported {
                if !all.contains(reason) {
                    all.push(reason.clone());
                }
            }
        }
        all
    }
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
    let mut adjusted = BTreeSet::new();
    let original = &requirements.needs;
    for candidate in candidates {
        let Some(record) = roster.node(&candidate.node) else {
            continue;
        };
        let mut reasons = unsuitable(placement, record);
        let excluded = !reasons.is_empty();
        let mut unsupported: Vec<_> = wrong_arch(&requirements.needs, record)
            .into_iter()
            .collect();
        match &candidate.facts {
            Ok(facts) => {
                reasons.extend(facts.host_problem(record.arch));
                let requirements = &requirements.within(facts);
                reasons.extend(shortages(requirements, facts));
                let limits = Level::new(SettingOrigin::Node, None, Some(&facts.limits));
                let over = over_limit(&requirements.size, &[limits]);
                match facts.best_offer(&requirements.needs) {
                    Some((offer, refused)) => {
                        if unsupported.is_empty() {
                            unsupported.extend(refused.0.into_iter().map(FieldError::from));
                        }
                        if !requirements.images.is_empty()
                            && facts.offers.iter().any(|offer| {
                                offer
                                    .lacking
                                    .contains_key(AdvertFacts::IMAGE_ISOLATION_LACK)
                            })
                        {
                            unsupported.push(FieldError::unsupported(
                                "disks",
                                "image isolation is unavailable on this node",
                            ));
                        }
                        unsupported.extend(over);
                        if reasons.is_empty() && unsupported.is_empty() {
                            if requirements.needs != *original {
                                adjusted.insert(record.id);
                            }
                            let scored =
                                score(requirements, placement, candidate, facts, offer, record);
                            decision.chosen.push(scored);
                            continue;
                        }
                    }
                    None => reasons.push(AdvertFacts::NO_OFFERS.to_owned()),
                }
            }
            Err(why) => reasons.push(why.clone()),
        }
        reasons.extend(unsupported.iter().map(ToString::to_string));
        decision.rejected.push(RejectedNode {
            node: record.id,
            name: record.name.clone(),
            reasons,
            unsupported,
            excluded,
        });
    }
    decision.chosen.sort_by_key(|scored| {
        let preferred = requirements.needs.prefer_backend.as_ref();
        let fallback = preferred.is_some() && preferred != scored.backend.as_ref();
        (
            fallback,
            adjusted.contains(&scored.node),
            Reverse(scored.total),
            scored.node,
        )
    });
    decision.rejected.sort_by_key(|rejected| rejected.node);
    decision
}

/// The roster knows the architecture, also of a node that does not answer.
fn wrong_arch(needs: &Needs, record: &NodeRecord) -> Option<FieldError> {
    let arch = needs.arch.filter(|arch| *arch != record.arch)?;
    let message = format!("the node is {} and not {arch}", record.arch);
    Some(FieldError::unsupported("arch", message))
}

/// Why the VM may not go to the node, whatever the node offers.
pub fn unsuitable(placement: &PlacementSpec, record: &NodeRecord) -> Vec<String> {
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
    if let Some(arch) = require.arch.filter(|arch| *arch != record.arch) {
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
fn shortages(requirements: &Requirements, facts: &AdvertFacts) -> Vec<String> {
    let short = |what: &str, needed: u64, free: u64| {
        (needed > free).then(|| format!("needs {needed} {what} and has {free} free"))
    };
    let (needed, free) = (&requirements.capacity, &facts.free);
    let mut reasons = vec![
        short("vCPUs", needed.vcpus.into(), free.vcpus.into()),
        short("MiB of memory", needed.memory.0, free.memory.0),
    ];
    reasons.extend(requirements.storage.iter().map(
        |(pool, needed)| match facts.storage.get(pool) {
            Some(there) => {
                let what = format!("GiB in the storage pool {pool}");
                short(&what, needed.0, there.free.0)
            }
            None => Some(format!("has no storage pool {pool} that works")),
        },
    ));
    reasons.into_iter().flatten().collect()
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
    facts: &AdvertFacts,
    offer: &Offer,
    record: &NodeRecord,
) -> ScoredNode {
    let (needed, free, all) = (&requirements.capacity, &facts.free, &facts.capacity);
    // Nobody says how large the other pools are, so all are measured by the size of the default one.
    let pools = requirements.storage.iter().map(|(pool, needed)| {
        let there = facts.storage.get(pool).copied().unwrap_or_default();
        (needed.0, there.free.0, all.disk.0)
    });
    let taken: [(u64, u64, u64); 2] = [
        (needed.vcpus.into(), free.vcpus.into(), all.vcpus.into()),
        (needed.memory.0, free.memory.0, all.memory.0),
    ];
    // A full pool says nothing about a VM that needs nothing there.
    let left = (taken.into_iter().chain(pools))
        .filter(|(needed, ..)| *needed > 0)
        .map(|(needed, free, all)| per_mille(free - needed, all))
        .min()
        .unwrap_or(FULL);
    let headroom = match placement.prefer.strategy {
        Strategy::Balanced => left,
        Strategy::Pack => FULL - left,
    };

    let images = &requirements.images;
    let held = images
        .iter()
        .filter(|image| matches!(image, ImageRef::Digest(digest) if facts.images.contains(digest)));
    let cached = match images.len() {
        0 => FULL,
        all => per_mille(held.count() as u64, all as u64),
    };
    let near = (candidate.rtt).map_or(0, |rtt| FULL - per_mille(rtt.0, 100));
    let history = FULL.saturating_sub(candidate.recent_failures.saturating_mul(250));
    let wanted = &requirements.needs.wishes;
    let granted = offer.grant(&requirements.needs);
    let granted = granted.iter().filter(|cap| wanted.contains_key(cap));
    let wishes = match wanted.len() {
        0 => FULL,
        all => per_mille(granted.count() as u64, all as u64),
    };
    let total = 40 * headroom + 30 * cached + 20 * near + 10 * history + 10 * wishes;
    ScoredNode {
        backend: Some(offer.backend.clone()),
        node: record.id,
        name: record.name.clone(),
        total: total / 110,
        headroom,
        cached,
        near,
        history,
        wishes,
    }
}

#[cfg(test)]
mod tests {
    use proptest::{
        prelude::{Just, any, prop, prop_assert, prop_assert_eq, prop_oneof, proptest},
        strategy::Strategy as Generator,
    };
    use roost_caps::Cap;
    use roost_spec::{Asker, VmSpec, code, resolve};
    use roost_types::{SettingLimits, VmDefaults};
    use serde_json::json;

    use super::*;
    use crate::{
        PoolFacts, RosterOp,
        testing::{self, ATTIC, CELLAR, HOME, Lab, NOBODY, capacity, facts, name, node, pool},
    };

    fn candidate(n: u8) -> Candidate {
        Candidate {
            node: node(n),
            facts: Ok(facts()),
            rtt: Some(Millis(0)),
            recent_failures: 0,
        }
    }

    fn spec(json: serde_json::Value) -> CompleteSpec {
        CompleteSpec::built_in(serde_json::from_value(json).unwrap())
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
                managed_by: None,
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
                "nics": {},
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
        assert_eq!(needs.needs.arch, Some(Arch::Aarch64));
        assert_eq!(needs.capacity, capacity(4, 1024, 10));
        let storage: Vec<_> = (needs.storage.iter())
            .map(|(pool, needed)| (pool.as_str(), needed.0))
            .collect();
        assert_eq!(storage, [("default", 10), ("fast", 5)]);
        let known = |text: &str| ImageRef::Digest(Sha256::of(text.as_bytes()));
        let unknown = ImageRef::Name(name("unknown"));
        assert_eq!(
            needs.images,
            [known("debian"), known("tools"), unknown].into()
        );

        let empty = requirements(&spec(json!({ "arch": "x86_64" })), &images);
        assert_eq!(empty.needs.arch, Some(Arch::X86_64));
        assert_eq!(empty.capacity.disk, GiB(0));
        assert!(empty.storage.is_empty());
    }

    #[test]
    fn an_image_needs_an_independent_disk_only_on_a_backend_without_overlays() {
        let overlays = testing::offer();
        let mut raw = testing::offer();
        raw.backend = "raw".parse().unwrap();
        raw.caps.remove(&Cap::DiskOverlay);
        let offers = [overlays, raw];
        for (backend, needed, other) in [
            ("test", Cap::DiskOverlay, Cap::DiskMaterialize),
            ("raw", Cap::DiskMaterialize, Cap::DiskOverlay),
        ] {
            let vm = spec(json!({
                "disks": { "root": { "source": { "image": "debian" } } },
                "placement": { "require": { "backend": backend } },
            }));
            let needs = vm.needs_on(offers.iter());
            assert_eq!(needs.caps[&needed], "disks.root.source");
            assert!(!needs.caps.contains_key(&other), "{backend}");
        }
    }

    #[test]
    fn only_implicit_image_boot_choices_can_adapt_to_a_node() {
        let lab = lab();
        let mut raw = candidate(ATTIC);
        let offer = &mut raw.facts.as_mut().unwrap().offers[0];
        for cap in [Cap::DiskOverlay, Cap::ReachLan, Cap::GuestShutdownEvent] {
            offer.caps.remove(&cap);
        }
        let only = [raw];
        let fits = |mut asked: serde_json::Value| {
            asked["disks"]["root"] = json!({"source":{"image":"debian"}});
            let spec = serde_json::from_value(asked).unwrap();
            let completed = resolve(&spec, Asker::Person, &[]).unwrap();
            let required =
                requirements(&completed.spec, &BTreeMap::new()).with_defaults(&completed, &[]);
            !decide(&required, &completed.spec.placement, &only, lab.roster())
                .chosen
                .is_empty()
        };
        assert!(fits(json!({})));
        assert!(fits(json!({"disks":{"data":{"source":{"volume":"data"}}}})));
        assert!(fits(json!({"nics":{}, "runStrategy":"manual"})));
        assert!(!fits(json!({"nics":{"lan":{}}})));
        assert!(!fits(json!({"runStrategy":"rerunOnFailure"})));
        assert!(!fits(
            json!({"placement":{"require":{"capabilities":["disk.overlay"]}}})
        ));
    }

    #[test]
    fn a_nearby_offline_node_waits_for_a_node_that_can_honor_the_defaults() {
        let lab = lab();
        let spec = serde_json::from_value(json!({
            "disks":{"root":{"source":{"image":"debian"}}}
        }))
        .unwrap();
        let vm = resolve(&spec, Asker::Person, &[]).unwrap();
        let required = requirements(&vm.spec, &BTreeMap::new()).with_defaults(&vm, &[]);
        let mut local = candidate(ATTIC);
        local.rtt = Some(Millis(0));
        let offers = &mut local.facts.as_mut().unwrap().offers;
        let mut incompatible = offers[0].clone();
        incompatible.caps.remove(&Cap::DiskSerial);
        for cap in [Cap::DiskOverlay, Cap::StableMac, Cap::GuestShutdownEvent] {
            offers[0].caps.remove(&cap);
        }
        offers.push(incompatible);
        let judge = |req: &Requirements, nodes: &[Candidate]| {
            decide(req, &vm.spec.placement, nodes, lab.roster())
        };
        assert!(
            judge(&required.without_fallback(), std::slice::from_ref(&local))
                .chosen
                .is_empty()
        );
        let mut remote = candidate(CELLAR);
        remote.rtt = Some(Millis(500));
        let choice = judge(&required, &[local, remote]);
        assert_eq!(chosen(&choice), ["attic", "cellar"]);
        assert_eq!(choice.chosen[0].node, node(CELLAR));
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
        arm.needs.arch = Some(Arch::Aarch64);
        let decision = decide(&arm, &placement(json!({})), &all(), lab.roster());
        assert!(decision.chosen.is_empty());
    }

    #[test]
    fn a_changed_host_architecture_requires_rejoining_even_when_a_guest_offer_matches() {
        let lab = lab();
        let mut changed = candidate(ATTIC);
        changed.facts.as_mut().unwrap().host_arch = Some(Arch::Aarch64);
        let decision = decide(&needs(), &placement(json!({})), &[changed], lab.roster());
        assert!(decision.chosen.is_empty());
        assert!(
            decision.rejected[0]
                .reasons
                .iter()
                .any(|why| why.contains("joined as x86_64"))
        );
    }

    #[test]
    fn known_unavailable_image_isolation_excludes_only_fresh_image_placement() {
        let lab = lab();
        let mut unready = candidate(ATTIC);
        for offer in &mut unready.facts.as_mut().unwrap().offers {
            offer.lacking.insert(
                AdvertFacts::IMAGE_ISOLATION_LACK.into(),
                "unavailable".into(),
            );
        }
        let candidates = [unready, candidate(CELLAR)];
        let place = placement(json!({}));
        let fresh = decide(&needs(), &place, &candidates, lab.roster());
        assert_eq!(chosen(&fresh), ["cellar"]);
        assert!(
            fresh.rejected[0]
                .reasons
                .iter()
                .any(|reason| reason.contains("image isolation is unavailable"))
        );

        let attached = requirements(
            &spec(json!({
                "disks": { "root": { "source": { "volume": "kept" } } },
                "placement": { "require": { "capabilities": ["disk.overlay"] } },
            })),
            &BTreeMap::new(),
        );
        let existing = decide(&attached, &place, &candidates, lab.roster());
        assert_eq!(chosen(&existing), ["attic", "cellar"]);
    }

    #[test]
    fn whatever_a_node_claims_the_roster_keeps_vms_away() {
        let lab = lab();
        let mut boastful = candidate(HOME);
        boastful.facts = Ok(AdvertFacts {
            capacity: capacity(1024, 1 << 30, 1 << 30),
            free: capacity(1024, 1 << 30, 1 << 30),
            storage: pool(1 << 30),
            images: [debian()].into(),
            ..facts()
        });
        let all = [boastful, candidate(ATTIC), candidate(CELLAR)];
        for (json, expected) in [
            (json!({}), vec!["attic", "cellar"]),
            (json!({ "target": { "pool": "rack" } }), vec!["attic"]),
            (json!({ "require": { "notOn": ["attic"] } }), vec!["cellar"]),
        ] {
            let decision = decide(&needs(), &placement(json.clone()), &all, lab.roster());
            assert_eq!(chosen(&decision), expected, "{json}");
        }
    }

    #[test]
    fn a_node_that_lacks_something_is_rejected_with_the_reason() {
        type Bend = fn(&mut AdvertFacts);
        let table: [(Bend, &str); 6] = [
            (|a| a.free.vcpus = 1, "needs 2 vCPUs and has 1 free"),
            (
                |a| a.free.memory = MiB(2047),
                "needs 2048 MiB of memory and has 2047 free",
            ),
            (
                |a| a.storage = pool(9),
                "needs 10 GiB in the storage pool default and has 9 free",
            ),
            (
                |a| a.storage.clear(),
                "has no storage pool default that works",
            ),
            (
                |a| {
                    a.offers[0].caps.remove(&Cap::StableMac);
                },
                "nics.lan: the backend test cannot give a guest a MAC address that stays the same",
            ),
            (
                |a| a.offers.clear(),
                "offers nothing that this release of roost can read",
            ),
        ];
        let lab = lab();
        let decide =
            |candidate| decide(&needs(), &placement(json!({})), &[candidate], lab.roster());
        for (bend, reason) in table {
            let mut facts = facts();
            bend(&mut facts);
            let decision = decide(Candidate {
                facts: Ok(facts),
                ..candidate(ATTIC)
            });
            assert!(decision.chosen.is_empty(), "{reason}");
            assert_eq!(decision.rejected[0].reasons, [reason]);
        }
        let silent = decide(Candidate {
            facts: Err("did not answer in time".into()),
            ..candidate(ATTIC)
        });
        assert_eq!(silent.rejected[0].reasons, ["did not answer in time"]);
        assert_eq!(decide(candidate(NOBODY)), Decision::default());

        let exact = AdvertFacts {
            free: needs().capacity,
            storage: pool(10),
            ..facts()
        };
        let exact = decide(Candidate {
            facts: Ok(exact),
            ..candidate(ATTIC)
        });
        assert_eq!(exact.chosen[0].headroom, 0);
    }

    /// Only so many nodes are asked, so those that would refuse must not come first.
    #[test]
    fn a_node_gets_no_vm_beyond_its_own_limits() {
        let lab = lab();
        let decide_with = |asked: serde_json::Value, limits: serde_json::Value, free: u64| {
            let asked = serde_json::from_value(asked).unwrap();
            let completed = resolve(&asked, Asker::Person, &[]).unwrap();
            let needs = requirements(&completed.spec, &BTreeMap::new());
            let mut strict = candidate(ATTIC);
            let facts = strict.facts.as_mut().unwrap();
            facts.limits = serde_json::from_value(limits).unwrap();
            facts.free.memory = MiB(free);
            let candidates = [strict, candidate(CELLAR)];
            let needs = needs.with_defaults(&completed, &[]);
            decide(&needs, &placement(json!({})), &candidates, lab.roster())
        };
        let decide = |asked, limits| decide_with(asked, limits, 8192);
        let disk = json!({ "source": "blank", "size": 10 });
        for (asked, limit, path) in [
            (
                json!({ "cpu": { "vcpus": 2 } }),
                json!({ "vcpus": 1 }),
                "cpu.vcpus",
            ),
            (
                json!({ "memory": { "mib": 1024 } }),
                json!({ "memoryMib": 512 }),
                "memory.mib",
            ),
            (
                json!({ "disks": { "root": disk, "data": disk } }),
                json!({ "diskGib": 19 }),
                "disks",
            ),
            (
                json!({ "persistent": true }),
                json!({ "ttlSeconds": 60 }),
                "ttlSeconds",
            ),
            (json!({}), json!({ "ttlSeconds": 60 }), "deleteAfterSeconds"),
            (
                json!({ "persistent": true }),
                json!({ "persistent": false, "deleteAfterSeconds": 60 }),
                "persistent",
            ),
            (
                json!({}),
                json!({ "persistent": false, "ttlSeconds": 60 }),
                "deleteAfterSeconds",
            ),
            (
                json!({ "deleteAfterSeconds": 61 }),
                json!({ "deleteAfterSeconds": 60 }),
                "deleteAfterSeconds",
            ),
            // What somebody chose is not cut.
            (
                json!({ "deleteAfterSeconds": 61 }),
                json!({ "deleteAfterSeconds": 100, "ttlSeconds": 60 }),
                "deleteAfterSeconds",
            ),
            (
                json!({ "idleTimeoutSeconds": 601 }),
                json!({ "idleTimeoutSeconds": 600 }),
                "idleTimeoutSeconds",
            ),
            (
                json!({ "agent": { "install": "on" } }),
                json!({ "install": ["off"] }),
                "agent.install",
            ),
        ] {
            let of = if path == "agent.install" {
                "agent"
            } else {
                "vm"
            };
            let decision = decide(asked, json!({ of: limit }));
            assert_eq!(chosen(&decision), ["cellar"], "{path}");
            let reason = &decision.rejected[0].unsupported[0];
            assert_eq!((&*reason.path, &*reason.code), (path, code::OVER_LIMIT));
            assert!(reason.message.contains("limits of the node"), "{reason}");
        }
        // The node cuts what nobody asked for, and fills in its limits.
        let little = json!({
            "vm": {
                "vcpus": 1, "memoryMib": 128, "diskGib": 1, "persistent": false,
                "idleTimeoutSeconds": 300, "keepStoppedSeconds": 0, "deleteAfterSeconds": 100,
                "ttlSeconds": 60,
            },
            "agent": { "install": ["off"] },
        });
        for asked in [json!({}), json!({ "persistent": false })] {
            assert_eq!(
                chosen(&decide_with(asked, little.clone(), 128)),
                ["attic", "cellar"]
            );
        }
    }

    /// Otherwise a node is left out that would take the VM, or asked although it refuses.
    #[test]
    fn a_node_is_chosen_only_if_it_would_let_the_vm_live_that_long() {
        let mut of_nodes = vec![json!({})];
        for (limit, values) in [
            ("persistent", vec![json!(false)]),
            ("deleteAfterSeconds", vec![json!(60), json!(100)]),
            ("ttlSeconds", vec![json!(60), json!(100)]),
            ("idleTimeoutSeconds", vec![json!(600)]),
        ] {
            for others in of_nodes.clone() {
                for value in &values {
                    let mut more = others.clone();
                    more[limit] = value.clone();
                    of_nodes.push(more);
                }
            }
        }
        let limits: Vec<SettingLimits> = (of_nodes.iter())
            .map(|vm| serde_json::from_value(json!({ "vm": vm })).unwrap())
            .collect();
        let goes = json!({ "persistent": false, "idleTimeoutSeconds": 900 });
        let goes: VmDefaults = serde_json::from_value(goes).unwrap();
        let stays = VmDefaults {
            persistent: Some(true),
            ..VmDefaults::default()
        };
        let askers = [
            (Asker::Person, VmDefaults::default()),
            (Asker::Person, stays),
            (Asker::Person, goes),
            (Asker::Manager, goes),
        ];
        let lab = lab();
        let mut compared = [0, 0];
        for asked in [
            json!({}),
            json!({ "persistent": true }),
            json!({ "persistent": false }),
            json!({ "ttlSeconds": 70 }),
            json!({ "deleteAfterSeconds": 3600 }),
            json!({ "deleteAfterSeconds": 70 }),
            json!({ "idleTimeoutSeconds": 900 }),
        ] {
            let asked: VmSpec = serde_json::from_value(asked).unwrap();
            // Those of the fleet come from the same list.
            let of_fleet = limits.iter();
            for (of_fleet, (asker, defaults)) in
                of_fleet.flat_map(|limits| askers.iter().map(move |asker| (limits, asker)))
            {
                let fleet = Level::new(SettingOrigin::Fleet, Some(defaults), Some(of_fleet));
                let Ok(completed) = resolve(&asked, *asker, &[fleet]) else {
                    continue;
                };
                let needs = requirements(&completed.spec, &BTreeMap::new());
                let needs = needs.with_defaults(&completed, &[fleet]);
                for of_node in &limits {
                    let node = Level::new(SettingOrigin::Node, None, Some(of_node));
                    let takes = resolve(&asked, *asker, &[node, fleet]).is_ok();
                    let mut attic = candidate(ATTIC);
                    attic.facts.as_mut().unwrap().limits = of_node.clone();
                    let decision = decide(&needs, &placement(json!({})), &[attic], lab.roster());
                    let is_chosen = !decision.chosen.is_empty();
                    let (fleet, node) = (&of_fleet.vm, &of_node.vm);
                    assert_eq!(
                        is_chosen, takes,
                        "{asker:?}: {asked:?} under {fleet:?} and {node:?}"
                    );
                    compared[usize::from(takes)] += 1;
                }
            }
        }
        assert!(compared.iter().all(|count| *count > 100), "{compared:?}");
    }

    #[test]
    fn a_node_gets_no_vm_if_its_limits_contradict_the_fleet() {
        let only = |install: &str| -> SettingLimits {
            serde_json::from_value(json!({ "agent": { "install": [install] } })).unwrap()
        };
        let lab = lab();
        for (of_fleet, expected) in [("on", &["cellar"][..]), ("off", &["attic", "cellar"])] {
            let of_fleet = only(of_fleet);
            let levels = [Level::new(SettingOrigin::Fleet, None, Some(&of_fleet))];
            let completed = resolve(&VmSpec::default(), Asker::Person, &levels).unwrap();
            let needs = requirements(&completed.spec, &BTreeMap::new());
            let needs = needs.with_defaults(&completed, &levels);
            let mut strict = candidate(ATTIC);
            strict.facts.as_mut().unwrap().limits = only("off");
            let candidates = [strict, candidate(CELLAR)];
            let decision = decide(&needs, &placement(json!({})), &candidates, lab.roster());
            assert_eq!(chosen(&decision), expected);
        }
    }

    #[test]
    fn each_disk_needs_space_in_its_own_pool_only() {
        let disk = |pool: &str| json!({ "source": "blank", "size": 60, "storage": pool });
        let two = json!({ "disks": { "root": disk("default"), "data": disk("fast") } });
        let two = requirements(&spec(two), &BTreeMap::new());
        let lab = lab();
        let on = |default: u64, fast: u64| {
            let mut candidate = candidate(ATTIC);
            let facts = candidate.facts.as_mut().unwrap();
            facts.free.disk = GiB(default);
            facts.storage = [("default", default), ("fast", fast)]
                .map(|(pool, free)| (name(pool), PoolFacts { free: GiB(free) }))
                .into();
            decide(&two, &placement(json!({})), &[candidate], lab.roster())
        };
        assert_eq!(on(100, 100).chosen[0].headroom, 400);
        assert_eq!(on(100, 80).chosen[0].headroom, 200);
        for (full, reason) in [
            (
                on(59, 4000),
                "needs 60 GiB in the storage pool default and has 59 free",
            ),
            (
                on(4000, 59),
                "needs 60 GiB in the storage pool fast and has 59 free",
            ),
        ] {
            assert_eq!(full.rejected[0].reasons, [reason]);
        }
    }

    #[test]
    fn what_no_node_can_do_is_not_a_lack_of_space() {
        type Bend = fn(&mut Candidate);
        let lab = lab();
        let decide = |bends: [Bend; 2]| {
            let mut candidates = [candidate(ATTIC), candidate(CELLAR)];
            for (candidate, bend) in candidates.iter_mut().zip(bends) {
                bend(candidate);
            }
            // The home node takes only VMs that name it, so it does not count.
            let candidates = [&candidates[..], &[candidate(HOME)]].concat();
            let decision = decide(&needs(), &placement(json!({})), &candidates, lab.roster());
            let fields = decision.unsupported().into_iter();
            fields.map(|field| field.path).collect::<Vec<_>>()
        };
        let unable: Bend = |candidate| {
            let facts = candidate.facts.as_mut().unwrap();
            facts.offers[0].caps.remove(&Cap::StableMac);
        };
        let full: Bend = |candidate| candidate.facts.as_mut().unwrap().free.vcpus = 0;
        let silent: Bend = |candidate| candidate.facts = Err("no answer".into());
        assert_eq!(decide([unable, unable]), ["nics.lan"]);
        for later in [full, silent, |_| {}] {
            assert_eq!(decide([unable, later]), [""; 0]);
        }
    }

    #[test]
    fn a_node_without_an_offer_that_anybody_can_read_may_have_one_later() {
        let lab = lab();
        let mut candidate = candidate(ATTIC);
        candidate.facts.as_mut().unwrap().offers.clear();
        let decision = decide(&needs(), &placement(json!({})), &[candidate], lab.roster());
        assert!(decision.chosen.is_empty());
        assert_eq!(decision.unsupported(), []);
    }

    #[test]
    fn a_retry_cannot_infer_the_existing_backend_from_the_current_offers() {
        let lab = lab();
        let decision = decide(&needs(), &PlacementSpec::default(), &all(), lab.roster());
        let first = &decision.chosen[0];
        assert!(first.backend.is_some());
        let holder = lab.roster().node(&first.node).unwrap();
        let held = decision.held_by(holder);
        assert_eq!(held.chosen[0].backend, None);
    }

    #[test]
    fn require_filters_backends_and_prefer_preserves_fallback_nodes() {
        let lab = lab();
        let mut candidates = [candidate(ATTIC), candidate(CELLAR)];
        let mut other = testing::offer();
        other.backend = "alternative".parse().unwrap();
        candidates[1]
            .facts
            .as_mut()
            .unwrap()
            .offers
            .push(other.clone());
        candidates[1].recent_failures = 4;
        let plan = |rule: serde_json::Value| {
            let vm = spec(json!({"placement":rule}));
            decide(
                &requirements(&vm, &BTreeMap::new()),
                &vm.placement,
                &candidates,
                lab.roster(),
            )
        };
        let preferred = plan(json!({"prefer":{"backend":"alternative"}}));
        assert_eq!(preferred.chosen.len(), 2);
        assert_eq!(preferred.chosen[0].node, node(CELLAR));
        assert_eq!(preferred.chosen[0].backend, Some(other.backend));
        let strict = plan(json!({"require":{"backend":"alternative"}}));
        assert_eq!(chosen(&strict), ["cellar"]);
        assert_eq!(
            strict.rejected[0].unsupported[0].path,
            "placement.require.backend"
        );
        let missing = plan(json!({"require":{"backend":"absent"}}));
        assert!(missing.chosen.is_empty());
        assert!(missing.unsupported()[0].message.contains("absent"));
        let mut old = serde_json::to_value(&strict.chosen[0]).unwrap();
        old.as_object_mut().unwrap().remove("backend");
        assert_eq!(
            serde_json::from_value::<ScoredNode>(old).unwrap().backend,
            None
        );
    }

    #[test]
    fn one_backend_of_a_node_that_can_run_the_vm_is_enough() {
        let lab = lab();
        let decide = |offers: Vec<Offer>| {
            let mut candidate = candidate(ATTIC);
            candidate.facts.as_mut().unwrap().offers = offers;
            decide(&needs(), &placement(json!({})), &[candidate], lab.roster())
        };
        let without = |caps: &[Cap]| {
            let mut offer = testing::offer();
            offer.caps.retain(|cap| !caps.contains(cap));
            offer
        };
        let (poor, poorer) = (
            without(&[Cap::StableMac]),
            without(&[Cap::StableMac, Cap::DiskSerial]),
        );
        let wishless = without(&[Cap::VmGenId]);
        assert_eq!(decide(vec![poor.clone()]).chosen, []);
        let decision = decide(vec![poorer.clone(), wishless.clone(), poor.clone()]);
        assert_eq!(decision.chosen[0].wishes, 750);
        let decision = decide(vec![wishless, testing::offer()]);
        assert_eq!(decision.chosen[0].wishes, 1000);
        // One that cannot run any VM says nothing about this one.
        let dead = Offer {
            blocked: vec!["/dev/kvm is missing".into()],
            ..testing::offer()
        };
        for (offers, expected) in [
            (vec![dead.clone(), poorer.clone(), poor], vec!["nics.lan"]),
            (vec![dead, poorer], vec!["nics.lan", "disks.root"]),
        ] {
            let fields = decide(offers).unsupported();
            let paths: Vec<_> = fields.iter().map(|field| field.path.as_str()).collect();
            assert_eq!(paths, expected);
        }
    }

    #[test]
    fn the_better_node_comes_first() {
        type Bend = fn(&mut Candidate);
        fn facts(candidate: &mut Candidate) -> &mut AdvertFacts {
            candidate.facts.as_mut().unwrap()
        }
        let table: [(&str, Bend); 5] = [
            ("headroom", |c| facts(c).free.memory = MiB(4096)),
            ("cached", |c| facts(c).images.clear()),
            ("near", |c| c.rtt = Some(Millis(50))),
            ("history", |c| c.recent_failures = 1),
            ("wishes", |c| {
                facts(c).offers[0].caps.remove(&Cap::VmGenId);
            }),
        ];
        let lab = lab();
        for (term, worsen) in table {
            for (worse, better) in [(0, "cellar"), (1, "attic")] {
                let mut candidates = [candidate(ATTIC), candidate(CELLAR)];
                for candidate in &mut candidates {
                    facts(candidate).images.insert(debian());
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
        let facts = attic.facts.as_mut().unwrap();
        facts.free = capacity(6, 6144, 90);
        facts.storage = pool(90);
        facts.offers[0].caps.remove(&Cap::VmGenId);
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
        // Three of four.
        assert_eq!(balanced.wishes, 750);
        let total = 40 * 500 + 20 * 750 + 10 * 500 + 10 * 750;
        assert_eq!(balanced.total, total / 110);
        attic.facts.as_mut().unwrap().free = capacity(8, 6144, 90);
        let spec = placement(json!({ "prefer": { "strategy": "pack" } }));
        let packed = decide(&needs(), &spec, std::slice::from_ref(&attic), lab.roster());
        assert_eq!(packed.chosen[0].headroom, 500);

        let mut diskless = needs();
        diskless.capacity.disk = GiB(0);
        diskless.storage.clear();
        let facts = attic.facts.as_mut().unwrap();
        (facts.free, facts.storage) = (capacity(8, 8192, 0), pool(0));
        let decision = decide(&diskless, &placement(json!({})), &[attic], lab.roster());
        assert_eq!(decision.chosen[0].headroom, 750);
    }

    fn some_candidate() -> impl Generator<Value = Candidate> {
        let key = prop_oneof![Just(ATTIC), Just(CELLAR), Just(HOME), Just(NOBODY)];
        let free = (any::<u32>(), any::<u64>(), any::<u64>());
        let all = (any::<u32>(), any::<u64>(), any::<u64>());
        let rest = (any::<bool>(), prop::option::of(any::<u64>()), any::<u32>());
        (key, free, all, rest).prop_map(|(n, free, all, (cached, rtt, recent_failures))| {
            let mut facts = AdvertFacts {
                free: capacity(free.0, free.1, free.2),
                capacity: capacity(all.0, all.1, all.2),
                storage: pool(free.2),
                ..facts()
            };
            if cached {
                facts.images.insert(debian());
            }
            Candidate {
                node: node(n),
                facts: Ok(facts),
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
                let terms = [node.headroom, node.cached, node.near, node.history, node.wishes];
                prop_assert!(terms.into_iter().chain([node.total]).all(|term| term <= FULL));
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
