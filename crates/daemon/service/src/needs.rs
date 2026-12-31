use std::collections::{BTreeMap, BTreeSet};

use roost_api::{CreateVm, Problem, ProblemCode, SpecUse};
use roost_auth::{Demand, Nodes, ScopePath, Target};
use roost_spec::{
    CompleteSpec, DiskSource, DiskSpec, FieldError, ImageRef, NicSpec, PlacementPrefer,
    PlacementRequire, PlacementSpec, PlacementTarget, VmSpec, code,
};
use roost_types::{GiB, Name, NodeId, Reach, Sha256, VolumeRef};

/// Everything that decides what a create needs.
#[derive(Clone, Debug)]
pub struct Ask<'a> {
    /// What the client signed.
    pub create: &'a CreateVm,
    /// What that means here.
    pub spec: &'a CompleteSpec,
    /// The node that decides.
    pub me: NodeId,
    pub nodes: &'a Nodes,
    /// The nodes that may run the VM.
    pub candidates: &'a [NodeId],
    /// The virtual size of each image, for disks that do not give one.
    pub image_sizes: &'a BTreeMap<ImageRef, GiB>,
    /// The volumes that exist here, by name in the VM's project.
    pub volumes: &'a BTreeMap<Name, Target>,
}

/// Where the VM of a spec is to run.
#[derive(Clone, Copy, Debug)]
pub struct Place<'a> {
    pub project: &'a Name,
    pub node: NodeId,
    pub nodes: &'a Nodes,
}

/// What `authorize` has to check for a create, besides `vm.create` in the project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Needs {
    /// Compared with the ceilings of a grant when a guest asks.
    pub demand: Demand,
    pub uses: SpecTargets,
}

/// What a spec names, in its order. Nobody else can make one, and so leave out a part by accident.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpecTargets(Vec<(SpecUse, Target)>);

impl SpecTargets {
    /// For a move. A VM with a volume cannot move, but the pool of that disk is asked for all the
    /// same, so whoever may not use it hears that first. A new VM uses a volume where it is.
    pub fn moved(spec: &CompleteSpec, to: Place<'_>) -> Self {
        Self::of(spec, to, &BTreeMap::new(), &[], true)
    }

    /// All of it, whoever asks. [`Named::includes`](roost_api::Named::includes) decides what a rule
    /// takes.
    fn of(
        spec: &CompleteSpec,
        at: Place<'_>,
        volumes: &BTreeMap<Name, Target>,
        candidates: &[NodeId],
        pools_of_volumes: bool,
    ) -> Self {
        // Without `..`, here and below, so that somebody decides whether a new field names an object.
        let VmSpec {
            disks,
            placement:
                PlacementSpec {
                    target,
                    // These only say which of the nodes.
                    require:
                        PlacementRequire {
                            backend: _,
                            arch: _,
                            node_labels: _,
                            not_on: _,
                            capabilities: _,
                        },
                    prefer:
                        PlacementPrefer {
                            backend: _,
                            // Counts only for a caller that may see that VM.
                            near: _,
                            strategy: _,
                        },
                },
            arch: _,
            memory: _,
            firmware: _,
            cloud_init: _,
            agent: _,
            run_strategy: _,
            stop: _,
            autostart: _,
            idle_timeout_seconds: _,
            keep_stopped_seconds: _,
            delete_after_seconds: _,
            protected: _,
            delegate: _,
            // Asked for below, where they have a value.
            cpu: _,
            nics: _,
            // Asked for below, all three as the lifetime.
            persistent: _,
            ttl_seconds: _,
            on_expire: _,
        } = &**spec;
        let mut all = Vec::new();
        let (mut images, mut pools) = (BTreeSet::new(), BTreeSet::new());
        for disk in disks.values() {
            let DiskSpec {
                source,
                storage,
                size: _,
                read_only: _,
                boot_order: _,
            } = disk;
            match source {
                DiskSource::Volume(volume) => {
                    let target = volumes.get(volume).cloned().unwrap_or_else(|| {
                        let volume = VolumeRef::Name(volume.clone());
                        Target::new_volume(volume, at.node, at.project.clone())
                    });
                    all.push((SpecUse::Volume, target));
                    if !pools_of_volumes {
                        continue;
                    }
                }
                DiskSource::Blank => {}
                DiskSource::Image(ImageRef::Name(image)) => {
                    images.insert(image.clone());
                }
                DiskSource::Image(ImageRef::Digest(_)) => {
                    all.push((SpecUse::AnyImage, any_image(at.node)));
                }
            }
            pools.insert(storage.clone());
        }
        let images = images.into_iter();
        all.extend(images.map(|image| (SpecUse::Image, Target::image(image, at.node))));
        let pool = |pool| Target::storage(pool, at.node, at.nodes);
        all.extend(pools.into_iter().map(|name| (SpecUse::Pool, pool(name))));

        let network = || Target::network(at.project.clone(), at.node);
        if !spec.nics().is_empty() {
            all.push((SpecUse::Network, network()));
        }
        let reaches_all = spec.nics().values().any(|nic| {
            let NicSpec {
                network: _,
                mac: _,
                reach,
                forwards: _,
            } = nic;
            *reach == Some(Reach::All)
        });
        // `all` opens services of the host to a guest, which is no smaller matter than a port of the guest
        // that is open to everybody.
        if exposes(spec) || reaches_all {
            all.push((SpecUse::OpenNetwork, network()));
        }
        if spec.nested() {
            let vm = Target::new_vm(at.project.clone(), at.node);
            all.push((SpecUse::Nested, vm));
        }
        if !spec.lifetime().is_ephemeral() {
            let vm = Target::new_vm(at.project.clone(), at.node);
            all.push((SpecUse::Persistent, vm));
        }
        if *target != PlacementTarget::Auto {
            let nodes = candidates.iter();
            all.extend(nodes.map(|node| (SpecUse::Node, Target::node(*node, at.nodes))));
        }
        Self(all)
    }

    /// For a request that may have made its VM already. Only for whoever finds the VM or asks a node to
    /// make it, because that node asks for `vm.persist` itself.
    #[must_use]
    pub fn if_made(mut self) -> Self {
        self.0.retain(|(what, _)| *what != SpecUse::Persistent);
        self
    }

    /// For a request that leaves the spec of a VM as it is.
    pub const fn nothing_named() -> Self {
        Self(Vec::new())
    }

    pub fn iter(&self) -> impl Iterator<Item = &(SpecUse, Target)> {
        self.0.iter()
    }
}

impl Needs {
    /// Fails if an image that the spec names has no pin, or if the size of an image is not known.
    /// That `NotFound` must not reach a caller that may not read the image.
    pub fn of(ask: &Ask<'_>) -> Result<Self, Problem> {
        // Without `..`, so that somebody decides whether a new field names an object.
        let CreateVm {
            project,
            pins,
            id: _,
            name: _,
            labels: _,
            // As it was before it was complete.
            spec: _,
        } = ask.create;
        let spec = ask.spec;
        let mut images = BTreeMap::new();
        let mut storage = BTreeSet::new();
        let mut disk = GiB(0);

        for (name, wanted) in &spec.disks {
            let size = match &wanted.source {
                // It has its size already, so it takes nothing new.
                DiskSource::Volume(_) => continue,
                DiskSource::Blank => wanted.size,
                DiskSource::Image(image) => {
                    if let ImageRef::Name(image) = image {
                        let pin = pins.get(image);
                        let pin = pin.ok_or_else(|| unpinned(name, image))?;
                        images.insert(image.clone(), *pin);
                    }
                    wanted.size.or_else(|| ask.image_sizes.get(image).copied())
                }
            };
            let size = size.ok_or_else(|| {
                Problem::new(
                    ProblemCode::NotFound,
                    format!("the image of the disk {name} is not known here"),
                )
            })?;
            disk = GiB(disk.0.saturating_add(size.0));
            storage.insert(wanted.storage.clone());
        }

        let nics = spec.nics();
        let networks = nics.values().map(|nic| nic.network.clone()).collect();
        let there = Place {
            project,
            node: ask.me,
            nodes: ask.nodes,
        };
        let uses = SpecTargets::of(spec, there, ask.volumes, ask.candidates, false);

        Ok(Self {
            demand: Demand {
                vcpus: spec.vcpus(),
                memory: spec.memory(),
                disk,
                ttl_seconds: spec.lifetime().delete_after(),
                images,
                networks,
                storage,
                host_forwards: u16::try_from(spec.forwards().count()).unwrap_or(u16::MAX),
                exposes: exposes(spec),
                nested: spec.nested(),
                reach: spec.reach().unwrap_or_default(),
                cpu_weight: spec.cpu_weight(),
                nodes: ask.candidates.to_vec(),
                delegate: spec.delegate.clone(),
            },
            uses,
        })
    }
}

/// Whether a port of the guest is open on more than the loopback address.
fn exposes(spec: &CompleteSpec) -> bool {
    let mut forwards = spec.forwards();
    forwards.any(|(_, _, forward)| !forward.host_address.is_loopback())
}

/// In place of the digest of an image that nobody here knows. No content has it, so nothing can be
/// allowed because of it.
pub const UNKNOWN_IMAGE: Sha256 = Sha256::new([0; 32]);

/// Content that has no name is covered only by rights on all images. No grant gives those, so a guest
/// has to name its images.
pub fn any_image(node: NodeId) -> Target {
    let mut target = Target::image(Name::default_storage(), node);
    target.own = ScopePath::Images;
    target.paths = vec![ScopePath::Images, ScopePath::Root];
    target
}

fn unpinned(disk: &Name, image: &Name) -> Problem {
    Problem::unprocessable(vec![FieldError {
        path: format!("pins.{image}"),
        code: code::REQUIRED.to_owned(),
        message: format!("the disk {disk} names this image without its digest"),
    }])
}

#[cfg(test)]
mod tests {
    use roost_api::ObjectFamily as _;
    use roost_spec::CompleteSpec;
    use serde_json::{Value, json};

    use super::*;

    const ME: NodeId = NodeId::new([1; 16]);

    fn needs(spec: Value) -> Result<Needs, Problem> {
        let create: CreateVm = serde_json::from_value(json!({
            "name": "web", "project": "lab", "spec": spec,
            "pins": { "debian": Sha256::of(b"debian") },
        }))
        .unwrap();
        let completed = CompleteSpec::built_in(create.spec.clone());
        Needs::of(&Ask {
            create: &create,
            spec: &completed,
            me: ME,
            nodes: &Nodes::new(),
            candidates: &[ME],
            image_sizes: &BTreeMap::from([("debian".parse().unwrap(), GiB(3))]),
            volumes: &BTreeMap::new(),
        })
    }

    fn uses(needs: &Needs) -> Vec<String> {
        let uses = needs.uses.0.iter();
        uses.map(|(used, target)| format!("{} {}", used.privilege(), target.own))
            .collect()
    }

    #[test]
    fn a_spec_needs_a_privilege_for_everything_it_names() {
        let needs = needs(json!({
            "cpu": { "vcpus": 2, "nested": true },
            "disks": {
                "root": { "source": { "image": "debian" } },
                "swap": { "source": "blank", "size": 4, "storage": "fast" },
                "data": { "source": { "volume": "old" } },
            },
            "nics": { "lan": { "forwards": {
                "ssh": { "guestPort": 22 },
                "web": { "guestPort": 80, "hostAddress": "0.0.0.0" },
            } } },
            "placement": { "target": { "node": "attic" } },
        }))
        .unwrap();
        assert_eq!(
            uses(&needs),
            [
                "volume.use /volumes/old",
                "image.use /images/debian",
                "storage.use /storage/default",
                "storage.use /storage/fast",
                "network.use /projects/lab",
                "network.expose /projects/lab",
                "vm.nest /projects/lab",
                "vm.persist /projects/lab",
                &format!("node.target /nodes/{ME}"),
            ]
        );
        let demand = needs.demand;
        assert_eq!((demand.vcpus, demand.disk), (2, GiB(3 + 4)));
        assert_eq!((demand.host_forwards, demand.exposes), (2, true));
        assert!(demand.nested);
        assert_eq!(demand.images.len(), 1);
        assert_eq!(demand.storage.len(), 2);
    }

    /// The reference lists the rights of a spec as they are declared.
    #[test]
    fn a_spec_needs_its_rights_in_the_order_in_which_they_are_declared() {
        let needs = needs(json!({
            "cpu": { "nested": true },
            "disks": {
                "a": { "source": { "image": "debian" } },
                "b": { "source": { "image": format!("sha256:{}", Sha256::of(b"x")) }, "size": 1 },
                "c": { "source": { "volume": "old" } },
            },
            "nics": { "lan": { "reach": "all" } },
            "placement": { "target": { "node": "attic" } },
        }))
        .unwrap();
        let used: Vec<_> = needs.uses.iter().map(|(used, _)| *used).collect();
        assert_eq!(used, SpecUse::ALL);
    }

    #[test]
    fn a_plain_spec_needs_little() {
        let little = json!({ "nics": {}, "cpu": { "nested": false }, "deleteAfterSeconds": 3600 });
        let needs = needs(little).unwrap();
        assert_eq!(uses(&needs), [""; 0]);
        assert_eq!((needs.demand.disk, needs.demand.exposes), (GiB(0), false));
        assert!(!needs.demand.nested);
    }

    #[test]
    fn a_vm_that_stays_needs_a_right_of_its_own() {
        for (lifetime, stays) in [
            (json!({}), true),
            (json!({ "persistent": true }), true),
            (json!({ "ttlSeconds": 3600 }), true),
            (json!({ "ttlSeconds": 3600, "onExpire": "stop" }), true),
            (json!({ "ttlSeconds": 3600, "onExpire": "delete" }), false),
            (json!({ "deleteAfterSeconds": 3600 }), false),
            (json!({ "idleTimeoutSeconds": 3600 }), false),
            (json!({ "persistent": false }), false),
        ] {
            let mut spec = json!({ "nics": {} });
            roost_spec::merge(&mut spec, lifetime.clone());
            let needs = needs(spec).unwrap();
            let right = ["vm.persist /projects/lab".to_owned()];
            let expected = if stays { &right[..] } else { &[] };
            assert_eq!(uses(&needs), expected, "{lifetime}");
        }
    }

    #[test]
    fn a_guest_that_reaches_the_host_needs_the_right_that_opens_a_vm() {
        for (reach, uses_expose) in [("internet", false), ("lan", false), ("all", true)] {
            let needs = needs(json!({ "nics": { "lan": { "reach": reach } } })).unwrap();
            let expose = "network.expose /projects/lab".to_owned();
            assert_eq!(uses(&needs).contains(&expose), uses_expose, "{reach}");
            assert!(!needs.demand.exposes);
            assert_eq!(needs.demand.reach.key(), reach);
        }
    }

    #[test]
    fn names_without_a_digest_and_sizes_that_nobody_knows_are_refused() {
        let disk = |image: &str| json!({ "disks": { "root": { "source": { "image": image } } } });
        let problem = needs(disk("fedora")).unwrap_err();
        assert_eq!(problem.status, 422);
        assert!(problem.to_string().contains("pins.fedora"), "{problem}");

        let digest = format!("sha256:{}", Sha256::of(b"x"));
        let problem = needs(disk(&digest)).unwrap_err();
        assert_eq!(problem.code, ProblemCode::NotFound);
    }

    #[test]
    fn content_without_a_name_needs_a_right_on_all_images() {
        let image = format!("sha256:{}", Sha256::of(b"x"));
        let spec = json!({ "disks": { "root": { "source": { "image": image }, "size": 1 } } });
        let needs = needs(spec).unwrap();
        assert_eq!(uses(&needs)[0], "image.use /images");
        assert!(needs.demand.images.is_empty());
    }
}
