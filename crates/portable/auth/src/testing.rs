//! Values that are the same in every run.

use std::{collections::BTreeSet, sync::OnceLock};

use berth_types::{
    Blake3, DeviceId, FleetId, GiB, Incarnation, Labels, MiB, Name, NodeId, ObjectId, Reach,
    Sha256, TokenId, UniqueName, UnixMillis, VmId,
};
use proptest::prelude::*;

use crate::{
    AclSpec, AuthContext, Ceilings, Creator, Demand, DeviceSpec, GUEST_GRANTABLE, GrantResolved,
    GrantSpec, GroupSpec, KeyDirectory, KeyRecord, NodeCeiling, NodeFacts, Nodes, OwnerChain,
    OwnerLink, Policy, PolicyError, PolicyKind, PolicyObject, PolicySpec, Principal, Privilege,
    PublicKey, RoleSpec, Signer as _, SignerId, SoftwareKey, Subject, TokenRole, TokenSpec,
    UserSpec, UserVia, WorkloadId,
};

pub fn key(n: u8) -> SoftwareKey {
    SoftwareKey::from_secret(&[n; 32]).unwrap()
}

/// Deriving a public key takes milliseconds without optimization, and property tests need many.
pub fn public(n: u8) -> PublicKey {
    static KNOWN: [OnceLock<PublicKey>; 256] = [const { OnceLock::new() }; 256];
    *KNOWN[usize::from(n)].get_or_init(|| key(n).public())
}

pub fn name(text: &str) -> Name {
    text.parse().unwrap()
}

pub fn vm(n: u8) -> VmId {
    VmId::new(UnixMillis(u64::from(n)), [n; 10])
}

pub fn node(n: u8) -> NodeId {
    NodeId::from_digest(&public(n).digest())
}

/// A VM that its parent created under the grant `agents`.
pub fn link(of: u8, on: u8) -> OwnerLink {
    OwnerLink {
        vm: vm(of),
        node: node(on),
        grant: Some(agents()),
        privileges: GUEST_GRANTABLE.iter().copied().collect(),
    }
}

/// A chain of `(vm, node)`, the root VM first.
pub fn chain(links: &[(u8, u8)]) -> OwnerChain {
    let root = creator(user("alice"));
    let (first, rest) = links.split_first().unwrap();
    let chain = OwnerChain::new(root, vm(first.0), node(first.1));
    rest.iter()
        .fold(chain, |chain, at| chain.child(link(at.0, at.1)).unwrap())
}

fn names() -> impl Strategy<Value = BTreeSet<Name>> {
    prop::sample::subsequence(vec!["a", "b", "c"], 0..=3)
        .prop_map(|names| names.into_iter().map(name).collect())
}

fn node_ceiling() -> impl Strategy<Value = NodeCeiling> {
    prop_oneof![
        Just(NodeCeiling::Host),
        Just(NodeCeiling::Any),
        names().prop_map(NodeCeiling::Named),
    ]
}

/// Small values, so that equal and nested ceilings are common.
pub fn ceilings() -> impl Strategy<Value = Ceilings> {
    let sizes = (
        0..3u32,
        0..3u32,
        0..3u64,
        0..3u64,
        0..3u16,
        0..3u64,
        0..3u64,
        0..3u64,
    );
    let sets = (names(), names(), names(), node_ceiling());
    let reach = proptest::sample::select(Reach::ALL);
    let flags = (any::<bool>(), any::<bool>(), reach);
    (sizes, sets, flags, 0..3u16, 0..3u8).prop_map(
        |(
            sizes,
            (images, networks, storage, nodes),
            (persistent, nested, reach),
            host_forwards,
            max_depth,
        )| {
            Ceilings {
                max_vms: sizes.0,
                total_vcpus: sizes.1,
                total_memory: MiB(sizes.2),
                total_disk: GiB(sizes.3),
                vm_vcpus: sizes.4,
                vm_cpu_weight: sizes.4,
                vm_memory: MiB(sizes.5),
                vm_disk: GiB(sizes.6),
                max_ttl_seconds: sizes.7,
                persistent,
                nested,
                reach,
                images,
                networks: networks
                    .iter()
                    .map(|name| name.as_str().parse().unwrap())
                    .collect(),
                storage,
                host_forwards,
                nodes,
                max_depth,
            }
        },
    )
}

pub const NOW: UnixMillis = UnixMillis(1_000_000);

pub fn user(text: &str) -> Subject {
    Subject::User(name(text))
}

fn new_world() -> &'static World {
    static KNOWN: OnceLock<World> = OnceLock::new();
    KNOWN.get_or_init(World::new)
}

/// Somebody whom every new [`World`] has.
pub fn creator(who: Subject) -> Creator {
    new_world().creator(&who).unwrap()
}

/// A project that every new [`World`] has.
pub fn project(called: &str) -> UniqueName {
    let found = (new_world().policy).unique(PolicyKind::Project, &name(called));
    found.unwrap()
}

/// The grant that every new [`World`] has.
pub fn agents() -> UniqueName {
    let found = (new_world().policy).unique(PolicyKind::Grant, &name("agents"));
    found.unwrap()
}

/// The number of the key of a user's only device.
pub fn device_key(of: &str) -> u8 {
    100 + (of.as_bytes()[0] - b'a')
}

pub fn token_key(of: &str) -> u8 {
    150 + (of.as_bytes()[0] - b'a')
}

pub fn device_id(of: &str) -> DeviceId {
    DeviceId::from_digest(&public(device_key(of)).digest())
}

pub fn token_id(of: &str) -> TokenId {
    TokenId::from_digest(&public(token_key(of)).digest())
}

pub fn on_device(of: &str) -> Principal {
    Principal::User {
        user: name(of),
        via: UserVia::Device(device_id(of)),
    }
}

pub fn root_on(n: u8) -> Principal {
    Principal::LocalAdmin {
        node: node(n),
        uid: 0,
        manifest: None,
    }
}

pub fn debian() -> Sha256 {
    Sha256::of(b"debian")
}

/// Three nodes: `home`, which decides, `attic` in the pool `rack`, and `cellar` in `rack` and
/// `ssd`. Alice administers everything, bob operates the project `lab`, and eve may do nothing. Each
/// has a device, and bob has the token `ci`. VM 1 on `home` holds the grant `agents`, by alice.
#[derive(Clone, Debug)]
pub struct World {
    pub policy: Policy,
    pub nodes: Nodes,
    pub me: NodeId,
    /// How often something was put.
    pub changes: u64,
}

impl World {
    pub fn new() -> Self {
        let facts = [
            (1, "home", vec![]),
            (2, "attic", vec!["rack"]),
            (3, "cellar", vec!["rack", "ssd"]),
        ];
        let nodes = facts.into_iter().map(|(n, called, pools)| {
            let facts = NodeFacts {
                id: node(n),
                name: name(called),
                labels: Labels::default(),
                pools: pools.into_iter().map(name).collect(),
                explicit_only: false,
            };
            (facts.id, facts)
        });
        let mut world = Self {
            policy: Policy::default(),
            nodes: nodes.collect(),
            me: node(1),
            changes: 0,
        };
        for project in ["default", "lab"] {
            world.put(project, PolicySpec::Project(Default::default()));
        }
        for (user, uid) in [("alice", 1000), ("bob", 1001), ("eve", 1002)] {
            let local_uids = [(name("home"), uid)].into();
            world.put(
                user,
                PolicySpec::User(UserSpec {
                    local_uids,
                    ..Default::default()
                }),
            );
            world.put(
                user,
                PolicySpec::Device(DeviceSpec {
                    user: name(user),
                    public_key: public(device_key(user)),
                    roles_ceiling: None,
                    expires_at: None,
                }),
            );
        }
        world.put("crew", PolicySpec::Group(GroupSpec::default()));
        world.allow("admins", "/", user("alice"), "admin");
        world.allow("lab-bob", "/projects/lab", user("bob"), "operator");
        world.put(
            "ci",
            PolicySpec::Token(TokenSpec {
                owner: name("bob"),
                public_key: public(token_key("ci")),
                roles: vec![TokenRole {
                    path: "/projects/lab".parse().unwrap(),
                    role: name("viewer"),
                    propagate: true,
                }],
                expires_at: None,
            }),
        );
        let author = world.creator(&user("alice")).unwrap();
        world.put("agents", grant(author));
        world
    }

    pub fn cx(&self) -> AuthContext<'_> {
        AuthContext {
            fleet: fleet(),
            policy: &self.policy,
            nodes: &self.nodes,
            me: self.me,
            home: node(1),
            now: NOW,
        }
    }

    /// Nobody signs in as a group.
    pub fn creator(&self, who: &Subject) -> Option<Creator> {
        let unique = |kind, name| self.policy.unique(kind, name).unwrap();
        Some(match who {
            Subject::User(name) => Creator::User(unique(PolicyKind::User, name)),
            Subject::Token(name) => Creator::Token(unique(PolicyKind::Token, name)),
            Subject::Service { name, node } => {
                let node = self.nodes.values().find(|known| known.name == *node);
                Creator::Service {
                    name: name.clone(),
                    node: node.unwrap().id,
                }
            }
            Subject::Group(_) => return None,
        })
    }

    pub fn try_put(&mut self, called: &str, spec: PolicySpec) -> Result<(), PolicyError> {
        self.policy.check(&name(called), &spec, &self.nodes)?;
        let object = PolicyObject::new(name(called), Labels::default(), None, &spec)?;
        let id = self.next_id();
        self.policy.put(&object, spec, id, NOW);
        Ok(())
    }

    /// Of the change that comes next.
    pub fn next_id(&mut self) -> ObjectId {
        self.changes += 1;
        ObjectId::from_digest(&Blake3::of(&self.changes.to_le_bytes()))
    }

    pub fn put(&mut self, called: &str, spec: PolicySpec) {
        self.try_put(called, spec).unwrap();
    }

    pub fn allow(&mut self, called: &str, path: &str, subject: Subject, role: &str) {
        self.put(called, acl(path, subject, role, true));
    }

    pub fn role(&mut self, called: &str, privileges: &[Privilege]) {
        self.put(
            called,
            PolicySpec::Role(RoleSpec {
                privileges: privileges.iter().copied().collect(),
                ..Default::default()
            }),
        );
    }
}

pub fn acl(path: &str, subject: Subject, role: &str, propagate: bool) -> PolicySpec {
    PolicySpec::Acl(AclSpec {
        path: path.parse().unwrap(),
        subject,
        role: name(role),
        propagate,
    })
}

pub fn grant(creator: Creator) -> PolicySpec {
    PolicySpec::Grant {
        spec: Box::new(GrantSpec {
            project: name("lab"),
            bind: ["parent".parse().unwrap()].into(),
            privileges: GUEST_GRANTABLE.iter().copied().collect(),
            ceilings: Ceilings {
                max_vms: 4,
                total_vcpus: 6,
                total_memory: MiB(8192),
                total_disk: GiB(40),
                vm_vcpus: 2,
                vm_cpu_weight: 100,
                vm_memory: MiB(4096),
                vm_disk: GiB(20),
                max_ttl_seconds: 3600,
                persistent: false,
                nested: false,
                reach: Reach::Internet,
                images: [name("debian")].into(),
                networks: ["user".parse().unwrap()].into(),
                storage: [name("default")].into(),
                host_forwards: 1,
                nodes: NodeCeiling::Named([name("home"), name("attic")].into()),
                max_depth: 2,
            },
            expires_at: None,
        }),
        resolved: GrantResolved {
            creator,
            bound: [(vm(1), node(1))].into(),
            images: [(name("debian"), debian())].into(),
        },
    }
}

/// A demand that the grant of [`World`] allows.
pub fn demand() -> Demand {
    Demand {
        vcpus: 1,
        memory: MiB(1024),
        disk: GiB(10),
        ttl_seconds: Some(600),
        images: [(name("debian"), debian())].into(),
        networks: ["user".parse().unwrap()].into(),
        storage: [name("default")].into(),
        host_forwards: 0,
        exposes: false,
        nested: false,
        reach: Reach::Internet,
        cpu_weight: 100,
        nodes: vec![node(1)],
        delegate: None,
    }
}

pub fn incarnation(n: u8) -> Incarnation {
    Incarnation::new(UnixMillis(n.into()), [n; 10])
}

/// The last VM of a chain.
pub fn guest(links: &[(u8, u8)]) -> WorkloadId {
    let &(this, on) = links.last().unwrap();
    WorkloadId {
        vm: vm(this),
        incarnation: incarnation(1),
        node: node(on),
        project: project("lab"),
        chain: chain(links),
    }
}

pub fn ceilings_of(world: &World) -> Ceilings {
    world.policy.grants[&name("agents")]
        .entry
        .spec
        .ceilings
        .clone()
}

pub fn fleet() -> FleetId {
    FleetId::new([7; 16])
}

impl KeyDirectory for World {
    fn fleet(&self) -> FleetId {
        fleet()
    }

    fn home(&self) -> NodeId {
        node(1)
    }

    fn key(&self, id: &SignerId) -> Option<KeyRecord> {
        match id {
            SignerId::Device(id) => self.policy.device(id).map(|(name, device)| KeyRecord {
                key: device.spec.public_key,
                owner: Some(device.spec.user.clone()),
                name: name.clone(),
                revoked: device.revoked,
                not_after: device.spec.expires_at,
                roles_ceiling: device.spec.roles_ceiling.clone(),
            }),
            SignerId::Token(id) => self.policy.token(id).map(|(name, token)| KeyRecord {
                key: token.spec.public_key,
                owner: Some(token.spec.owner.clone()),
                name: name.clone(),
                revoked: token.revoked,
                not_after: token.spec.expires_at,
                roles_ceiling: None,
            }),
            SignerId::Node(id) => {
                let known = self.nodes.get(id)?;
                Some(KeyRecord {
                    key: (1..=3)
                        .map(public)
                        .find(|key| NodeId::from_digest(&key.digest()) == *id)?,
                    owner: None,
                    name: known.name.clone(),
                    revoked: false,
                    not_after: None,
                    roles_ceiling: None,
                })
            }
        }
    }

    fn local_user(&self, node: &NodeId, uid: u32) -> Option<Name> {
        self.policy
            .local_user(&self.nodes.get(node)?.name, uid)
            .cloned()
    }
}
