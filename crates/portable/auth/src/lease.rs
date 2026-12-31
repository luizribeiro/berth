use std::collections::BTreeMap;

use roost_types::{
    FleetId, GiB, LeaseId, MiB, Millis, Name, NodeId, ParseError, Reach, UniqueName, UnixMillis,
    VmId,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    AuthContext, Ceilings, Demand, Denied, DenyCode, GrantEntry, OwnerChain, OwnerLink, PolicyKind,
    Privilege, PrivilegeSet, SignedPayload, Target, WorkloadId, grant_of, json_bytes,
    rights::Rights,
};

/// How long a node may take to turn a lease into a VM.
pub const LEASE_LIFETIME: Millis = Millis(120_000);

/// Capacity from a grant, set aside for one child VM. Signed by the home node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    /// Node keys outlive a move to another fleet, where this lease must be worth nothing.
    pub fleet: FleetId,
    pub id: LeaseId,
    pub grant: UniqueName,
    /// Chosen by the home node. A guest never picks an id.
    pub child: VmId,
    /// Up to and including the parent.
    pub chain: OwnerChain,
    /// The grant's project, whatever the guest asked for.
    pub project: UniqueName,
    /// What the parent may do with the child.
    pub privileges: PrivilegeSet,
    /// Read strictly: whoever does not know everything that was asked for cannot tell whether a
    /// child is within it.
    #[serde(with = "json_bytes")]
    pub demand: Demand,
    pub nodes: Vec<NodeId>,
    /// Until when the child may be created.
    pub not_after: UnixMillis,
}

impl SignedPayload for Lease {
    const DOMAIN: &'static str = "roost/lease/v3";
    const MAX_LEN: usize = 64 << 10;
}

impl Lease {
    /// The owner chain of the child when it runs on `node`.
    pub fn child_chain(&self, node: NodeId) -> Result<OwnerChain, ParseError> {
        self.chain.child(OwnerLink {
            vm: self.child,
            node,
            grant: Some(self.grant.clone()),
            privileges: self.privileges.clone(),
        })
    }

    /// Whether `node` may create a child that needs `demand`.
    pub fn admits(&self, demand: &Demand, node: &NodeId, now: UnixMillis) -> Result<(), Denied> {
        if self.not_after <= now {
            return Err(Denied::new(DenyCode::Expired, "the lease has expired"));
        }
        if !self.nodes.contains(node) {
            return Err(Denied::new(
                DenyCode::NoGrant,
                "the lease is for other nodes",
            ));
        }
        demand
            .excess_over(&self.demand)
            .map_or(Ok(()), |field| Err(Denied::ceiling(field)))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub vms: u32,
    pub vcpus: u32,
    pub memory: MiB,
    pub disk: GiB,
}

impl Usage {
    fn plus(self, demand: &Demand) -> Self {
        Self {
            vms: self.vms.saturating_add(1),
            vcpus: self.vcpus.saturating_add(demand.vcpus.into()),
            memory: MiB(self.memory.0.saturating_add(demand.memory.0)),
            disk: GiB(self.disk.0.saturating_add(demand.disk.0)),
        }
    }

    fn fits(&self, ceilings: &Ceilings) -> Result<(), Denied> {
        let over = [
            (self.vms > ceilings.max_vms, "maxVms"),
            (self.vcpus > ceilings.total_vcpus, "totalVcpus"),
            (self.memory > ceilings.total_memory, "totalMemory"),
            (self.disk > ceilings.total_disk, "totalDisk"),
        ];
        (over.iter().find(|(over, _)| *over))
            .map_or(Ok(()), |(_, field)| Err(Denied::ceiling(field)))
    }
}

/// What a guest asks the home node for.
#[derive(Clone, Copy, Debug)]
pub struct LeaseAsk<'a> {
    /// The same request again gets the same lease.
    pub request: [u8; 16],
    pub who: &'a WorkloadId,
    /// It may be left out when only one grant is bound to the caller.
    pub grant: Option<&'a Name>,
    pub demand: &'a Demand,
}

/// A lease as the home node stores it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseEntry {
    pub lease: Lease,
    /// Absent when a new home node learned of the child from the node that runs it.
    pub request: Option<[u8; 16]>,
    /// Where the child landed.
    pub settled: Option<NodeId>,
}

/// What one holder in a chain may give out in total.
struct Layer<'a> {
    ceilings: &'a Ceilings,
    privileges: &'a PrivilegeSet,
    holder: &'a OwnerLink,
    used: Usage,
}

/// The one ledger of what each grant has given out. Lives on the home node.
///
/// A lease counts until it is released. An unsettled one is not dropped by a timer, because its
/// child may exist on a node that could not report it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LeaseBook {
    leases: BTreeMap<VmId, LeaseEntry>,
}

impl LeaseBook {
    pub fn restore(entries: impl IntoIterator<Item = LeaseEntry>) -> Self {
        Self {
            leases: entries
                .into_iter()
                .map(|entry| (entry.lease.child, entry))
                .collect(),
        }
    }

    /// The ledger of a new home node, from the children that the nodes run and the leases they were
    /// created with.
    pub fn rebuild(children: impl IntoIterator<Item = (Lease, NodeId)>) -> Self {
        Self::restore(children.into_iter().map(|(lease, node)| LeaseEntry {
            lease,
            request: None,
            settled: Some(node),
        }))
    }

    pub fn entries(&self) -> impl Iterator<Item = &LeaseEntry> {
        self.leases.values()
    }

    pub fn entry(&self, child: &VmId) -> Option<&LeaseEntry> {
        self.leases.get(child)
    }

    /// Leases that can no longer become a VM and that no node has settled. Whoever finds out that
    /// no node has the child releases them.
    pub fn overdue(&self, now: UnixMillis) -> impl Iterator<Item = &Lease> {
        (self.leases.values())
            .filter(move |entry| entry.settled.is_none() && entry.lease.not_after <= now)
            .map(|entry| &entry.lease)
    }

    /// Sets capacity aside for one child. `id` and `child` are minted by the home node and never
    /// taken from the request.
    pub fn reserve(
        &mut self,
        cx: &AuthContext<'_>,
        ask: LeaseAsk<'_>,
        id: LeaseId,
        child: VmId,
    ) -> Result<Lease, Denied> {
        let LeaseAsk { who, demand, .. } = ask;
        let (which, grant) = self.holding(cx, who, ask.grant)?;
        let repeated = self.leases.values().find(|entry| {
            entry.request == Some(ask.request) && entry.lease.chain.this().vm == who.vm
        });
        if let Some(entry) = repeated {
            if entry.lease.demand == *demand && entry.lease.grant == which {
                return Ok(entry.lease.clone());
            }
            return Err(no_grant("this request id was used for another VM"));
        }
        if self.leases.contains_key(&child) || who.chain.links().iter().any(|l| l.vm == child) {
            return Err(no_grant("the id is taken"));
        }

        let layers = self.layers(who, &which, grant)?;
        let deepest = layers.len() - 1;
        for (at, layer) in layers.iter().enumerate() {
            let generations_between = u8::try_from(deepest - at).unwrap_or(u8::MAX);
            let ceilings = Ceilings {
                max_depth: layer.ceilings.max_depth.saturating_sub(generations_between),
                ..layer.ceilings.clone()
            };
            if !layer.privileges.contains(&Privilege::VmCreate) {
                return Err(no_grant("the grant does not give vm.create"));
            }
            demand.fits(cx, grant, &ceilings, layer.privileges, &layer.holder.node)?;
            layer.used.plus(demand).fits(&ceilings)?;
        }
        author_can(cx, grant, demand)?;

        let privileges = (layers.iter())
            .map(|layer| layer.privileges.clone())
            .reduce(|a, b| a.intersection(&b).copied().collect())
            .unwrap_or_default();
        let project = (cx.policy)
            .unique(PolicyKind::Project, &grant.entry.spec.project)
            .ok_or_else(|| no_grant("the project of the grant is gone"))?;
        let lease = Lease {
            fleet: cx.fleet,
            id,
            grant: which,
            child,
            chain: who.chain.clone(),
            project,
            privileges,
            demand: demand.clone(),
            nodes: demand.nodes.clone(),
            not_after: UnixMillis(cx.now.0.saturating_add(LEASE_LIFETIME.0)),
        };
        if let Some(node) = demand.nodes.first() {
            (lease.child_chain(*node)).map_err(|_| Denied::ceiling("maxDepth"))?;
        }
        self.leases.insert(
            child,
            LeaseEntry {
                lease: lease.clone(),
                request: Some(ask.request),
                settled: None,
            },
        );
        Ok(lease)
    }

    /// Records where a child landed. It may ask for children of its own only from there.
    pub fn settle(&mut self, child: &VmId, node: NodeId) -> Result<(), Denied> {
        let entry = (self.leases.get_mut(child)).ok_or_else(|| no_grant("there is no lease"))?;
        if !entry.lease.nodes.contains(&node) || entry.settled.is_some_and(|at| at != node) {
            return Err(no_grant("the lease is for another node"));
        }
        entry.settled = Some(node);
        Ok(())
    }

    pub fn release(&mut self, child: &VmId) -> Option<Lease> {
        self.leases.remove(child).map(|entry| entry.lease)
    }

    /// Everything that all holders of a grant have created.
    pub fn usage(&self, grant: &UniqueName) -> Usage {
        self.used(|lease| lease.grant == *grant)
    }

    /// What a guest may still give out, and what it already has: its own share when its parent
    /// passed one on, and otherwise the whole grant.
    pub fn quota<'a>(
        &'a self,
        cx: &AuthContext<'a>,
        who: &WorkloadId,
        grant: &Name,
    ) -> Result<(&'a Ceilings, Usage), Denied> {
        let (which, grant) = self.holding(cx, who, Some(grant))?;
        let passed_on = self.leases.get(&who.vm).map(|entry| &entry.lease);
        match passed_on {
            None => Ok((&grant.entry.spec.ceilings, self.usage(&which))),
            Some(lease) => Ok((&delegate(lease)?.ceilings, self.used_below(&who.vm))),
        }
    }

    /// The grant that the caller creates under. The caller's chain must be the one on record.
    fn holding<'a>(
        &self,
        cx: &AuthContext<'a>,
        who: &WorkloadId,
        grant: Option<&Name>,
    ) -> Result<(UniqueName, &'a GrantEntry), Denied> {
        if cx.me != cx.home {
            return Err(no_grant("only the home node gives out leases"));
        }
        if !who.is_consistent() {
            return Err(no_grant("the caller is not the VM that its chain names"));
        }
        if who.chain.is_child() || self.leases.contains_key(&who.vm) {
            let entry = (self.leases.get(&who.vm))
                .filter(|entry| entry.settled == Some(who.node))
                .ok_or_else(|| no_grant("the caller is not on record at this node"))?;
            let chain = entry.lease.child_chain(who.node).ok();
            if chain.as_ref() != Some(&who.chain) {
                return Err(no_grant("the caller's chain is not the one on record"));
            }
        }
        grant_of(cx, who, grant)
    }

    /// One layer for each holder between the grant and the new child, the grant's own first. Every
    /// one is checked, because a grant may have been narrowed after it was passed on.
    fn layers<'a>(
        &'a self,
        who: &'a WorkloadId,
        which: &UniqueName,
        grant: &'a GrantEntry,
    ) -> Result<Vec<Layer<'a>>, Denied> {
        (who.chain.links().iter().enumerate())
            .map(|(at, holder)| {
                if at == 0 {
                    let spec = &grant.entry.spec;
                    return Ok(Layer {
                        ceilings: &spec.ceilings,
                        privileges: &spec.privileges,
                        holder,
                        used: self.usage(which),
                    });
                }
                let lease = (self.leases.get(&holder.vm)).map(|entry| &entry.lease);
                let passed_on = delegate(lease.ok_or_else(nothing_passed_on)?)?;
                Ok(Layer {
                    ceilings: &passed_on.ceilings,
                    privileges: &passed_on.privileges,
                    holder,
                    used: self.used_below(&holder.vm),
                })
            })
            .collect()
    }

    fn used_below(&self, holder: &VmId) -> Usage {
        self.used(|lease| lease.chain.links().iter().any(|link| link.vm == *holder))
    }

    fn used(&self, counts: impl Fn(&Lease) -> bool) -> Usage {
        (self.leases.values())
            .filter(|entry| counts(&entry.lease))
            .fold(Usage::default(), |usage, entry| {
                usage.plus(&entry.lease.demand)
            })
    }
}

fn no_grant(detail: &str) -> Denied {
    Denied::new(DenyCode::NoGrant, detail)
}

fn nothing_passed_on() -> Denied {
    no_grant("the VM that created the caller passed no grant on")
}

fn delegate(lease: &Lease) -> Result<&crate::DelegateSpec, Denied> {
    lease.demand.delegate.as_ref().ok_or_else(nothing_passed_on)
}

/// Whether the author of the grant could create this VM.
fn author_can(cx: &AuthContext<'_>, grant: &GrantEntry, demand: &Demand) -> Result<(), Denied> {
    let lost = |detail: String| Denied::new(DenyCode::CreatorLost, detail);
    let rights = Rights::of_creator(cx, &grant.resolved.creator)
        .map_err(|denied| lost(format!("the author of the grant: {denied}")))?;
    let project = &grant.entry.spec.project;
    let on_nodes = demand.nodes.iter().flat_map(|node| {
        let storage = (demand.storage.iter()).map(|pool| {
            (
                Privilege::StorageUse,
                Target::storage(pool.clone(), *node, cx.nodes),
            )
        });
        storage.chain([
            (Privilege::NodeTarget, Target::node(*node, cx.nodes)),
            (Privilege::VmCreate, Target::new_vm(project.clone(), *node)),
        ])
    });
    let nesting =
        (demand.nested).then(|| (Privilege::VmNest, Target::new_vm(project.clone(), cx.me)));
    let staying = (demand.ttl_seconds.is_none())
        .then(|| (Privilege::VmPersist, Target::new_vm(project.clone(), cx.me)));
    let opening = (demand.reach == Reach::All).then(|| {
        (
            Privilege::NetworkExpose,
            Target::network(project.clone(), cx.me),
        )
    });
    let images = (demand.images.keys())
        .map(|image| (Privilege::ImageUse, Target::image(image.clone(), cx.me)));
    let networks = (!demand.networks.is_empty()).then(|| {
        (
            Privilege::NetworkUse,
            Target::network(project.clone(), cx.me),
        )
    });
    let mut needed = (on_nodes.chain(images).chain(networks))
        .chain(nesting)
        .chain(staying)
        .chain(opening);
    let missing = needed.find(|(privilege, on)| !rights.on(cx, on).contains(privilege));
    missing.map_or(Ok(()), |(privilege, on)| {
        Err(lost(format!(
            "the author of the grant no longer has {privilege} on {}",
            on.own
        )))
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::{
        DelegateSpec, GUEST_GRANTABLE, NodeCeiling, PolicySpec, Signed, UserSpec, Verified,
        VerifyError,
        testing::{
            NOW, World, agents, ceilings_of, creator, debian, demand, grant, guest, incarnation,
            key, name, node, project, public, user, vm,
        },
    };

    fn lease_id(n: u8) -> LeaseId {
        LeaseId::new(NOW, [n; 10])
    }

    fn try_reserve(
        book: &mut LeaseBook,
        world: &World,
        who: &WorkloadId,
        demand: &Demand,
        child: u8,
    ) -> Result<Lease, DenyCode> {
        let ask = LeaseAsk {
            request: [child; 16],
            who,
            grant: None,
            demand,
        };
        book.reserve(&world.cx(), ask, lease_id(child), vm(child))
            .map_err(|denied| denied.code)
    }

    fn bound_to(world: &mut World, of: u8, on: u8) {
        let grant = world.policy.grants.get_mut(&name("agents")).unwrap();
        grant.resolved.bound.insert(vm(of), node(on));
    }

    fn passing_on(max_depth: u8) -> Demand {
        let ceilings = Ceilings {
            max_vms: 2,
            max_depth,
            ..ceilings_of(&World::new())
        };
        Demand {
            delegate: Some(DelegateSpec {
                privileges: [Privilege::VmCreate, Privilege::VmRead].into(),
                ceilings,
            }),
            ..demand()
        }
    }

    /// The guest that a lease became.
    fn grown(lease: &Lease, on: NodeId) -> WorkloadId {
        WorkloadId {
            vm: lease.child,
            incarnation: incarnation(1),
            node: on,
            project: lease.project.clone(),
            chain: lease.child_chain(on).unwrap(),
        }
    }

    #[test]
    fn a_lease_carries_what_the_home_decided() {
        let (world, mut book) = (World::new(), LeaseBook::default());
        let parent = guest(&[(1, 1)]);
        let lease = try_reserve(&mut book, &world, &parent, &demand(), 2).unwrap();
        assert_eq!(lease.child, vm(2));
        assert_eq!(lease.project, project("lab"));
        assert_eq!(lease.chain, parent.chain);
        assert_eq!(lease.privileges, GUEST_GRANTABLE.iter().copied().collect());
        assert_eq!(book.usage(&agents()).vms, 1);
        let chain = lease.child_chain(node(1)).unwrap();
        assert!(chain.is_strict_ancestor(&vm(1), &node(1)));
        assert_eq!(chain.this().grant, Some(agents()));
    }

    #[test]
    fn the_same_request_gets_the_same_lease() {
        let (world, mut book) = (World::new(), LeaseBook::default());
        let parent = guest(&[(1, 1)]);
        let needs = demand();
        let ask = |demand| LeaseAsk {
            request: [7; 16],
            who: &parent,
            grant: None,
            demand,
        };
        let first = book
            .reserve(&world.cx(), ask(&needs), lease_id(2), vm(2))
            .unwrap();
        let again = book
            .reserve(&world.cx(), ask(&needs), lease_id(3), vm(3))
            .unwrap();
        assert_eq!(first, again);
        assert_eq!(book.usage(&agents()).vms, 1);
        let other = Demand {
            vcpus: 2,
            ..demand()
        };
        assert!(
            book.reserve(&world.cx(), ask(&other), lease_id(4), vm(4))
                .is_err()
        );
    }

    #[test]
    fn a_request_id_belongs_to_its_caller_and_a_child_id_to_one_child() {
        let (mut world, mut book) = (World::new(), LeaseBook::default());
        bound_to(&mut world, 9, 2);
        let needs = demand();
        let ask = |book: &mut LeaseBook, who: &WorkloadId, request, child| {
            let ask = LeaseAsk {
                request: [request; 16],
                who,
                grant: None,
                demand: &needs,
            };
            book.reserve(&world.cx(), ask, lease_id(child), vm(child))
                .map(|lease| lease.child)
                .map_err(|denied| denied.code)
        };
        let (one, other) = (guest(&[(1, 1)]), guest(&[(9, 2)]));
        assert_eq!(ask(&mut book, &one, 7, 2), Ok(vm(2)));
        assert_eq!(ask(&mut book, &other, 7, 3), Ok(vm(3)));
        assert_eq!(ask(&mut book, &one, 8, 3), Err(DenyCode::NoGrant));
        assert_eq!(book.entry(&vm(3)).unwrap().lease.chain, other.chain);
    }

    #[test]
    fn totals_are_shared_by_every_holder() {
        let (mut world, mut book) = (World::new(), LeaseBook::default());
        bound_to(&mut world, 9, 2);
        let holders = [guest(&[(1, 1)]), guest(&[(9, 2)])];
        for child in 0..4 {
            let who = &holders[usize::from(child) % 2];
            try_reserve(&mut book, &world, who, &demand(), 20 + child).unwrap();
        }
        let full = try_reserve(&mut book, &world, &holders[0], &demand(), 30);
        assert_eq!(
            full,
            Err(DenyCode::CeilingExceeded {
                field: "maxVms".to_owned()
            })
        );
        book.release(&vm(20)).unwrap();
        try_reserve(&mut book, &world, &holders[0], &demand(), 30).unwrap();
    }

    #[test]
    fn a_child_gives_out_only_what_its_parent_passed_on() {
        let (world, mut book) = (World::new(), LeaseBook::default());
        let parent = guest(&[(1, 1)]);
        let plain = try_reserve(&mut book, &world, &parent, &demand(), 2).unwrap();
        let holder = try_reserve(&mut book, &world, &parent, &passing_on(1), 3).unwrap();
        for child in [2, 3] {
            book.settle(&vm(child), node(1)).unwrap();
        }
        let denied = try_reserve(&mut book, &world, &grown(&plain, node(1)), &demand(), 4);
        assert_eq!(denied, Err(DenyCode::NoGrant), "nothing was passed on");

        let holder = grown(&holder, node(1));
        let grandchild = try_reserve(&mut book, &world, &holder, &demand(), 5).unwrap();
        assert_eq!(
            grandchild.privileges,
            [Privilege::VmCreate, Privilege::VmRead].into()
        );
        let deeper = try_reserve(&mut book, &world, &holder, &passing_on(0), 6).unwrap();
        book.settle(&vm(6), node(1)).unwrap();
        let denied = try_reserve(&mut book, &world, &grown(&deeper, node(1)), &demand(), 7);
        assert_eq!(
            denied,
            Err(DenyCode::CeilingExceeded {
                field: "maxDepth".to_owned()
            })
        );
        let denied = try_reserve(&mut book, &world, &holder, &demand(), 8);
        assert_eq!(
            denied,
            Err(DenyCode::CeilingExceeded {
                field: "maxVms".to_owned()
            })
        );

        let cx = world.cx();
        let (ceilings, usage) = book.quota(&cx, &holder, &name("agents")).unwrap();
        assert_eq!((ceilings.max_vms, usage.vms), (2, 2));
        let (ceilings, usage) = book.quota(&cx, &parent, &name("agents")).unwrap();
        assert_eq!((ceilings.max_vms, usage.vms), (4, 4));
    }

    #[test]
    fn a_child_acts_only_from_where_it_landed() {
        let (world, mut book) = (World::new(), LeaseBook::default());
        let needs = Demand {
            nodes: vec![node(1), node(2)],
            ..passing_on(1)
        };
        let lease = try_reserve(&mut book, &world, &guest(&[(1, 1)]), &needs, 2).unwrap();
        let ask = |book: &mut LeaseBook, on, child| {
            try_reserve(book, &world, &grown(&lease, node(on)), &demand(), child)
        };
        assert_eq!(
            ask(&mut book, 2, 3),
            Err(DenyCode::NoGrant),
            "not settled yet"
        );
        assert!(
            book.settle(&vm(2), node(3)).is_err(),
            "never leased to this node"
        );
        book.settle(&vm(2), node(2)).unwrap();
        book.settle(&vm(2), node(2)).unwrap();
        assert!(book.settle(&vm(2), node(1)).is_err(), "already elsewhere");
        assert_eq!(ask(&mut book, 1, 3), Err(DenyCode::NoGrant));
        assert!(ask(&mut book, 2, 3).is_ok());
    }

    #[test]
    fn a_forged_chain_gets_nothing() {
        let (mut world, mut book) = (World::new(), LeaseBook::default());
        let forged = [
            guest(&[(1, 2)]),
            guest(&[(5, 1)]),
            guest(&[(1, 1), (5, 1)]),
            WorkloadId {
                vm: vm(1),
                ..guest(&[(1, 1), (5, 1)])
            },
        ];
        for who in forged {
            let denied = try_reserve(&mut book, &world, &who, &demand(), 9);
            assert_eq!(denied, Err(DenyCode::NoGrant), "{who:?}");
        }
        let lease = try_reserve(&mut book, &world, &guest(&[(1, 1)]), &passing_on(1), 2).unwrap();
        book.settle(&vm(2), node(1)).unwrap();
        let mut who = grown(&lease, node(1));
        who.chain = guest(&[(3, 1), (2, 1)]).chain;
        assert_eq!(
            try_reserve(&mut book, &world, &who, &demand(), 9),
            Err(DenyCode::NoGrant)
        );
        // A grandchild that leaves its parent out would escape the parent's limits.
        let mut below = try_reserve(
            &mut book,
            &world,
            &grown(&lease, node(1)),
            &passing_on(0),
            3,
        )
        .unwrap();
        book.settle(&vm(3), node(1)).unwrap();
        below.chain = guest(&[(1, 1)]).chain;
        assert_eq!(
            try_reserve(&mut book, &world, &grown(&below, node(1)), &demand(), 9),
            Err(DenyCode::NoGrant)
        );
        // The id of a child cannot be used as that of a VM without a parent, whatever a grant says.
        bound_to(&mut world, 2, 1);
        who.chain = guest(&[(2, 1)]).chain;
        assert_eq!(
            try_reserve(&mut book, &world, &who, &demand(), 9),
            Err(DenyCode::NoGrant)
        );
    }

    #[test]
    fn only_the_home_leases_and_only_while_the_author_could() {
        let mut world = World::new();
        let mut book = LeaseBook::default();
        let parent = guest(&[(1, 1)]);
        world.me = node(2);
        assert_eq!(
            try_reserve(&mut book, &world, &parent, &demand(), 2),
            Err(DenyCode::NoGrant)
        );
        world.me = node(1);
        world.put(
            "alice",
            PolicySpec::User(UserSpec {
                disabled: true,
                ..Default::default()
            }),
        );
        assert_eq!(
            try_reserve(&mut book, &world, &parent, &demand(), 2),
            Err(DenyCode::CreatorLost)
        );
        world.put("agents", grant(creator(user("bob"))));
        assert_eq!(
            try_reserve(&mut book, &world, &parent, &demand(), 2),
            Err(DenyCode::CreatorLost),
            "bob may not use the image"
        );
        world.allow("bob", "/", user("bob"), "operator");
        assert!(try_reserve(&mut book, &world, &parent, &demand(), 2).is_ok());
        let grant = world.policy.grants.get_mut(&name("agents")).unwrap();
        grant.entry.spec.privileges.remove(&Privilege::VmCreate);
        assert_eq!(
            try_reserve(&mut book, &world, &parent, &demand(), 3),
            Err(DenyCode::NoGrant)
        );
    }

    #[test]
    fn a_guest_gets_vms_that_run_vms_only_if_the_author_may_still_have_them() {
        let nested = Demand {
            nested: true,
            ..demand()
        };
        let mut world = World::new();
        let mut book = LeaseBook::default();
        let parent = guest(&[(1, 1)]);
        assert!(matches!(
            try_reserve(&mut book, &world, &parent, &nested, 2),
            Err(DenyCode::CeilingExceeded { field }) if field == "nested"
        ));
        let grant = world.policy.grants.get_mut(&name("agents")).unwrap();
        grant.entry.spec.ceilings.nested = true;
        assert!(try_reserve(&mut book, &world, &parent, &nested, 2).is_ok());

        let grant = world.policy.grants.get_mut(&name("agents")).unwrap();
        grant.resolved.creator = creator(user("bob"));
        world.allow("bob", "/", user("bob"), "operator");
        assert!(try_reserve(&mut book, &world, &parent, &demand(), 3).is_ok());
        assert_eq!(
            try_reserve(&mut book, &world, &parent, &nested, 4),
            Err(DenyCode::CreatorLost)
        );
    }

    #[test]
    fn a_guest_keeps_vms_only_as_long_as_the_author_may() {
        let stays = Demand {
            ttl_seconds: None,
            ..demand()
        };
        let mut world = World::new();
        let mut book = LeaseBook::default();
        let parent = guest(&[(1, 1)]);
        assert!(matches!(
            try_reserve(&mut book, &world, &parent, &stays, 2),
            Err(DenyCode::CeilingExceeded { field }) if field == "persistent"
        ));
        let grant = world.policy.grants.get_mut(&name("agents")).unwrap();
        grant.entry.spec.ceilings.persistent = true;
        grant.resolved.creator = creator(user("bob"));
        world.allow("bob", "/", user("bob"), "operator");
        assert!(try_reserve(&mut book, &world, &parent, &stays, 2).is_ok());

        let most = crate::BuiltinRole::Operator.privileges().into_iter();
        let most: Vec<_> = most
            .filter(|right| *right != Privilege::VmPersist)
            .collect();
        world.role("temporary", &most);
        world
            .policy
            .delete(crate::PolicyKind::Acl, &name("lab-bob"));
        world.allow("bob", "/", user("bob"), "temporary");
        assert!(try_reserve(&mut book, &world, &parent, &demand(), 3).is_ok());
        assert_eq!(
            try_reserve(&mut book, &world, &parent, &stays, 4),
            Err(DenyCode::CreatorLost)
        );
    }

    #[test]
    fn a_guest_opens_the_host_only_as_long_as_the_author_may() {
        let open = Demand {
            reach: Reach::All,
            ..demand()
        };
        let mut world = World::new();
        let mut book = LeaseBook::default();
        let parent = guest(&[(1, 1)]);
        let edit = |world: &mut World, edit: fn(&mut GrantEntry)| {
            edit(world.policy.grants.get_mut(&name("agents")).unwrap());
        };
        edit(&mut world, |grant| {
            grant.entry.spec.ceilings.reach = Reach::Lan
        });
        assert!(matches!(
            try_reserve(&mut book, &world, &parent, &open, 2),
            Err(DenyCode::CeilingExceeded { field }) if field == "reach"
        ));
        edit(&mut world, |grant| {
            grant.entry.spec.ceilings.reach = Reach::All
        });
        assert!(try_reserve(&mut book, &world, &parent, &open, 2).is_ok());

        edit(&mut world, |grant| {
            grant.resolved.creator = creator(user("bob"))
        });
        world.allow("bob", "/", user("bob"), "operator");
        let near = Demand {
            reach: Reach::Lan,
            ..demand()
        };
        assert!(try_reserve(&mut book, &world, &parent, &near, 3).is_ok());
        assert_eq!(
            try_reserve(&mut book, &world, &parent, &open, 4),
            Err(DenyCode::CreatorLost)
        );
    }

    #[test]
    fn a_lease_admits_no_more_than_it_was_made_for() {
        let lease = try_reserve(
            &mut LeaseBook::default(),
            &World::new(),
            &guest(&[(1, 1)]),
            &demand(),
            2,
        )
        .unwrap();
        lease.admits(&demand(), &node(1), NOW).unwrap();
        let code = |demand: &Demand, on, at| lease.admits(demand, &node(on), at).unwrap_err().code;
        assert_eq!(code(&demand(), 2, NOW), DenyCode::NoGrant);
        assert_eq!(code(&demand(), 1, lease.not_after), DenyCode::Expired);
        type Change = fn(&mut Demand);
        let more: [(&str, Change); 13] = [
            ("vcpus", |d| d.vcpus += 1),
            ("cpuWeight", |d| d.cpu_weight += 1),
            ("memory", |d| d.memory.0 += 1),
            ("disk", |d| d.disk.0 += 1),
            ("ttlSeconds", |d| d.ttl_seconds = None),
            ("images", |d| d.images = [(name("other"), debian())].into()),
            ("networks", |d| d.networks = ["lan".parse().unwrap()].into()),
            ("storage", |d| drop(d.storage.replace(name("fast")))),
            ("hostForwards", |d| d.host_forwards += 1),
            ("exposes", |d| d.exposes = true),
            ("nested", |d| d.nested = true),
            ("reach", |d| d.reach = Reach::Lan),
            ("delegate", |d| d.delegate = Some(DelegateSpec::default())),
        ];
        for (field, change) in more {
            let mut demand = demand();
            change(&mut demand);
            let expected = DenyCode::CeilingExceeded {
                field: field.to_owned(),
            };
            assert_eq!(code(&demand, 1, NOW), expected);
        }
    }

    #[test]
    fn an_unsettled_lease_counts_until_it_is_released() {
        let (world, mut book) = (World::new(), LeaseBook::default());
        for child in [2, 3] {
            try_reserve(&mut book, &world, &guest(&[(1, 1)]), &demand(), child).unwrap();
        }
        book.settle(&vm(2), node(1)).unwrap();
        assert_eq!(book.overdue(NOW).count(), 0);
        let later = UnixMillis(NOW.0 + LEASE_LIFETIME.0);
        let overdue: Vec<_> = book.overdue(later).map(|lease| lease.child).collect();
        assert_eq!(overdue, [vm(3)]);
        assert_eq!(book.usage(&agents()).vms, 2);
    }

    #[test]
    fn a_demand_from_a_newer_version_does_not_verify() {
        /// A lease whose demand is whatever JSON somebody wrote.
        #[derive(Debug, Serialize, Deserialize)]
        struct Newer {
            fleet: FleetId,
            id: LeaseId,
            grant: UniqueName,
            child: VmId,
            chain: OwnerChain,
            project: UniqueName,
            privileges: PrivilegeSet,
            demand: Vec<u8>,
            nodes: Vec<NodeId>,
            not_after: UnixMillis,
        }
        impl SignedPayload for Newer {
            const DOMAIN: &'static str = Lease::DOMAIN;
            const MAX_LEN: usize = Lease::MAX_LEN;
        }
        let (world, mut book) = (World::new(), LeaseBook::default());
        let lease = try_reserve(&mut book, &world, &guest(&[(1, 1)]), &demand(), 2).unwrap();
        let read = |wanted: serde_json::Value| {
            let lease = lease.clone();
            let newer = Newer {
                fleet: lease.fleet,
                id: lease.id,
                grant: lease.grant,
                child: lease.child,
                chain: lease.chain,
                project: lease.project,
                privileges: lease.privileges,
                demand: wanted.to_string().into_bytes(),
                nodes: lease.nodes,
                not_after: lease.not_after,
            };
            let signed = Signed::sign(&newer, &key(1)).unwrap();
            let signed = Signed::<Lease>::from_token(&signed.to_token()).unwrap();
            signed.verify(&public(1)).map(Verified::into_inner)
        };
        let mut wanted = serde_json::to_value(demand()).unwrap();
        assert_eq!(read(wanted.clone()), Ok(lease.clone()));
        wanted["gpus"] = 1.into();
        assert_eq!(read(wanted), Err(VerifyError::Undecodable));
        assert_eq!(read(serde_json::Value::Null), Err(VerifyError::Undecodable));
    }

    #[test]
    fn a_stored_lease_can_be_read_by_people() {
        let (world, mut book) = (World::new(), LeaseBook::default());
        let lease = try_reserve(&mut book, &world, &guest(&[(1, 1)]), &demand(), 2).unwrap();
        let row = serde_json::to_value(&lease).unwrap();
        assert_eq!(row["demand"], serde_json::to_value(demand()).unwrap());
        assert_eq!(serde_json::from_value::<Lease>(row).unwrap(), lease);
    }

    #[test]
    fn a_new_home_rebuilds_the_ledger() {
        let (world, mut book) = (World::new(), LeaseBook::default());
        let parent = guest(&[(1, 1)]);
        let first = try_reserve(&mut book, &world, &parent, &passing_on(1), 2).unwrap();
        book.settle(&vm(2), node(1)).unwrap();
        let second = try_reserve(&mut book, &world, &grown(&first, node(1)), &demand(), 3).unwrap();
        book.settle(&vm(3), node(1)).unwrap();
        assert_eq!(LeaseBook::restore(book.entries().cloned()), book);

        let mut rebuilt = LeaseBook::rebuild([(second, node(1)), (first.clone(), node(1))]);
        assert_eq!(rebuilt.usage(&agents()), book.usage(&agents()));
        assert!(try_reserve(&mut rebuilt, &world, &grown(&first, node(1)), &demand(), 4).is_ok());
    }

    #[derive(Clone, Debug)]
    enum Step {
        Reserve {
            holder: usize,
            vcpus: u16,
            memory: u64,
            disk: u64,
            pass_on: Option<(u32, u8)>,
        },
        Settle {
            child: usize,
            on: u8,
        },
        Release {
            child: usize,
        },
        Narrow {
            max_vms: u32,
        },
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            6 => (0..8usize, 0..3u16, 0..4096u64, 0..20u64, prop::option::of((0..5u32, 0..3u8)))
                .prop_map(|(holder, vcpus, memory, disk, pass_on)| {
                    Step::Reserve { holder, vcpus, memory, disk, pass_on }
                }),
            4 => (0..8usize, 1..=3u8).prop_map(|(child, on)| Step::Settle { child, on }),
            1 => (0..8usize).prop_map(|child| Step::Release { child }),
            1 => (0..5u32).prop_map(|max_vms| Step::Narrow { max_vms }),
        ]
    }

    proptest! {
        #[test]
        fn no_holder_gives_out_more_than_it_has(steps in prop::collection::vec(step(), 1..60)) {
            let (mut world, mut book) = (World::new(), LeaseBook::default());
            let mut guests = vec![guest(&[(1, 1)])];
            for (at, step) in steps.into_iter().enumerate() {
                let child = u8::try_from(at + 10).unwrap();
                let nth = |book: &LeaseBook, n: usize| {
                    book.entries().nth(n).map(|entry| entry.lease.clone())
                };
                match step {
                    Step::Reserve { holder, vcpus, memory, disk, pass_on } => {
                        let who = &guests[holder % guests.len()];
                        let all = ceilings_of(&world);
                        let needs = Demand {
                            vcpus,
                            memory: MiB(memory),
                            disk: GiB(disk),
                            nodes: vec![node(1), node(2)],
                            delegate: pass_on.map(|(max_vms, max_depth)| DelegateSpec {
                                privileges: [Privilege::VmCreate].into(),
                                ceilings: Ceilings { max_vms, max_depth, ..all.clone() },
                            }),
                            ..demand()
                        };
                        if try_reserve(&mut book, &world, who, &needs, child).is_ok() {
                            prop_assert!(book.usage(&agents()).fits(&all).is_ok());
                        }
                    }
                    Step::Settle { child, on } => {
                        if let Some(lease) = nth(&book, child)
                            && book.settle(&lease.child, node(on)).is_ok()
                        {
                            guests.push(grown(&lease, node(on)));
                        }
                    }
                    Step::Release { child } => {
                        if let Some(lease) = nth(&book, child) {
                            book.release(&lease.child);
                        }
                    }
                    Step::Narrow { max_vms } => {
                        let grant = world.policy.grants.get_mut(&name("agents")).unwrap();
                        let ceilings = &mut grant.entry.spec.ceilings;
                        ceilings.max_vms = ceilings.max_vms.min(max_vms);
                        ceilings.nodes = NodeCeiling::Any;
                    }
                }
                for entry in book.entries() {
                    let Some(passed_on) = &entry.lease.demand.delegate else { continue };
                    let below = book.used_below(&entry.lease.child);
                    prop_assert!(below.fits(&passed_on.ceilings).is_ok());
                }
            }
        }
    }
}
